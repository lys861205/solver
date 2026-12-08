use alloy::primitives::{Address, U256};
use anyhow::{bail, Result};
use std::collections::BTreeMap;

use crate::dex::{DexProtocol, Pool};
use crate::math::v3::simulate_v3_swap_exact_in_bounded;

#[derive(Debug, Clone)]
pub struct UniV3Pool {
    pub address: Address,
    pub protocol: DexProtocol,
    pub token0: Address,
    pub token1: Address,
    /// 手续费（pips：100 / 500 / 3000 / 10000）
    pub fee_pips: u32,
    pub tick_spacing: i32,
    pub sqrt_price_x96: U256,
    pub tick: i32,
    pub liquidity: u128,
    /// 已初始化 Tick 的 liquidityNet 映射（tick_index -> liquidity_net）
    pub ticks: BTreeMap<i32, i128>,
    /// 已从链上加载的已知安全 Tick 窗口边界 `(min_loaded_tick, max_loaded_tick)`
    pub tick_bounds: Option<(i32, i32)>,
}

impl UniV3Pool {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        address: Address,
        token0: Address,
        token1: Address,
        fee_pips: u32,
        tick_spacing: i32,
        sqrt_price_x96: U256,
        tick: i32,
        liquidity: u128,
    ) -> Self {
        Self {
            address,
            protocol: DexProtocol::UniswapV3,
            token0,
            token1,
            fee_pips,
            tick_spacing,
            sqrt_price_x96,
            tick,
            liquidity,
            ticks: BTreeMap::new(),
            tick_bounds: None,
        }
    }

    /// 按指定集中流动性协议创建池子（支持 UniswapV3 / AerodromeSlipstream / PancakeV3 / SushiV3）
    #[allow(clippy::too_many_arguments)]
    pub fn new_with_protocol(
        protocol: DexProtocol,
        address: Address,
        token0: Address,
        token1: Address,
        fee_pips: u32,
        tick_spacing: i32,
        sqrt_price_x96: U256,
        tick: i32,
        liquidity: u128,
    ) -> Self {
        Self {
            address,
            protocol,
            token0,
            token1,
            fee_pips,
            tick_spacing,
            sqrt_price_x96,
            tick,
            liquidity,
            ticks: BTreeMap::new(),
            tick_bounds: None,
        }
    }

    /// 创建 Aerodrome Slipstream 集中流动性池（复用 Uniswap V3 数学引擎与 Tick 边界保护）
    #[allow(clippy::too_many_arguments)]
    pub fn new_aerodrome_cl(
        address: Address,
        token0: Address,
        token1: Address,
        fee_pips: u32,
        tick_spacing: i32,
        sqrt_price_x96: U256,
        tick: i32,
        liquidity: u128,
    ) -> Self {
        Self::new_with_protocol(
            DexProtocol::AerodromeSlipstream,
            address,
            token0,
            token1,
            fee_pips,
            tick_spacing,
            sqrt_price_x96,
            tick,
            liquidity,
        )
    }

    /// 设置已加载的安全 Tick 边界窗口（由链上 loader / 热补拉调用）
    pub fn set_tick_bounds(&mut self, min_tick: i32, max_tick: i32) {
        if min_tick <= max_tick {
            self.tick_bounds = Some((min_tick, max_tick));
        }
    }

    /// 合并/更新后台热补拉的新 Tick 集合与边界（保留最新的 slot0 价格与活跃流动性）
    pub fn apply_refreshed_ticks(&mut self, fresh_ticks: BTreeMap<i32, i128>, bounds: (i32, i32)) {
        self.ticks = fresh_ticks;
        self.set_tick_bounds(bounds.0, bounds.1);
    }

    /// 判断当前 Tick 是否已接近或越出已加载边界，需要触发后台热补拉
    pub fn needs_tick_refresh(&self) -> bool {
        let Some((min_b, max_b)) = self.tick_bounds else {
            return false;
        };
        if self.tick <= min_b || self.tick >= max_b {
            return true;
        }
        let span = max_b.saturating_sub(min_b);
        let margin = (span / 5).max(self.tick_spacing.saturating_mul(4));
        (self.tick - min_b) <= margin || (max_b - self.tick) <= margin
    }

    /// 响应链上 V3 `Swap` 事件增量更新价格、活跃流动性与当前 Tick
    pub fn update_from_swap(&mut self, sqrt_price_x96: U256, liquidity: u128, tick: i32) {
        self.sqrt_price_x96 = sqrt_price_x96;
        self.liquidity = liquidity;
        self.tick = tick;
    }

    /// 更新单个初始化 Tick 的 liquidityNet（响应初始化加载）
    pub fn set_tick(&mut self, tick_index: i32, liquidity_net: i128) {
        if liquidity_net == 0 {
            self.ticks.remove(&tick_index);
        } else {
            self.ticks.insert(tick_index, liquidity_net);
        }
    }

    /// 响应链上 V3 `Mint` 事件：增加区间边界 liquidityNet，若覆盖当前 tick 则同步增加活跃流动性
    pub fn apply_mint(&mut self, tick_lower: i32, tick_upper: i32, amount: u128) {
        if amount == 0 {
            return;
        }
        let delta = amount as i128;
        self.add_tick_net(tick_lower, delta);
        self.add_tick_net(tick_upper, -delta);
        if tick_lower <= self.tick && self.tick < tick_upper {
            self.liquidity = self.liquidity.saturating_add(amount);
        }
    }

    /// 响应链上 V3 `Burn` 事件：扣减区间边界 liquidityNet，若覆盖当前 tick 则同步扣减活跃流动性
    pub fn apply_burn(&mut self, tick_lower: i32, tick_upper: i32, amount: u128) {
        if amount == 0 {
            return;
        }
        let delta = amount as i128;
        self.add_tick_net(tick_lower, -delta);
        self.add_tick_net(tick_upper, delta);
        if tick_lower <= self.tick && self.tick < tick_upper {
            self.liquidity = self.liquidity.saturating_sub(amount);
        }
    }

    fn add_tick_net(&mut self, tick_index: i32, delta: i128) {
        let next = self
            .ticks
            .get(&tick_index)
            .copied()
            .unwrap_or(0)
            .saturating_add(delta);
        self.set_tick(tick_index, next);
    }
}

