use alloy::primitives::{U256, U512};
use anyhow::{bail, Result};
use std::collections::BTreeMap;

use crate::math::u512_to_u256;

pub const MIN_TICK: i32 = -887_272;
pub const MAX_TICK: i32 = 887_272;

/// MIN_SQRT_RATIO = 4295128739
pub const MIN_SQRT_RATIO: U256 = U256::from_limbs([4295128739, 0, 0, 0]);

/// MAX_SQRT_RATIO = 1461446703485210103287273052203988822378723970342
pub const MAX_SQRT_RATIO: U256 =
    U256::from_limbs([0x5d951d5263988d26, 0xefd1fc6a50648849, 0x00000000fffd8963, 0]);

const FEE_PIPS_DENOM: u64 = 1_000_000;

/// Q96 = 2^96
#[inline]
pub fn q96() -> U256 {
    U256::from(1u64) << 96
}

/// 精确复刻 Uniswap V3 FullMath.mulDiv: floor(a * b / denominator)
pub fn mul_div(a: U256, b: U256, denominator: U256) -> Result<U256> {
    if denominator.is_zero() {
        bail!("mul_div division by zero");
    }
    let prod = U512::from(a) * U512::from(b);
    let q = prod / U512::from(denominator);
    u512_to_u256(q).map_err(|_| anyhow::anyhow!("mul_div overflow"))
}

/// 精确复刻 Uniswap V3 FullMath.mulDivRoundingUp: ceil(a * b / denominator)
pub fn mul_div_rounding_up(a: U256, b: U256, denominator: U256) -> Result<U256> {
    if denominator.is_zero() {
        bail!("mul_div_rounding_up division by zero");
    }
    let prod = U512::from(a) * U512::from(b);
    let denom = U512::from(denominator);
    let mut q = prod / denom;
    if !(prod % denom).is_zero() {
        q += U512::from(1u64);
    }
    u512_to_u256(q).map_err(|_| anyhow::anyhow!("mul_div_rounding_up overflow"))
}

/// 精确复刻 Uniswap V3 TickMath.getSqrtRatioAtTick(int24 tick)
pub fn get_sqrt_ratio_at_tick(tick: i32) -> Result<U256> {
    let abs_tick = tick.unsigned_abs();
    if abs_tick > MAX_TICK as u32 {
        bail!("tick out of range: {}", tick);
    }

    let mut ratio = if (abs_tick & 0x1) != 0 {
        U256::from_str_radix("fffcb933bd6fad37aa2d162d1a594001", 16).unwrap()
    } else {
        U256::from(1u64) << 128
    };

    const MAGIC: [(u32, &str); 19] = [
        (0x2, "fff97272373d413259a46990580e213a"),
        (0x4, "fff2e50f5f656932ef12357cf3c7fdcc"),
        (0x8, "ffe5caca7e10e4e61c3624eaa0941cd0"),
        (0x10, "ffcb9843d60f6159c9db58835c926644"),
        (0x20, "ff973b41fa98c081472e6896dfb254c0"),
        (0x40, "ff2ea16466c96a3843ec78b326b52861"),
        (0x80, "fe5dee046a99a2a811c461f1969c3053"),
        (0x100, "fcbe86c7900a88aedcffc83b479aa3a4"),
        (0x200, "f987a7253ac413176f2b074cf7815e54"),
        (0x400, "f3392b0822b70005940c7a398e4b70f3"),
        (0x800, "e7159475a2c29b7443b29c7fa6e889d9"),
        (0x1000, "d097f3bdfd2022b8845ad8f792aa5825"),
        (0x2000, "a9f746462d870fdf8a65dc1f90e061e5"),
        (0x4000, "70d869a156d2a1b890bb3df62baf32f7"),
        (0x8000, "31be135f97d08fd981231505542fcfa6"),
        (0x10000, "9aa508b5b7a84e1c677de54f3e99bc9"),
        (0x20000, "5d6af8dedb81196699c329225ee604"),
        (0x40000, "2216e584f5fa1ea926041bedfe98"),
        (0x80000, "48a170391f7dc42444e8fa2"),
    ];

    for (bit, hex_const) in MAGIC {
        if (abs_tick & bit) != 0 {
            let factor = U256::from_str_radix(hex_const, 16).unwrap();
            let prod = U512::from(ratio) * U512::from(factor);
            ratio = u512_to_u256(prod >> 128).unwrap();
        }
    }

    if tick > 0 {
        ratio = U256::MAX / ratio;
    }

    let rem: U256 = ratio % (U256::from(1u64) << 32);
    let mut sqrt_price_x96 = ratio >> 32;
    if !rem.is_zero() {
        sqrt_price_x96 += U256::from(1u64);
    }

    Ok(sqrt_price_x96)
}

