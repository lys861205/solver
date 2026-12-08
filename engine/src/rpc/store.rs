use alloy::primitives::{Address, B256, U256};
use alloy::rpc::types::Log;
use alloy::sol_types::SolEvent;
use std::collections::{HashMap, HashSet};
use std::time::Instant;

use crate::dex::{DexPool, DexProtocol, Pool};
use crate::rpc::abi::{IAerodromeV2Pool, IPancakeV3Pool, IUniswapV2Pair, IUniswapV3Pool};

/// 池子状态更新通知事件（供 M3 套利策略引擎实时消费）
#[derive(Debug, Clone)]
pub struct PoolUpdateEvent {
    pub pool_address: Address,
    pub protocol: DexProtocol,
    pub block_number: Option<u64>,
    pub tx_hash: Option<B256>,
    /// 是否为链重组（Reorg）回滚日志（`log.removed == true`）
    pub is_reorg: bool,
    /// 本机收到该 WS 日志时的单调时钟时间（用于全链路延迟埋点）
    pub received_at: Instant,
}

/// 本地内存池子状态仓（低延迟读写，无需反复查链；内置 Reorg 脏池隔离与快照克隆）
#[derive(Debug, Default, Clone)]
pub struct PoolStore {
    pools: HashMap<Address, DexPool>,
    /// 遭遇链重组（`log.removed == true`）但尚未完成 Multicall3 全量重同步的脏池集合
    dirty_pools: HashSet<Address>,
}

impl PoolStore {
    pub fn new() -> Self {
        Self {
            pools: HashMap::new(),
            dirty_pools: HashSet::new(),
        }
    }

    pub fn upsert(&mut self, pool: DexPool) {
        let addr = pool.address();
        self.dirty_pools.remove(&addr);
        self.pools.insert(addr, pool);
    }

    pub fn is_dirty(&self, address: &Address) -> bool {
        self.dirty_pools.contains(address)
    }

    pub fn mark_dirty(&mut self, address: Address) {
        self.dirty_pools.insert(address);
    }

    pub fn clear_dirty(&mut self, address: &Address) {
        self.dirty_pools.remove(address);
    }

    pub fn dirty_count(&self) -> usize {
        self.dirty_pools.len()
    }

    pub fn get(&self, address: &Address) -> Option<&DexPool> {
        self.pools.get(address)
    }

    pub fn get_mut(&mut self, address: &Address) -> Option<&mut DexPool> {
        self.pools.get_mut(address)
    }

    pub fn addresses(&self) -> Vec<Address> {
        self.pools.keys().copied().collect()
    }

    pub fn len(&self) -> usize {
        self.pools.len()
    }

    pub fn is_empty(&self) -> bool {
        self.pools.is_empty()
    }

    pub fn all_pools(&self) -> impl Iterator<Item = &DexPool> {
        self.pools.values()
    }

