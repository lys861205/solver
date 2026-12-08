use alloy::primitives::{U256, U512};
use anyhow::{bail, Result};

use crate::math::u512_to_u256;

/// Uniswap V2 默认手续费：30 bps (0.30%)
pub const UNI_V2_FEE_BPS: u32 = 30;
const BPS_DENOMINATOR: u64 = 10_000;

/// 精确复刻 UniswapV2Library.getAmountOut（支持自定义费率 bps，便于兼容 V2 分叉池）
///
/// 公式：
/// amount_out = (amount_in * (10000 - fee_bps) * reserve_out) / (reserve_in * 10000 + amount_in * (10000 - fee_bps))
pub fn get_amount_out(
    amount_in: U256,
    reserve_in: U256,
    reserve_out: U256,
    fee_bps: u32,
) -> Result<U256> {
    if amount_in.is_zero() {
        return Ok(U256::ZERO);
    }
    if reserve_in.is_zero() || reserve_out.is_zero() {
        bail!("insufficient liquidity in V2 pool");
    }
    if fee_bps as u64 >= BPS_DENOMINATOR {
        bail!("invalid fee_bps: {}", fee_bps);
    }

    let fee_factor = U512::from(BPS_DENOMINATOR - fee_bps as u64);
    let denom_scale = U512::from(BPS_DENOMINATOR);

    let amount_in_with_fee = U512::from(amount_in) * fee_factor;
    let numerator = amount_in_with_fee * U512::from(reserve_out);
    let denominator = U512::from(reserve_in) * denom_scale + amount_in_with_fee;

    let out = numerator / denominator;
    u512_to_u256(out).map_err(|_| anyhow::anyhow!("V2 amount_out overflow"))
}

/// 精确复刻 UniswapV2Library.getAmountIn（向上取整 + 1）
pub fn get_amount_in(
    amount_out: U256,
    reserve_in: U256,
    reserve_out: U256,
    fee_bps: u32,
) -> Result<U256> {
    if amount_out.is_zero() {
        return Ok(U256::ZERO);
    }
    if reserve_in.is_zero() || reserve_out.is_zero() || amount_out >= reserve_out {
        bail!("insufficient liquidity in V2 pool for exact out");
    }
    if fee_bps as u64 >= BPS_DENOMINATOR {
        bail!("invalid fee_bps: {}", fee_bps);
    }

    let fee_factor = U512::from(BPS_DENOMINATOR - fee_bps as u64);
    let denom_scale = U512::from(BPS_DENOMINATOR);

    let numerator = U512::from(reserve_in) * U512::from(amount_out) * denom_scale;
    let denominator = U512::from(reserve_out - amount_out) * fee_factor;

    let amount_in = (numerator / denominator) + U512::from(1u64);
    u512_to_u256(amount_in).map_err(|_| anyhow::anyhow!("V2 amount_in overflow"))
}

/// 两个 V2 池之间套利（A -> B on Pool1, B -> A on Pool2）的闭式最优输入量近似解
///
/// 设 Pool1: (r1_in, r1_out, f1), Pool2: (r2_in, r2_out, f2)，其中 f = (10000 - fee_bps) / 10000
/// 等效合并恒定乘积参数：
///   e_a = (r1_in * r2_in) / (r2_in + f1 * r1_out)
///   e_b = (f1 * f2 * r1_out * r2_out) / (r2_in + f1 * r1_out)
/// 最优输入量：dx* = (sqrt(e_a * e_b) - e_a) / f1 （当 e_b > e_a 时存在正套利空间）
pub fn optimal_two_pool_v2_input(
    r1_in: U256,
    r1_out: U256,
    fee1_bps: u32,
    r2_in: U256,
    r2_out: U256,
    fee2_bps: u32,
) -> Option<U256> {
    if r1_in.is_zero() || r1_out.is_zero() || r2_in.is_zero() || r2_out.is_zero() {
        return None;
    }
    let f1 = U512::from(BPS_DENOMINATOR - fee1_bps as u64);
    let f2 = U512::from(BPS_DENOMINATOR - fee2_bps as u64);
    let d = U512::from(BPS_DENOMINATOR);

    // 放大分母 D = r2_in * d + r1_out * f1
    let big_d = U512::from(r2_in) * d + U512::from(r1_out) * f1;
    if big_d.is_zero() {
        return None;
    }

    // e_a = (r1_in * r2_in * d) / big_d
    // e_b = (r1_out * r2_out * f1 * f2) / (big_d * d)
    // 判断是否存在盈利：需要 e_b > e_a
    // 等价于 (r1_out * r2_out * f1 * f2) > (r1_in * r2_in * d * d)
    let lhs = U512::from(r1_out) * U512::from(r2_out) * f1 * f2;
    let rhs = U512::from(r1_in) * U512::from(r2_in) * d * d;
    if lhs <= rhs {
        return None;
    }

    // sqrt(lhs) - sqrt(rhs) = sqrt(r1_out*r2_out*f1*f2) - sqrt(r1_in*r2_in)*d
    // dx* = (sqrt(r1_in * r2_in * r1_out * r2_out * f1 * f2) - r1_in * r2_in * d) / (f1 * big_d / d)
    // 简化无损高精度计算：
    // num = sqrt(r1_in * r2_in * d) * sqrt(r1_out * r2_out * f1 * f2 / d) - r1_in * r2_in * d
    // 更稳妥地使用 f64 比例近似 + 局部微调，避免 U512 4-way 乘法溢出
    let a = (U512::from(r1_in) * U512::from(r2_in) * d) / big_d;
    let b = (U512::from(r1_out) * U512::from(r2_out) * f1 * f2) / (big_d * d);
    if b <= a {
        return None;
    }

    // sqrt(a * b)
    let prod = a.checked_mul(b)?;
    let root = int_sqrt_u512(prod);
    if root <= a {
        return None;
    }

    let dx = ((root - a) * d) / f1;
    u512_to_u256(dx).ok().filter(|v| !v.is_zero())
}