/// 精确复刻 SqrtPriceMath.getAmount0Delta
pub fn get_amount0_delta(
    mut sqrt_ratio_a_x96: U256,
    mut sqrt_ratio_b_x96: U256,
    liquidity: u128,
    round_up: bool,
) -> Result<U256> {
    if sqrt_ratio_a_x96 > sqrt_ratio_b_x96 {
        std::mem::swap(&mut sqrt_ratio_a_x96, &mut sqrt_ratio_b_x96);
    }
    if sqrt_ratio_a_x96.is_zero() {
        bail!("sqrt_ratio_a_x96 cannot be zero");
    }

    let numerator1 = U256::from(liquidity) << 96;
    let numerator2 = sqrt_ratio_b_x96 - sqrt_ratio_a_x96;

    if round_up {
        let step1 = mul_div_rounding_up(numerator1, numerator2, sqrt_ratio_b_x96)?;
        let res = (step1 + sqrt_ratio_a_x96 - U256::from(1u64)) / sqrt_ratio_a_x96;
        Ok(res)
    } else {
        let step1 = mul_div(numerator1, numerator2, sqrt_ratio_b_x96)?;
        Ok(step1 / sqrt_ratio_a_x96)
    }
}

/// 精确复刻 SqrtPriceMath.getAmount1Delta
pub fn get_amount1_delta(
    mut sqrt_ratio_a_x96: U256,
    mut sqrt_ratio_b_x96: U256,
    liquidity: u128,
    round_up: bool,
) -> Result<U256> {
    if sqrt_ratio_a_x96 > sqrt_ratio_b_x96 {
        std::mem::swap(&mut sqrt_ratio_a_x96, &mut sqrt_ratio_b_x96);
    }
    let diff = sqrt_ratio_b_x96 - sqrt_ratio_a_x96;
    if round_up {
        mul_div_rounding_up(U256::from(liquidity), diff, q96())
    } else {
        mul_div(U256::from(liquidity), diff, q96())
    }
}

/// 精确复刻 SqrtPriceMath.getNextSqrtPriceFromAmount0RoundingUp (add = true)
pub fn get_next_sqrt_price_from_amount0_rounding_up(
    sqrt_p_x96: U256,
    liquidity: u128,
    amount: U256,
) -> Result<U256> {
    if amount.is_zero() {
        return Ok(sqrt_p_x96);
    }
    let numerator1 = U512::from(liquidity) << 96;
    let product = U512::from(amount) * U512::from(sqrt_p_x96);
    let denom = numerator1 + product;
    // ceil((numerator1 * sqrt_p_x96) / denom)
    let num = numerator1 * U512::from(sqrt_p_x96);
    let mut q = num / denom;
    let rem: U512 = num % denom;
    if !rem.is_zero() {
        q += U512::from(1u64);
    }
    u512_to_u256(q).map_err(|_| anyhow::anyhow!("next sqrt price from amount0 overflow"))
}

/// 精确复刻 SqrtPriceMath.getNextSqrtPriceFromAmount1RoundingDown (add = true)
pub fn get_next_sqrt_price_from_amount1_rounding_down(
    sqrt_p_x96: U256,
    liquidity: u128,
    amount: U256,
) -> Result<U256> {
    if liquidity == 0 {
        bail!("zero liquidity");
    }
    let quotient = (U512::from(amount) << 96) / U512::from(liquidity);
    let delta = u512_to_u256(quotient).map_err(|_| anyhow::anyhow!("quotient overflow"))?;
    sqrt_p_x96
        .checked_add(delta)
        .ok_or_else(|| anyhow::anyhow!("sqrt_p_x96 overflow"))
}

