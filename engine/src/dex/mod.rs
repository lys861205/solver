pub mod v2_pool;
pub mod v3_pool;

use alloy::primitives::{Address, U256};
use anyhow::Result;

pub use v2_pool::UniV2Pool;
pub use v3_pool::{UniV3Pool, V4PoolKey};

/// 支持的 DEX 协议枚举
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DexProtocol {
    UniswapV2,
    UniswapV3,
    AerodromeV2,
    AerodromeStable,
    AerodromeSlipstream,
    PancakeV3,
    SushiV3,
    UniswapV4,
}

/// 统一池子抽象 Trait：屏蔽 V2 / V3 / 外部 DEX 差异，供套利图搜索与寻优层直接调用
pub trait Pool: Send + Sync {
    fn address(&self) -> Address;
    fn protocol(&self) -> DexProtocol;
    fn token0(&self) -> Address;
    fn token1(&self) -> Address;
    /// 手续费（单位：pips，1_000_000 = 100%，如 3000 = 0.30%，500 = 0.05%）
    fn fee_pips(&self) -> u32;
    /// 集中流动性 Tick 间距（V2 恒定乘积池返回 0）
    fn tick_spacing(&self) -> i32 {
        0
    }

    /// 离线精确报价：给定输入代币和数量，返回预期输出数量
    fn quote_out(&self, token_in: Address, amount_in: U256) -> Result<U256>;

    /// 返回给定 token_in 对应的另一侧输出代币地址
    fn other_token(&self, token_in: Address) -> Option<Address> {
        if token_in == self.token0() {
            Some(self.token1())
        } else if token_in == self.token1() {
            Some(self.token0())
        } else {
            None
        }
    }

    /// 池子当前是否有可用流动性
    fn has_liquidity(&self) -> bool;
}

/// 枚举包装类型，避免高频路径搜索中的动态分发（`dyn Pool`）开销
#[derive(Debug, Clone)]
pub enum DexPool {
    UniswapV2(UniV2Pool),
    UniswapV3(UniV3Pool),
}

impl Pool for DexPool {
    fn address(&self) -> Address {
        match self {
            DexPool::UniswapV2(p) => p.address(),
            DexPool::UniswapV3(p) => p.address(),
        }
    }

    fn protocol(&self) -> DexProtocol {
        match self {
            DexPool::UniswapV2(p) => p.protocol(),
            DexPool::UniswapV3(p) => p.protocol(),
        }
    }

    fn token0(&self) -> Address {
        match self {
            DexPool::UniswapV2(p) => p.token0(),
            DexPool::UniswapV3(p) => p.token0(),
        }
    }

    fn token1(&self) -> Address {
        match self {
            DexPool::UniswapV2(p) => p.token1(),
            DexPool::UniswapV3(p) => p.token1(),
        }
    }

    fn fee_pips(&self) -> u32 {
        match self {
            DexPool::UniswapV2(p) => p.fee_pips(),
            DexPool::UniswapV3(p) => p.fee_pips(),
        }
    }

    fn tick_spacing(&self) -> i32 {
        match self {
            DexPool::UniswapV2(p) => p.tick_spacing(),
            DexPool::UniswapV3(p) => p.tick_spacing(),
        }
    }

    fn quote_out(&self, token_in: Address, amount_in: U256) -> Result<U256> {
        match self {
            DexPool::UniswapV2(p) => p.quote_out(token_in, amount_in),
            DexPool::UniswapV3(p) => p.quote_out(token_in, amount_in),
        }
    }

    fn has_liquidity(&self) -> bool {
        match self {
            DexPool::UniswapV2(p) => p.has_liquidity(),
            DexPool::UniswapV3(p) => p.has_liquidity(),
        }
    }
}