    /// 根据链上推送的 Raw Log 增量更新本地池子状态（内置 `log.removed` 链重组回滚保护）
    pub fn apply_log(&mut self, log: &Log) -> Option<PoolUpdateEvent> {
        let received_at = Instant::now();
        let pool_addr = log.address();
        let topic0 = log.topic0()?;
        let pool = self.pools.get_mut(&pool_addr)?;

        if log.removed {
            let protocol = pool.protocol();
            if let DexPool::UniswapV3(v3) = pool {
                if *topic0 == IUniswapV3Pool::Mint::SIGNATURE_HASH {
                    if let Ok(decoded) = IUniswapV3Pool::Mint::decode_log(&log.inner) {
                        v3.apply_burn(
                            decoded.tickLower.as_i32(),
                            decoded.tickUpper.as_i32(),
                            decoded.amount,
                        );
                    }
                } else if *topic0 == IUniswapV3Pool::Burn::SIGNATURE_HASH {
                    if let Ok(decoded) = IUniswapV3Pool::Burn::decode_log(&log.inner) {
                        v3.apply_mint(
                            decoded.tickLower.as_i32(),
                            decoded.tickUpper.as_i32(),
                            decoded.amount,
                        );
                    }
                }
            }
            // Swap / Sync 日志无法从单条 removed 事件无损回滚，立刻隔离脏池直至 Multicall3 全量自愈完成
            self.dirty_pools.insert(pool_addr);
            return Some(PoolUpdateEvent {
                pool_address: pool_addr,
                protocol,
                block_number: log.block_number,
                tx_hash: log.transaction_hash,
                is_reorg: true,
                received_at,
            });
        }

        match pool {
            DexPool::UniswapV2(v2) if *topic0 == IUniswapV2Pair::Sync::SIGNATURE_HASH => {
                let decoded = IUniswapV2Pair::Sync::decode_log_data(log.data()).ok()?;
                v2.update_reserves(U256::from(decoded.reserve0), U256::from(decoded.reserve1));
                Some(PoolUpdateEvent {
                    pool_address: pool_addr,
                    protocol: v2.protocol,
                    block_number: log.block_number,
                    tx_hash: log.transaction_hash,
                    is_reorg: false,
                    received_at,
                })
            }
            DexPool::UniswapV2(v2) if *topic0 == IAerodromeV2Pool::Sync::SIGNATURE_HASH => {
                let decoded = IAerodromeV2Pool::Sync::decode_log_data(log.data()).ok()?;
                v2.update_reserves(decoded.reserve0, decoded.reserve1);
                Some(PoolUpdateEvent {
                    pool_address: pool_addr,
                    protocol: v2.protocol,
                    block_number: log.block_number,
                    tx_hash: log.transaction_hash,
                    is_reorg: false,
                    received_at,
                })
            }
            DexPool::UniswapV3(v3) if *topic0 == IUniswapV3Pool::Swap::SIGNATURE_HASH => {
                let decoded = IUniswapV3Pool::Swap::decode_log_data(log.data()).ok()?;
                v3.update_from_swap(
                    U256::from(decoded.sqrtPriceX96),
                    decoded.liquidity,
                    decoded.tick.as_i32(),
                );
                Some(PoolUpdateEvent {
                    pool_address: pool_addr,
                    protocol: v3.protocol,
                    block_number: log.block_number,
                    tx_hash: log.transaction_hash,
                    is_reorg: false,
                    received_at,
                })
            }
            DexPool::UniswapV3(v3) if *topic0 == IPancakeV3Pool::Swap::SIGNATURE_HASH => {
                let decoded = IPancakeV3Pool::Swap::decode_log_data(log.data()).ok()?;
                v3.update_from_swap(
                    U256::from(decoded.sqrtPriceX96),
                    decoded.liquidity,
                    decoded.tick.as_i32(),
                );
                Some(PoolUpdateEvent {
                    pool_address: pool_addr,
                    protocol: v3.protocol,
                    block_number: log.block_number,
                    tx_hash: log.transaction_hash,
                    is_reorg: false,
                    received_at,
                })
            }
            DexPool::UniswapV3(v3) if *topic0 == IUniswapV3Pool::Mint::SIGNATURE_HASH => {
                let decoded = IUniswapV3Pool::Mint::decode_log(&log.inner).ok()?;
                v3.apply_mint(
                    decoded.tickLower.as_i32(),
                    decoded.tickUpper.as_i32(),
                    decoded.amount,
                );
                Some(PoolUpdateEvent {
                    pool_address: pool_addr,
                    protocol: v3.protocol,
                    block_number: log.block_number,
                    tx_hash: log.transaction_hash,
                    is_reorg: false,
                    received_at,
                })
            }
            DexPool::UniswapV3(v3) if *topic0 == IUniswapV3Pool::Burn::SIGNATURE_HASH => {
                let decoded = IUniswapV3Pool::Burn::decode_log(&log.inner).ok()?;
                v3.apply_burn(
                    decoded.tickLower.as_i32(),
                    decoded.tickUpper.as_i32(),
                    decoded.amount,
                );
                Some(PoolUpdateEvent {
                    pool_address: pool_addr,
                    protocol: v3.protocol,
                    block_number: log.block_number,
                    tx_hash: log.transaction_hash,
                    is_reorg: false,
                    received_at,
                })
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::base_addresses::{USDC, WETH};
    use crate::dex::{UniV2Pool, UniV3Pool};
    use crate::math::v3::get_sqrt_ratio_at_tick;
    use alloy::primitives::{address, aliases::I24, aliases::U112, aliases::U160, I256};

    #[test]
    fn test_apply_v2_sync_log_updates_reserves() {
        let pool_addr = address!("1111111111111111111111111111111111111111");
        let mut store = PoolStore::new();
        store.upsert(DexPool::UniswapV2(UniV2Pool::new(
            pool_addr,
            WETH,
            USDC,
            U256::from(100u64),
            U256::from(200u64),
        )));

        let ev = IUniswapV2Pair::Sync {
            reserve0: U112::from(500u64),
            reserve1: U112::from(900u64),
        };
        let prim_log = alloy::primitives::Log::new_unchecked(
            pool_addr,
            vec![IUniswapV2Pair::Sync::SIGNATURE_HASH],
            ev.encode_data().into(),
        );
        let rpc_log = Log {
            inner: prim_log,
            block_hash: None,
            block_number: Some(12345),
            block_timestamp: None,
            transaction_hash: None,
            transaction_index: None,
            log_index: None,
            removed: false,
        };

        let update = store.apply_log(&rpc_log).expect("should decode Sync");
        assert_eq!(update.protocol, DexProtocol::UniswapV2);
        assert_eq!(update.block_number, Some(12345));

        match store.get(&pool_addr).unwrap() {
            DexPool::UniswapV2(p) => {
                assert_eq!(p.reserve0, U256::from(500u64));
                assert_eq!(p.reserve1, U256::from(900u64));
            }
            _ => panic!("expected V2"),
        }
    }

    #[test]
    fn test_apply_v3_swap_log_updates_slot0_and_liquidity() {
        let pool_addr = address!("2222222222222222222222222222222222222222");
        let mut store = PoolStore::new();
        store.upsert(DexPool::UniswapV3(UniV3Pool::new(
            pool_addr,
            WETH,
            USDC,
            500,
            10,
            get_sqrt_ratio_at_tick(0).unwrap(),
            0,
            1_000_000u128,
        )));

        let new_sqrt_p = get_sqrt_ratio_at_tick(100).unwrap();
        let ev = IUniswapV3Pool::Swap {
            sender: address!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
            recipient: address!("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"),
            amount0: I256::try_from(-1000i64).unwrap(),
            amount1: I256::try_from(1000i64).unwrap(),
            sqrtPriceX96: U160::from(new_sqrt_p),
            liquidity: 2_500_000u128,
            tick: I24::try_from(100).unwrap(),
        };
        let prim_log = alloy::primitives::Log::new_unchecked(
            pool_addr,
            vec![
                IUniswapV3Pool::Swap::SIGNATURE_HASH,
                ev.sender.into_word(),
                ev.recipient.into_word(),
            ],
            ev.encode_data().into(),
        );
        let rpc_log = Log {
            inner: prim_log,
            block_hash: None,
            block_number: Some(99999),
            block_timestamp: None,
            transaction_hash: None,
            transaction_index: None,
            log_index: None,
            removed: false,
        };

        let update = store.apply_log(&rpc_log).expect("should decode Swap");
        assert_eq!(update.protocol, DexProtocol::UniswapV3);

        match store.get(&pool_addr).unwrap() {
            DexPool::UniswapV3(p) => {
                assert_eq!(p.sqrt_price_x96, new_sqrt_p);
                assert_eq!(p.liquidity, 2_500_000u128);
                assert_eq!(p.tick, 100);
            }
            _ => panic!("expected V3"),
        }
    }

    #[test]
    fn test_apply_v3_mint_and_burn_updates_ticks_and_liquidity() {
        let pool_addr = address!("3333333333333333333333333333333333333333");
        let mut store = PoolStore::new();
        store.upsert(DexPool::UniswapV3(UniV3Pool::new(
            pool_addr,
            WETH,
            USDC,
            500,
            10,
            get_sqrt_ratio_at_tick(0).unwrap(),
            0,
            1_000u128,
        )));

        let mint_ev = IUniswapV3Pool::Mint {
            sender: address!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
            owner: address!("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"),
            tickLower: I24::try_from(-20).unwrap(),
            tickUpper: I24::try_from(20).unwrap(),
            amount: 500u128,
            amount0: U256::from(100u64),
            amount1: U256::from(100u64),
        };
        let mint_log = Log {
            inner: alloy::primitives::Log::new_unchecked(
                pool_addr,
                vec![
                    IUniswapV3Pool::Mint::SIGNATURE_HASH,
                    mint_ev.owner.into_word(),
                    alloy::primitives::B256::from(I256::try_from(-20i32).unwrap()),
                    alloy::primitives::B256::from(I256::try_from(20i32).unwrap()),
                ],
                mint_ev.encode_data().into(),
            ),
            block_hash: None,
            block_number: Some(100),
            block_timestamp: None,
            transaction_hash: None,
            transaction_index: None,
            log_index: None,
            removed: false,
        };

        assert!(store.apply_log(&mint_log).is_some());
        match store.get(&pool_addr).unwrap() {
            DexPool::UniswapV3(p) => {
                assert_eq!(p.liquidity, 1_500u128);
                assert_eq!(p.ticks.get(&-20), Some(&500i128));
                assert_eq!(p.ticks.get(&20), Some(&-500i128));
            }
            _ => panic!("expected V3"),
        }

        // Burn 掉同样的流动性后应精确恢复原状
        if let Some(DexPool::UniswapV3(p)) = store.pools.get_mut(&pool_addr) {
            p.apply_burn(-20, 20, 500u128);
            assert_eq!(p.liquidity, 1_000u128);
            assert!(p.ticks.is_empty());
        }
    }

    #[test]
    fn test_apply_removed_mint_reverses_v3_liquidity_and_flags_reorg() {
        let pool_addr = address!("4444444444444444444444444444444444444444");
        let mut store = PoolStore::new();
        store.upsert(DexPool::UniswapV3(UniV3Pool::new(
            pool_addr,
            WETH,
            USDC,
            500,
            10,
            get_sqrt_ratio_at_tick(0).unwrap(),
            0,
            1_000u128,
        )));

        let mint_ev = IUniswapV3Pool::Mint {
            sender: address!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
            owner: address!("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"),
            tickLower: I24::try_from(-20).unwrap(),
            tickUpper: I24::try_from(20).unwrap(),
            amount: 500u128,
            amount0: U256::from(100u64),
            amount1: U256::from(100u64),
        };
        let mut log = Log {
            inner: alloy::primitives::Log::new_unchecked(
                pool_addr,
                vec![
                    IUniswapV3Pool::Mint::SIGNATURE_HASH,
                    mint_ev.owner.into_word(),
                    alloy::primitives::B256::from(I256::try_from(-20i32).unwrap()),
                    alloy::primitives::B256::from(I256::try_from(20i32).unwrap()),
                ],
                mint_ev.encode_data().into(),
            ),
            block_hash: None,
            block_number: Some(100),
            block_timestamp: None,
            transaction_hash: None,
            transaction_index: None,
            log_index: None,
            removed: false,
        };

        let ev1 = store.apply_log(&log).unwrap();
        assert!(!ev1.is_reorg);
        if let Some(DexPool::UniswapV3(p)) = store.get(&pool_addr) {
            assert_eq!(p.liquidity, 1_500u128);
        }

        // 模拟 Reorg 回滚该 Mint 日志：流动性与 tick 必须精确还原并标记 is_reorg = true 且隔离脏池
        log.removed = true;
        let ev2 = store.apply_log(&log).unwrap();
        assert!(ev2.is_reorg);
        assert!(store.is_dirty(&pool_addr));
        if let Some(DexPool::UniswapV3(p)) = store.get(&pool_addr) {
            assert_eq!(p.liquidity, 1_000u128);
            assert!(p.ticks.is_empty());
        }
    }
}