impl Pool for UniV3Pool {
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
        self.fee_pips
    }

    fn tick_spacing(&self) -> i32 {
        self.tick_spacing
    }

    fn quote_out(&self, token_in: Address, amount_in: U256) -> Result<U256> {
        let zero_for_one = if token_in == self.token0 {
            true
        } else if token_in == self.token1 {
            false
        } else {
            bail!("token {:?} not in UniV3 pool {:?}", token_in, self.address);
        };

        simulate_v3_swap_exact_in_bounded(
            self.sqrt_price_x96,
            self.tick,
            self.liquidity,
            self.fee_pips,
            &self.ticks,
            self.tick_bounds,
            zero_for_one,
            amount_in,
        )
    }

    fn has_liquidity(&self) -> bool {
        !self.sqrt_price_x96.is_zero() && (self.liquidity > 0 || !self.ticks.is_empty())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::base_addresses::{USDC, WETH};
    use crate::dex::{DexPool, UniV2Pool};
    use crate::math::v3::get_sqrt_ratio_at_tick;
    use alloy::primitives::address;

    #[test]
    fn test_unified_pool_trait_v2_vs_v3_arb_quote() {
        // 构造一个同币对（token0=WETH, token1=USDC）的 V2 与 V3 池，验证统一 Pool 接口可直接串联套利报价
        // 设两池均为 18 decimals 等价模拟：
        // V2 池价格：1 token0 = 1.05 token1（便宜买 token1 / 贵卖 token0）
        let v2 = DexPool::UniswapV2(UniV2Pool::new(
            address!("0000000000000000000000000000000000000001"),
            WETH,
            USDC,
            U256::from(100_000_000_000_000_000_000u128),
            U256::from(105_000_000_000_000_000_000u128),
        ));

        // V3 池价格：tick = 0 => 1 token0 = 1.00 token1（用 token1 换回更多 token0）
        let v3 = DexPool::UniswapV3(UniV3Pool::new(
            address!("0000000000000000000000000000000000000002"),
            WETH,
            USDC,
            500, // 0.05%
            10,
            get_sqrt_ratio_at_tick(0).unwrap(),
            0,
            1_000_000_000_000_000_000_000u128, // 1e21
        ));

        let amount_in = U256::from(1_000_000_000_000_000_000u128); // 1 WETH
        let mid_out = v2.quote_out(WETH, amount_in).unwrap();
        let final_out = v3.quote_out(USDC, mid_out).unwrap();

        assert!(
            final_out > amount_in,
            "expected positive V2->V3 arb profit: in={}, out={}",
            amount_in,
            final_out
        );
    }
}
