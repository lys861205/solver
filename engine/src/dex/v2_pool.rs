use alloy::primitives::{Address, U256};
use anyhow::{bail, Result};

use crate::dex::{DexProtocol, Pool};
use crate::math::solidly::get_stable_amount_out;
use crate::math::v2::{get_amount_out, UNI_V2_FEE_BPS};

#[derive(Debug, Clone)]
pub struct UniV2Pool {
    pub address: Address,
    pub protocol: DexProtocol,
    pub token0: Address,
    pub token1: Address,
    pub reserve0: U256,
    pub reserve1: U256,
    /// 手续费（bps，Uniswap V2 标准为 30 = 0.30%，Aerodrome V2 支持自定义费率）
    pub fee_bps: u32,
    /// `true` 表示 Aerodrome Stable 曲线（x^3*y + y^3*x = k），`false` 表示标准恒定乘积（x*y = k）
    pub stable: bool,
    /// 仅 Stable 池使用：token0 精度缩放因子（10^decimals0，例如 USDC 为 1e6，WETH 为 1e18）
    pub decimals0: U256,
    /// 仅 Stable 池使用：token1 精度缩放因子（10^decimals1）
    pub decimals1: U256,
}

impl UniV2Pool {
    pub fn new(
        address: Address,
        token0: Address,
        token1: Address,
        reserve0: U256,
        reserve1: U256,
    ) -> Self {
        Self {
            address,
            protocol: DexProtocol::UniswapV2,
            token0,
            token1,
            reserve0,
            reserve1,
            fee_bps: UNI_V2_FEE_BPS,
            stable: false,
            decimals0: U256::ZERO,
            decimals1: U256::ZERO,
        }
    }

    /// 创建 Aerodrome V2 Volatile 恒定乘积池（支持自定义 bps 费率）
    pub fn new_aerodrome_v2(
        address: Address,
        token0: Address,
        token1: Address,
        reserve0: U256,
        reserve1: U256,
        fee_bps: u32,
    ) -> Self {
        Self {
            address,
            protocol: DexProtocol::AerodromeV2,
            token0,
            token1,
            reserve0,
            reserve1,
            fee_bps,
            stable: false,
            decimals0: U256::ZERO,
            decimals1: U256::ZERO,
        }
    }

    /// 创建 Aerodrome V2 Stable 曲线池（x^3*y + y^3*x = k，支持低滑点稳定币/LST 套利）
    #[allow(clippy::too_many_arguments)]
    pub fn new_aerodrome_stable(
        address: Address,
        token0: Address,
        token1: Address,
        reserve0: U256,
        reserve1: U256,
        decimals0: U256,
        decimals1: U256,
        fee_bps: u32,
    ) -> Self {
        Self {
            address,
            protocol: DexProtocol::AerodromeStable,
            token0,
            token1,
            reserve0,
            reserve1,
            fee_bps,
            stable: true,
            decimals0,
            decimals1,
        }
    }

    /// 响应链上 `Sync` 事件增量更新状态
    pub fn update_reserves(&mut self, reserve0: U256, reserve1: U256) {
        self.reserve0 = reserve0;
        self.reserve1 = reserve1;
    }
}

impl Pool for UniV2Pool {
    fn address(&self) -> Address {
        self.address
    }

    fn protocol(&self) -> DexProtocol {
        self.protocol
    }

    fn token0(&self) -> Address {
        self.token0
    }

    fn token1(&self) -> Address {
        self.token1
    }

    fn fee_pips(&self) -> u32 {
        self.fee_bps * 100
    }

    fn quote_out(&self, token_in: Address, amount_in: U256) -> Result<U256> {
        let (reserve_in, reserve_out, dec_in, dec_out) = if token_in == self.token0 {
            (self.reserve0, self.reserve1, self.decimals0, self.decimals1)
        } else if token_in == self.token1 {
            (self.reserve1, self.reserve0, self.decimals1, self.decimals0)
        } else {
            bail!("token {:?} not in UniV2 pool {:?}", token_in, self.address);
        };
        if self.stable {
            get_stable_amount_out(
                amount_in,
                reserve_in,
                reserve_out,
                dec_in,
                dec_out,
                self.fee_bps,
            )
        } else {
            get_amount_out(amount_in, reserve_in, reserve_out, self.fee_bps)
        }
    }

    fn has_liquidity(&self) -> bool {
        !self.reserve0.is_zero() && !self.reserve1.is_zero()
    }
}