/// U512 牛顿迭代整数平方根（向下取整）
fn int_sqrt_u512(n: U512) -> U512 {
    if n.is_zero() {
        return U512::ZERO;
    }
    let mut x = U512::from(1u64) << ((n.bit_len() + 1) / 2);
    loop {
        let y = (x + n / x) >> 1;
        if y >= x {
            return x;
        }
        x = y;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_v2_get_amount_out_matches_solidity() {
        // 1 ETH in, pool has 100 ETH and 300,000 USDC (6 decimals)
        let amount_in = U256::from(1_000_000_000_000_000_000u128);
        let reserve_in = U256::from(100_000_000_000_000_000_000u128);
        let reserve_out = U256::from(300_000_000_000u128);

        let out = get_amount_out(amount_in, reserve_in, reserve_out, UNI_V2_FEE_BPS).unwrap();
        // Solidity: (1e18 * 997 * 300000e6) / (100e18 * 1000 + 1e18 * 997) = 2961474103
        assert_eq!(out, U256::from(2_961_474_103u128));
    }

    #[test]
    fn test_v2_round_trip_amount_in_out() {
        let reserve_in = U256::from(50_000_000_000_000_000_000u128);
        let reserve_out = U256::from(150_000_000_000u128);
        let target_out = U256::from(1_000_000_000u128); // 1,000 USDC

        let required_in =
            get_amount_in(target_out, reserve_in, reserve_out, UNI_V2_FEE_BPS).unwrap();
        let actual_out =
            get_amount_out(required_in, reserve_in, reserve_out, UNI_V2_FEE_BPS).unwrap();

        assert!(actual_out >= target_out);
        assert!(actual_out - target_out <= U256::from(10u64));
    }

    #[test]
    fn test_v2_optimal_arb_beats_neighbors() {
        // Pool 1: 1 ETH = 3000 USDC (便宜买 USDC -> 不对，我们想用 ETH 买多 USDC，再换回更多 ETH)
        // Pool 1: 100 ETH / 320,000 USDC (1 ETH 能换 ~3200 USDC)
        // Pool 2: 100 ETH / 290,000 USDC (2900 USDC 能换 ~1 ETH)
        let r1_eth = U256::from(100_000_000_000_000_000_000u128);
        let r1_usdc = U256::from(320_000_000_000u128);
        let r2_usdc = U256::from(290_000_000_000u128);
        let r2_eth = U256::from(100_000_000_000_000_000_000u128);

        let dx_opt = optimal_two_pool_v2_input(
            r1_eth,
            r1_usdc,
            UNI_V2_FEE_BPS,
            r2_usdc,
            r2_eth,
            UNI_V2_FEE_BPS,
        )
        .expect("should find arb opportunity");

        let profit = |dx: U256| -> U256 {
            let usdc = get_amount_out(dx, r1_eth, r1_usdc, UNI_V2_FEE_BPS).unwrap();
            let eth_back = get_amount_out(usdc, r2_usdc, r2_eth, UNI_V2_FEE_BPS).unwrap();
            eth_back.saturating_sub(dx)
        };

        let p_opt = profit(dx_opt);
        let p_low = profit(dx_opt / U256::from(2u64));
        let p_high = profit(dx_opt * U256::from(2u64));

        assert!(p_opt > U256::ZERO);
        assert!(p_opt > p_low);
        assert!(p_opt > p_high);
    }
}