/// 精确复刻 SqrtPriceMath.getNextSqrtPriceFromInput
pub fn get_next_sqrt_price_from_input(
    sqrt_p_x96: U256,
    liquidity: u128,
    amount_in: U256,
    zero_for_one: bool,
) -> Result<U256> {
    if zero_for_one {
        get_next_sqrt_price_from_amount0_rounding_up(sqrt_p_x96, liquidity, amount_in)
    } else {
        get_next_sqrt_price_from_amount1_rounding_down(sqrt_p_x96, liquidity, amount_in)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SwapStepResult {
    pub sqrt_ratio_next_x96: U256,
    pub amount_in: U256,
    pub amount_out: U256,
    pub fee_amount: U256,
}

/// 精确复刻 SwapMath.computeSwapStep（Exact Input 模式）
pub fn compute_swap_step_exact_in(
    sqrt_ratio_current_x96: U256,
    sqrt_ratio_target_x96: U256,
    liquidity: u128,
    amount_remaining: U256,
    fee_pips: u32,
) -> Result<SwapStepResult> {
    let zero_for_one = sqrt_ratio_current_x96 >= sqrt_ratio_target_x96;
    let fee_denom = U256::from(FEE_PIPS_DENOM);
    let fee_pips_u256 = U256::from(fee_pips);

    let amount_remaining_less_fee =
        mul_div(amount_remaining, fee_denom - fee_pips_u256, fee_denom)?;

    let amount_in_to_target = if zero_for_one {
        get_amount0_delta(sqrt_ratio_target_x96, sqrt_ratio_current_x96, liquidity, true)?
    } else {
        get_amount1_delta(sqrt_ratio_current_x96, sqrt_ratio_target_x96, liquidity, true)?
    };

    let sqrt_ratio_next_x96 = if amount_remaining_less_fee >= amount_in_to_target {
        sqrt_ratio_target_x96
    } else {
        get_next_sqrt_price_from_input(
            sqrt_ratio_current_x96,
            liquidity,
            amount_remaining_less_fee,
            zero_for_one,
        )?
    };

    let max = sqrt_ratio_target_x96 == sqrt_ratio_next_x96;

    let (amount_in, amount_out) = if zero_for_one {
        let a_in = if max {
            amount_in_to_target
        } else {
            get_amount0_delta(sqrt_ratio_next_x96, sqrt_ratio_current_x96, liquidity, true)?
        };
        let a_out = get_amount1_delta(sqrt_ratio_next_x96, sqrt_ratio_current_x96, liquidity, false)?;
        (a_in, a_out)
    } else {
        let a_in = if max {
            amount_in_to_target
        } else {
            get_amount1_delta(sqrt_ratio_current_x96, sqrt_ratio_next_x96, liquidity, true)?
        };
        let a_out = get_amount0_delta(sqrt_ratio_current_x96, sqrt_ratio_next_x96, liquidity, false)?;
        (a_in, a_out)
    };

    let fee_amount = if !max {
        amount_remaining.saturating_sub(amount_in)
    } else {
        mul_div_rounding_up(amount_in, fee_pips_u256, fee_denom - fee_pips_u256)?
    };

    Ok(SwapStepResult {
        sqrt_ratio_next_x96,
        amount_in,
        amount_out,
        fee_amount,
    })
}

/// 离线模拟 Uniswap V3 Exact-Input Swap（支持单区间与跨多个初始化 Tick，无边界截断）
///
/// - `ticks`: 已初始化 Tick 的 `tick_index -> liquidity_net` 映射；
///   若尚未加载周边 Tick（仅用当前区间做快速估算），传入空 `BTreeMap` 即可在当前流动性下估算。
pub fn simulate_v3_swap_exact_in(
    sqrt_price_x96: U256,
    tick: i32,
    liquidity: u128,
    fee_pips: u32,
    ticks: &BTreeMap<i32, i128>,
    zero_for_one: bool,
    amount_in: U256,
) -> Result<U256> {
    simulate_v3_swap_exact_in_bounded(
        sqrt_price_x96,
        tick,
        liquidity,
        fee_pips,
        ticks,
        None,
        zero_for_one,
        amount_in,
    )
}

/// 带已加载 Tick 窗口边界保护的 Uniswap V3 Exact-Input Swap 离线模拟：
///
/// - 当 `tick_bounds = Some((min_bound, max_bound))` 时：
///   1. 若当前 `tick` 已经漂移出 `[min_bound, max_bound]`，直接返回 `0`（拒绝盲猜）；
///   2. 若交易量过大导致价格撞击边界仍未消耗完 `amount_in`，直接返回 `0`（防止把未知区间当成无限流动性而算出假利润）。
#[allow(clippy::too_many_arguments)]
pub fn simulate_v3_swap_exact_in_bounded(
    mut sqrt_price_x96: U256,
    mut tick: i32,
    mut liquidity: u128,
    fee_pips: u32,
    ticks: &BTreeMap<i32, i128>,
    tick_bounds: Option<(i32, i32)>,
    zero_for_one: bool,
    amount_in: U256,
) -> Result<U256> {
    if amount_in.is_zero() {
        return Ok(U256::ZERO);
    }
    if liquidity == 0 && ticks.is_empty() {
        return Ok(U256::ZERO);
    }

    let sqrt_price_limit_x96 = match tick_bounds {
        Some((min_bound, max_bound)) => {
            if tick < min_bound || tick > max_bound {
                return Ok(U256::ZERO);
            }
            if zero_for_one {
                get_sqrt_ratio_at_tick(min_bound.max(MIN_TICK))?
            } else {
                get_sqrt_ratio_at_tick(max_bound.min(MAX_TICK))?
            }
        }
        None => {
            if zero_for_one {
                MIN_SQRT_RATIO + U256::from(1u64)
            } else {
                MAX_SQRT_RATIO - U256::from(1u64)
            }
        }
    };

    let mut amount_remaining = amount_in;
    let mut amount_out_total = U256::ZERO;

    // 最多跨越 256 个初始化 Tick 防止极端死循环
    for _ in 0..256 {
        if amount_remaining.is_zero() || sqrt_price_x96 == sqrt_price_limit_x96 {
            break;
        }

        // 查找下一个初始化 Tick
        let next_init_tick = if zero_for_one {
            ticks.range(..=tick).next_back().map(|(&t, &net)| (t, net))
        } else {
            ticks
                .range((std::ops::Bound::Excluded(tick), std::ops::Bound::Unbounded))
                .next()
                .map(|(&t, &net)| (t, net))
        };

        let (tick_next, liquidity_net, initialized) = match next_init_tick {
            Some((t, net)) => (t, net, true),
            None => {
                let fallback_tick = match tick_bounds {
                    Some((min_b, max_b)) => {
                        if zero_for_one {
                            min_b.max(MIN_TICK)
                        } else {
                            max_b.min(MAX_TICK)
                        }
                    }
                    None => {
                        if zero_for_one {
                            MIN_TICK
                        } else {
                            MAX_TICK
                        }
                    }
                };
                (fallback_tick, 0i128, false)
            }
        };

        let sqrt_price_next_tick = get_sqrt_ratio_at_tick(tick_next)?;
        let sqrt_ratio_target_x96 = if zero_for_one {
            if sqrt_price_next_tick < sqrt_price_limit_x96 {
                sqrt_price_limit_x96
            } else {
                sqrt_price_next_tick
            }
        } else if sqrt_price_next_tick > sqrt_price_limit_x96 {
            sqrt_price_limit_x96
        } else {
            sqrt_price_next_tick
        };

        if liquidity > 0 {
            let step = compute_swap_step_exact_in(
                sqrt_price_x96,
                sqrt_ratio_target_x96,
                liquidity,
                amount_remaining,
                fee_pips,
            )?;

            let consumed = step.amount_in.saturating_add(step.fee_amount);
            amount_remaining = amount_remaining.saturating_sub(consumed);
            amount_out_total = amount_out_total.saturating_add(step.amount_out);
            sqrt_price_x96 = step.sqrt_ratio_next_x96;
        } else {
            sqrt_price_x96 = sqrt_ratio_target_x96;
        }

        if sqrt_price_x96 == sqrt_price_next_tick {
            if initialized {
                let delta = if zero_for_one {
                    -liquidity_net
                } else {
                    liquidity_net
                };
                liquidity = add_liquidity_delta(liquidity, delta)?;
            }
            tick = if zero_for_one {
                tick_next - 1
            } else {
                tick_next
            };
        } else {
            break;
        }
    }

    // 关键保护：启用边界时，若输入量未完全消耗完（已触及未知深度边界），直接返回 0 防止优化器产生假利润
    if tick_bounds.is_some() && !amount_remaining.is_zero() {
        return Ok(U256::ZERO);
    }

    Ok(amount_out_total)
}

fn add_liquidity_delta(liquidity: u128, delta: i128) -> Result<u128> {
    if delta < 0 {
        let sub = delta.unsigned_abs();
        liquidity
            .checked_sub(sub)
            .ok_or_else(|| anyhow::anyhow!("liquidity underflow"))
    } else {
        liquidity
            .checked_add(delta as u128)
            .ok_or_else(|| anyhow::anyhow!("liquidity overflow"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_tick_math_reference_values() {
        // tick 0 => sqrtPriceX96 = 2^96
        assert_eq!(get_sqrt_ratio_at_tick(0).unwrap(), q96());
        assert_eq!(get_sqrt_ratio_at_tick(MIN_TICK).unwrap(), MIN_SQRT_RATIO);
        assert_eq!(get_sqrt_ratio_at_tick(MAX_TICK).unwrap(), MAX_SQRT_RATIO);

        // tick 50 => exact Uniswap V3 TickMath.sol value: 79426470787362580746886972461
        let expected_50 = U256::from_str_radix("79426470787362580746886972461", 10).unwrap();
        assert_eq!(get_sqrt_ratio_at_tick(50).unwrap(), expected_50);
    }

    #[test]
    fn test_v3_single_tick_swap_sanity() {
        // price = 1.0 (tick = 0), liquidity = 1e21, fee = 0.05% (500 pips)
        let sqrt_p = get_sqrt_ratio_at_tick(0).unwrap();
        let liq: u128 = 1_000_000_000_000_000_000_000;
        let amount_in = U256::from(1_000_000_000_000_000_000u128); // 1e18

        let out = simulate_v3_swap_exact_in(
            sqrt_p,
            0,
            liq,
            500,
            &BTreeMap::new(),
            true,
            amount_in,
        )
        .unwrap();

        // 0.05% fee + tiny price impact => ~0.9985e18
        assert!(out > U256::from(998_000_000_000_000_000u128));
        assert!(out < U256::from(999_500_000_000_000_000u128));
    }

    #[test]
    fn test_v3_cross_tick_liquidity_change() {
        // 从 tick 0 往左（zero_for_one），在 tick -10 处流动性翻倍
        let sqrt_p = get_sqrt_ratio_at_tick(0).unwrap();
        let base_liq: u128 = 10_000_000_000_000_000_000; // 1e19
        let amount_in = U256::from(1_000_000_000_000_000_000u128); // 1e18 (足够跨越 tick -10)

        let out_no_tick = simulate_v3_swap_exact_in(
            sqrt_p,
            0,
            base_liq,
            500,
            &BTreeMap::new(),
            true,
            amount_in,
        )
        .unwrap();

        // zero_for_one 向左跨越 tick -10 时会减去 liquidity_net；
        // 因此 liquidity_net = -base_liq 表示跨越后流动性增加 base_liq（变成 2x）
        let mut ticks = BTreeMap::new();
        ticks.insert(-10, -(base_liq as i128));

        let out_with_more_liq = simulate_v3_swap_exact_in(
            sqrt_p,
            0,
            base_liq,
            500,
            &ticks,
            true,
            amount_in,
        )
        .unwrap();

        assert!(
            out_with_more_liq > out_no_tick,
            "crossing into deeper liquidity should yield higher output"
        );
    }

    #[test]
    fn test_v3_bounded_swap_rejects_out_of_bounds_input() {
        let sqrt_p = get_sqrt_ratio_at_tick(0).unwrap();
        let liq = 1_000_000_000_000_000_000u128;
        let ticks = BTreeMap::new();
        let bounds = Some((-50, 50));

        // 1. 界内小额交易：带边界与无边界结果完全一致
        let small_in = U256::from(100_000_000_000_000u128);
        let unbounded_small =
            simulate_v3_swap_exact_in(sqrt_p, 0, liq, 500, &ticks, true, small_in).unwrap();
        let bounded_small = simulate_v3_swap_exact_in_bounded(
            sqrt_p, 0, liq, 500, &ticks, bounds, true, small_in,
        )
        .unwrap();
        assert_eq!(bounded_small, unbounded_small);
        assert!(!bounded_small.is_zero());

        // 2. 越界超大交易：无边界会无限推算，启用边界后必须返回 0 杜绝假利润
        let huge_in = U256::from(100_000_000_000_000_000_000u128);
        let unbounded_huge =
            simulate_v3_swap_exact_in(sqrt_p, 0, liq, 500, &ticks, true, huge_in).unwrap();
        let bounded_huge = simulate_v3_swap_exact_in_bounded(
            sqrt_p, 0, liq, 500, &ticks, bounds, true, huge_in,
        )
        .unwrap();
        assert!(!unbounded_huge.is_zero());
        assert!(bounded_huge.is_zero());

        // 3. 当前 tick 已经漂移出安全边界时，直接拒绝返回 0
        let drifted_p = get_sqrt_ratio_at_tick(100).unwrap();
        let drifted_out = simulate_v3_swap_exact_in_bounded(
            drifted_p, 100, liq, 500, &ticks, bounds, true, small_in,
        )
        .unwrap();
        assert!(drifted_out.is_zero());
    }
}
