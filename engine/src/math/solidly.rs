use alloy::primitives::{U256, U512};
use anyhow::{bail, Result};

use crate::math::u512_to_u256;

const BPS_DENOMINATOR: u64 = 10_000;
const E18: u128 = 1_000_000_000_000_000_000;

#[inline]
fn e18_u512() -> U512 {
    U512::from(E18)
}

/// Aerodrome / Solidly Stable Curve 不变量：k(x, y) = x * y * (x^2 + y^2) / 1e54
#[inline]
fn stable_k(x: U512, y: U512) -> U512 {
    let e18 = e18_u512();
    let a = (x * y) / e18;
    let b = (x * x) / e18 + (y * y) / e18;
    (a * b) / e18
}

/// f(x0, y) = x0 * y^3 / 1e54 + x0^3 * y / 1e54
#[inline]
fn stable_f(x0: U512, y: U512) -> U512 {
    let e18 = e18_u512();
    let y2 = (y * y) / e18;
    let y3 = (y2 * y) / e18;
    let x2 = (x0 * x0) / e18;
    let x3 = (x2 * x0) / e18;
    (x0 * y3) / e18 + (x3 * y) / e18
}

/// df/dy = 3 * x0 * y^2 / 1e36 + x0^3 / 1e36
#[inline]
fn stable_d(x0: U512, y: U512) -> U512 {
    let e18 = e18_u512();
    let y2 = (y * y) / e18;
    let x2 = (x0 * x0) / e18;
    let x3 = (x2 * x0) / e18;
    (U512::from(3u64) * x0 * y2) / e18 + x3
}

/// 牛顿迭代求解满足 f(x0, y) >= xy 的最小 y（精确复刻 Aerodrome Pool._get_y）
fn get_y(x0: U512, xy: U512, mut y: U512) -> Result<U512> {
    let e18 = e18_u512();
    let one = U512::from(1u64);

    for _ in 0..255 {
        let k = stable_f(x0, y);
        let d = stable_d(x0, y);
        if d.is_zero() {
            return Ok(U512::ZERO);
        }
        if k < xy {
            let mut dy = ((xy - k) * e18) / d;
            if dy.is_zero() {
                if k == xy || stable_f(x0, y + one) > xy {
                    return Ok(y + one);
                }
                dy = one;
            }
            y += dy;
        } else {
            let mut dy = ((k - xy) * e18) / d;
            if dy.is_zero() {
                if k == xy || y <= one || stable_f(x0, y - one) < xy {
                    return Ok(y);
                }
                dy = one;
            }
            y = y.saturating_sub(dy);
        }
    }
    bail!("Aerodrome stable curve Newton solver did not converge")
}

/// 精确复刻 Aerodrome V2 Stable Pool `getAmountOut`（支持不同精度缩放因子 `decimals_in` / `decimals_out`，如 1e6 / 1e18）
pub fn get_stable_amount_out(
    amount_in: U256,
    reserve_in: U256,
    reserve_out: U256,
    decimals_in: U256,
    decimals_out: U256,
    fee_bps: u32,
) -> Result<U256> {
    if amount_in.is_zero() {
        return Ok(U256::ZERO);
    }
    if reserve_in.is_zero() || reserve_out.is_zero() {
        bail!("insufficient liquidity in Aerodrome stable pool");
    }
    if decimals_in.is_zero() || decimals_out.is_zero() {
        bail!("invalid token decimals scale in Aerodrome stable pool");
    }
    if fee_bps as u64 >= BPS_DENOMINATOR {
        bail!("invalid fee_bps: {}", fee_bps);
    }

    // 1. 先按 Aerodrome 逻辑扣除手续费：amount_in -= amount_in * fee_bps / 10000
    let fee_amount = (U512::from(amount_in) * U512::from(fee_bps as u64)) / U512::from(BPS_DENOMINATOR);
    let amount_in_after_fee = U512::from(amount_in).saturating_sub(fee_amount);
    if amount_in_after_fee.is_zero() {
        return Ok(U256::ZERO);
    }

    let e18 = e18_u512();
    let d_in = U512::from(decimals_in);
    let d_out = U512::from(decimals_out);

    // 2. 归一化到 1e18 精度
    let x_res = (U512::from(reserve_in) * e18) / d_in;
    let y_res = (U512::from(reserve_out) * e18) / d_out;
    let dx = (amount_in_after_fee * e18) / d_in;
    if x_res.is_zero() || y_res.is_zero() || dx.is_zero() {
        return Ok(U256::ZERO);
    }

    let xy = stable_k(x_res, y_res);
    let new_x = x_res + dx;
    let new_y = get_y(new_x, xy, y_res)?;
    if new_y >= y_res {
        return Ok(U256::ZERO);
    }

    let dy_18 = y_res - new_y;
    let out = (dy_18 * d_out) / e18;
    u512_to_u256(out).map_err(|_| anyhow::anyhow!("Aerodrome stable amount_out overflow"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_aerodrome_stable_near_zero_slippage_on_balanced_pool() {
        // 1,000,000 USDC / 1,000,000 USDbC (均为 6 decimals, scale = 1e6), fee = 1 bps (0.01%)
        let scale_6 = U256::from(1_000_000u64);
        let res = U256::from(1_000_000_000_000u128); // 1M USDC
        let amount_in = U256::from(10_000_000_000u128); // 10,000 USDC (1% of pool!)

        let out = get_stable_amount_out(amount_in, res, res, scale_6, scale_6, 1).unwrap();
        // 恒定乘积池 1% 深度会有 ~1% 滑点（约 9,900），而 Stable 曲线应几乎零滑点（> 9,998）
        assert!(
            out > U256::from(9_998_000_000u128) && out < amount_in,
            "expected near-zero slippage stable swap out, got {}",
            out
        );
    }

    #[test]
    fn test_aerodrome_stable_preserves_invariant_for_18_decimals() {
        // 500 WETH / 500 cbETH (18 decimals), fee = 5 bps
        let scale_18 = U256::from(E18);
        let res0 = U256::from(500u64) * scale_18;
        let res1 = U256::from(500u64) * scale_18;
        let amount_in = U256::from(20u64) * scale_18;

        let out = get_stable_amount_out(amount_in, res0, res1, scale_18, scale_18, 5).unwrap();
        assert!(out > U256::from(19u64) * scale_18);
        assert!(out < amount_in);

        // 验证输出后曲线不变量 k_after >= k_before
        let k_before = stable_k(U512::from(res0), U512::from(res1));
        let k_after = stable_k(U512::from(res0 + amount_in), U512::from(res1 - out));
        assert!(k_after >= k_before);
    }
}
