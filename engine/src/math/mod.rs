pub mod solidly;
pub mod v2;
pub mod v3;

use alloy::primitives::{U256, U512};
use anyhow::{bail, Result};

/// 安全将 U512 转换为 U256（高 256 位非零时返回溢出错误）
#[inline]
pub fn u512_to_u256(val: U512) -> Result<U256> {
    let limbs = val.as_limbs();
    if limbs[4] != 0 || limbs[5] != 0 || limbs[6] != 0 || limbs[7] != 0 {
        bail!("U512 value overflows U256");
    }
    Ok(U256::from_limbs([limbs[0], limbs[1], limbs[2], limbs[3]]))
}
