use alloy::primitives::{Address, U256};
use anyhow::{bail, Result};
use std::collections::BTreeMap;
use std::sync::Arc;

use crate::dex::{DexProtocol, Pool};
use crate::math::v3::{simulate_v3_swap_exact_in_bounded, MAX_TICK, MIN_TICK};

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
    /// 已初始化 Tick 的 liquidityNet 映射（tick_index -> liquidity_net）。
    /// 使用 `Arc` 共享：每批快照克隆池子时 ticks 只做 O(1) 引用计数，Chain 写入时再 `make_mut` 按需复制。
    pub ticks: Arc<BTreeMap<i32, i128>>,
    /// 已从链上加载的已知安全 Tick 窗口边界 `(min_loaded_tick, max_loaded_tick)`
    pub tick_bounds: Option<(i32, i32)>,
    /// 上次加载 Tick 窗口时的中心参考 Tick（用于左右两侧独立计算漂移余量，防止非对称窗口死循环刷新）
    pub tick_bounds_anchor: Option<i32>,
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
            ticks: Arc::new(BTreeMap::new()),
            tick_bounds: None,
            tick_bounds_anchor: None,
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
            ticks: Arc::new(BTreeMap::new()),
            tick_bounds: None,
            tick_bounds_anchor: None,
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
        self.set_tick_bounds_with_anchor(min_tick, max_tick, self.tick);
    }

    /// 设置已加载的安全 Tick 边界窗口并记录刷新时的中心锚点 Tick
    pub fn set_tick_bounds_with_anchor(&mut self, min_tick: i32, max_tick: i32, anchor_tick: i32) {
        if min_tick <= max_tick {
            self.tick_bounds = Some((min_tick, max_tick));
            self.tick_bounds_anchor = Some(anchor_tick.clamp(min_tick, max_tick));
        }
    }

    /// 合并/更新后台热补拉的新 Tick 集合与边界（保留最新的 slot0 价格与活跃流动性）
    pub fn apply_refreshed_ticks(&mut self, fresh_ticks: BTreeMap<i32, i128>, bounds: (i32, i32)) {
        self.ticks = Arc::new(fresh_ticks);
        self.set_tick_bounds(bounds.0, bounds.1);
    }

    /// 合并/更新后台热补拉的新 Tick 集合与边界，并显式指定本次刷新所围绕的锚点 Tick
    pub fn apply_refreshed_ticks_at(
        &mut self,
        fresh_ticks: BTreeMap<i32, i128>,
        bounds: (i32, i32),
        anchor_tick: i32,
    ) {
        self.ticks = Arc::new(fresh_ticks);
        self.set_tick_bounds_with_anchor(bounds.0, bounds.1, anchor_tick);
    }

    /// 判断当前 Tick 是否已接近或越出已加载边界，需要触发后台热补拉
    ///
    /// 左右两侧分别基于刷新锚点到各自边界的独立跨度计算预警余量：
    /// 即使单侧 LP 密集导致边界较近、另一侧稀疏导致边界极远，也不会因为总 `span / 5` 失真而刚刷新完就死循环重刷。
    pub fn needs_tick_refresh(&self) -> bool {
        let Some((min_b, max_b)) = self.tick_bounds else {
            return false;
        };
        if (min_b > MIN_TICK && self.tick <= min_b) || (max_b < MAX_TICK && self.tick >= max_b) {
            return true;
        }

        let anchor = self
            .tick_bounds_anchor
            .unwrap_or_else(|| min_b.saturating_add(max_b.saturating_sub(min_b) / 2));

        if self.tick < anchor && min_b > MIN_TICK {
            let left_span = anchor.saturating_sub(min_b);
            let left_margin = (left_span / 3)
                .max(self.tick_spacing.saturating_mul(2))
                .min(left_span / 2);
            if left_margin > 0 && self.tick.saturating_sub(min_b) <= left_margin {
                return true;
            }
        }

        if self.tick > anchor && max_b < MAX_TICK {
            let right_span = max_b.saturating_sub(anchor);
            let right_margin = (right_span / 3)
                .max(self.tick_spacing.saturating_mul(2))
                .min(right_span / 2);
            if right_margin > 0 && max_b.saturating_sub(self.tick) <= right_margin {
                return true;
            }
        }

        false
    }

    /// 响应链上 V3 `Swap` 事件增量更新价格、活跃流动性与当前 Tick
    pub fn update_from_swap(&mut self, sqrt_price_x96: U256, liquidity: u128, tick: i32) {
        self.sqrt_price_x96 = sqrt_price_x96;
        self.liquidity = liquidity;
        self.tick = tick;
    }

    /// 更新单个初始化 Tick 的 liquidityNet（响应初始化加载）
    pub fn set_tick(&mut self, tick_index: i32, liquidity_net: i128) {
        let ticks = Arc::make_mut(&mut self.ticks);
        if liquidity_net == 0 {
            ticks.remove(&tick_index);
        } else {
            ticks.insert(tick_index, liquidity_net);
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
            self.ticks.as_ref(),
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

    #[test]
    fn test_needs_tick_refresh_handles_asymmetric_window_without_looping() {
        let mut pool = UniV3Pool::new(
            address!("0000000000000000000000000000000000000003"),
            WETH,
            USDC,
            10_000,
            200,
            get_sqrt_ratio_at_tick(274_332).unwrap(),
            274_332,
            1_000_000u128,
        );
        // 真实实盘场景：左侧 LP 密集（仅 6,732 ticks），右侧稀疏（83,868 ticks）
        // 旧逻辑 span/5 = 18,120 > 6,732 会导致刚刷新完立刻死循环触发刷新
        pool.apply_refreshed_ticks_at(BTreeMap::new(), (267_600, 358_200), 274_332);
        assert!(
            !pool.needs_tick_refresh(),
            "freshly refreshed asymmetric window must not immediately re-trigger"
        );

        // 价格小幅震荡（向右 +22 或向左 -500）都不应触发刷新
        pool.tick = 274_354;
        assert!(!pool.needs_tick_refresh());
        pool.tick = 273_832;
        assert!(!pool.needs_tick_refresh());

        // 价格真正向左大幅漂移消耗掉 >2/3 左侧余量（274332 -> 269800，距 min_bound=267600 仅剩 2200 <= 6732/3）
        pool.tick = 269_800;
        assert!(pool.needs_tick_refresh());

        // 越过左边界必须触发刷新
        pool.tick = 267_600;
        assert!(pool.needs_tick_refresh());
    }
}
