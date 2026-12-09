use alloy::primitives::{Address, B256, U256};
use alloy::rpc::types::Log;
use alloy::sol_types::SolEvent;
use std::collections::{HashMap, HashSet};
use std::time::Instant;

use crate::config::base_addresses::UNISWAP_V4_POOL_MANAGER;
use crate::dex::{DexPool, DexProtocol, Pool};
use crate::rpc::abi::{
    IAerodromeV2Pool, IPancakeV3Pool, IUniswapV2Pair, IUniswapV3Pool, IUniswapV4PoolManager,
};

/// 池子状态更新通知事件（供 M3 套利策略引擎实时消费）
#[derive(Debug, Clone)]
pub struct PoolUpdateEvent {
    pub pool_address: Address,
    pub protocol: DexProtocol,
    pub block_number: Option<u64>,
    pub tx_hash: Option<B256>,
    /// 是否为链重组（Reorg）回滚日志（`log.removed == true`）
    pub is_reorg: bool,
    /// `true` 表示来自 Flashblocks 完整子块或 `newHeads` 区块边界信号，主循环应立即零等待排空求解（0ms drain delay）
    pub flush_immediately: bool,
    /// `true` 表示来自 Base 200ms Flashblocks 预确认流（所在 `block_number` 尚未封块，远程预模拟须使用 `pending` 块而非 `latest`/`number(N)`）
    pub is_flashblock: bool,
    /// 本机收到该 WS 日志时的单调时钟时间（用于全链路延迟埋点）
    pub received_at: Instant,
}

/// 本地内存池子状态仓（低延迟读写，无需反复查链；内置 Reorg 脏池隔离、V4 PoolId 索引、多路 WS 单调水位保护与快照克隆）
#[derive(Debug, Default, Clone)]
pub struct PoolStore {
    pools: HashMap<Address, DexPool>,
    /// Uniswap V4 32 字节 `PoolId` -> `PoolStore` 合成主键地址
    v4_pool_id_to_addr: HashMap<B256, Address>,
    /// 遭遇链重组（`log.removed == true`）但尚未完成 Multicall3 全量重同步的脏池集合
    dirty_pools: HashSet<Address>,
    /// 当前全量快照锚定的区块号（非 Reorg 日志若 `block_number <= snapshot_block` 一律拒收，防多路 WS 倒灌）
    snapshot_block: u64,
    /// 每个池子已应用的最新 `(block_number, log_index)` 水位（防 `EXTRA_WS_RPCS` 慢节点乱序覆盖新状态）
    last_applied_pos: HashMap<Address, (u64, u64)>,
}

impl PoolStore {
    pub fn new() -> Self {
        Self {
            pools: HashMap::new(),
            v4_pool_id_to_addr: HashMap::new(),
            dirty_pools: HashSet::new(),
            snapshot_block: 0,
            last_applied_pos: HashMap::new(),
        }
    }

    pub fn set_snapshot_block(&mut self, block: u64) {
        self.snapshot_block = block;
        self.last_applied_pos.retain(|_, (bn, _)| *bn > block);
    }

    pub fn snapshot_block(&self) -> u64 {
        self.snapshot_block
    }

    /// 单池定点自愈回写：用链上最新块高精确状态覆盖本地漂移池，并推进水位防止旧块日志回滚覆盖
    pub fn update_pool_from_resync(&mut self, pool: DexPool, synced_block: u64) {
        let addr = pool.address();
        self.upsert(pool);
        if synced_block > 0 {
            let entry = self.last_applied_pos.entry(addr).or_insert((0, 0));
            if (synced_block, u64::MAX) > *entry {
                *entry = (synced_block, u64::MAX);
            }
        }
    }

    fn is_stale_for_pool(&self, pool_addr: &Address, log: &Log) -> bool {
        let Some(bn) = log.block_number else {
            return false;
        };
        if self.snapshot_block > 0 && bn <= self.snapshot_block {
            return true;
        }
        if let Some(&(prev_bn, prev_li)) = self.last_applied_pos.get(pool_addr) {
            if bn < prev_bn {
                return true;
            }
            if bn == prev_bn {
                if let Some(li) = log.log_index {
                    if li <= prev_li {
                        return true;
                    }
                } else if prev_li == u64::MAX {
                    return true;
                }
            }
        }
        false
    }

    fn record_applied_pos(&mut self, pool_addr: Address, log: &Log) {
        if let Some(bn) = log.block_number {
            let li = log.log_index.unwrap_or(0);
            let entry = self.last_applied_pos.entry(pool_addr).or_insert((0, 0));
            if (bn, li) > *entry {
                *entry = (bn, li);
            }
        }
    }

    pub fn upsert(&mut self, pool: DexPool) {
        let addr = pool.address();
        if let DexPool::UniswapV3(ref v3) = pool {
            if let Some(pid) = v3.v4_pool_id {
                self.v4_pool_id_to_addr.insert(pid, addr);
            }
        }
        self.dirty_pools.remove(&addr);
        self.pools.insert(addr, pool);
    }

    pub fn get_v4_addr(&self, pool_id: &B256) -> Option<Address> {
        self.v4_pool_id_to_addr.get(pool_id).copied()
    }

    pub fn has_v4_pools(&self) -> bool {
        !self.v4_pool_id_to_addr.is_empty()
    }

    pub fn v4_pool_ids(&self) -> Vec<B256> {
        self.v4_pool_id_to_addr.keys().copied().collect()
    }

    pub fn all_tokens(&self) -> HashSet<Address> {
        let mut tokens = HashSet::new();
        for p in self.pools.values() {
            tokens.insert(p.token0());
            tokens.insert(p.token1());
        }
        tokens
    }

    pub fn retain<F>(&mut self, mut predicate: F)
    where
        F: FnMut(&Address, &DexPool) -> bool,
    {
        self.pools.retain(|addr, pool| predicate(addr, pool));
        self.v4_pool_id_to_addr
            .retain(|_, addr| self.pools.contains_key(addr));
        self.dirty_pools.retain(|addr| self.pools.contains_key(addr));
        self.last_applied_pos
            .retain(|addr, _| self.pools.contains_key(addr));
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

    /// 根据链上推送的 Raw Log 增量更新本地池子状态（支持 V2/V3/Aero/Pancake/Sushi/Uniswap V4，内置 `log.removed` 链重组回滚保护）
    pub fn apply_log(&mut self, log: &Log) -> Option<PoolUpdateEvent> {
        let received_at = Instant::now();
        let raw_addr = log.address();
        let topic0 = log.topic0()?;

        // Uniswap V4 单例 PoolManager 事件：通过 topic1 (PoolId) 映射到本地合成主键地址
        if raw_addr == UNISWAP_V4_POOL_MANAGER
            && (*topic0 == IUniswapV4PoolManager::Swap::SIGNATURE_HASH
                || *topic0 == IUniswapV4PoolManager::ModifyLiquidity::SIGNATURE_HASH)
        {
            let pool_id = *log.topics().get(1)?;
            let pool_addr = self.v4_pool_id_to_addr.get(&pool_id).copied()?;
            if !log.removed && self.is_stale_for_pool(&pool_addr, log) {
                return None;
            }
            let pool = self.pools.get_mut(&pool_addr)?;

            if log.removed {
                if let DexPool::UniswapV3(v3) = pool {
                    if *topic0 == IUniswapV4PoolManager::ModifyLiquidity::SIGNATURE_HASH {
                        if let Ok(decoded) =
                            IUniswapV4PoolManager::ModifyLiquidity::decode_log(&log.inner)
                        {
                            let tl = decoded.tickLower.as_i32();
                            let tu = decoded.tickUpper.as_i32();
                            if !decoded.liquidityDelta.is_zero() {
                                let abs_liq =
                                    u128::try_from(decoded.liquidityDelta.unsigned_abs())
                                        .unwrap_or(0);
                                if decoded.liquidityDelta.is_positive() {
                                    v3.apply_burn(tl, tu, abs_liq);
                                } else {
                                    v3.apply_mint(tl, tu, abs_liq);
                                }
                            }
                        }
                    }
                }
                self.dirty_pools.insert(pool_addr);
                return Some(PoolUpdateEvent {
                    pool_address: pool_addr,
                    protocol: DexProtocol::UniswapV4,
                    block_number: log.block_number,
                    tx_hash: log.transaction_hash,
                    is_reorg: true,
                    flush_immediately: false,
                    is_flashblock: false,
                    received_at,
                });
            }

            let mut applied_v4 = false;
            if let DexPool::UniswapV3(v3) = pool {
                if *topic0 == IUniswapV4PoolManager::Swap::SIGNATURE_HASH {
                    let decoded = IUniswapV4PoolManager::Swap::decode_log(&log.inner).ok()?;
                    v3.update_from_swap(
                        U256::from(decoded.sqrtPriceX96),
                        decoded.liquidity,
                        decoded.tick.as_i32(),
                    );
                    let fee_u32 = decoded.fee.to::<u32>();
                    if fee_u32 < 1_000_000 {
                        v3.fee_pips = fee_u32;
                    }
                    applied_v4 = true;
                } else if *topic0 == IUniswapV4PoolManager::ModifyLiquidity::SIGNATURE_HASH {
                    let decoded =
                        IUniswapV4PoolManager::ModifyLiquidity::decode_log(&log.inner).ok()?;
                    let tl = decoded.tickLower.as_i32();
                    let tu = decoded.tickUpper.as_i32();
                    if !decoded.liquidityDelta.is_zero() {
                        let abs_liq =
                            u128::try_from(decoded.liquidityDelta.unsigned_abs()).unwrap_or(0);
                        if decoded.liquidityDelta.is_positive() {
                            v3.apply_mint(tl, tu, abs_liq);
                        } else {
                            v3.apply_burn(tl, tu, abs_liq);
                        }
                    }
                    applied_v4 = true;
                }
            }
            if applied_v4 {
                self.record_applied_pos(pool_addr, log);
                return Some(PoolUpdateEvent {
                    pool_address: pool_addr,
                    protocol: DexProtocol::UniswapV4,
                    block_number: log.block_number,
                    tx_hash: log.transaction_hash,
                    is_reorg: false,
                    flush_immediately: false,
                    is_flashblock: false,
                    received_at,
                });
            }
            return None;
        }

        let pool_addr = raw_addr;
        if !log.removed && self.is_stale_for_pool(&pool_addr, log) {
            return None;
        }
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
                flush_immediately: false,
                is_flashblock: false,
                received_at,
            });
        }

        let ev = match pool {
            DexPool::UniswapV2(v2) if *topic0 == IUniswapV2Pair::Sync::SIGNATURE_HASH => {
                let decoded = IUniswapV2Pair::Sync::decode_log_data(log.data()).ok()?;
                v2.update_reserves(U256::from(decoded.reserve0), U256::from(decoded.reserve1));
                Some(PoolUpdateEvent {
                    pool_address: pool_addr,
                    protocol: v2.protocol,
                    block_number: log.block_number,
                    tx_hash: log.transaction_hash,
                    is_reorg: false,
                    flush_immediately: false,
                    is_flashblock: false,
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
                    flush_immediately: false,
                    is_flashblock: false,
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
                    flush_immediately: false,
                    is_flashblock: false,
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
                    flush_immediately: false,
                    is_flashblock: false,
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
                    flush_immediately: false,
                    is_flashblock: false,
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
                    flush_immediately: false,
                    is_flashblock: false,
                    received_at,
                })
            }
            _ => None,
        };
        if ev.is_some() {
            self.record_applied_pos(pool_addr, log);
        }
        ev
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

    #[test]
    fn test_apply_uniswap_v4_swap_and_modify_liquidity_logs() {
        use crate::dex::V4PoolKey;
        use alloy::primitives::aliases::U24;

        let key = V4PoolKey::hookless(Address::ZERO, USDC, 500, 10).unwrap();
        let pool_id = key.pool_id();
        let synth_addr = key.synthetic_address();
        let mut store = PoolStore::new();
        store.upsert(DexPool::UniswapV3(UniV3Pool::new_uniswap_v4(
            key,
            500,
            get_sqrt_ratio_at_tick(0).unwrap(),
            0,
            10_000u128,
        )));

        // 1. V4 Swap 事件更新价格/流动性/Tick/费率
        let new_sqrt_p = get_sqrt_ratio_at_tick(40).unwrap();
        let swap_ev = IUniswapV4PoolManager::Swap {
            id: pool_id,
            sender: address!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
            amount0: -1000i128,
            amount1: 1000i128,
            sqrtPriceX96: U160::from(new_sqrt_p),
            liquidity: 25_000u128,
            tick: I24::try_from(40).unwrap(),
            fee: U24::from(500u32),
        };
        let swap_log = Log {
            inner: alloy::primitives::Log::new_unchecked(
                UNISWAP_V4_POOL_MANAGER,
                vec![
                    IUniswapV4PoolManager::Swap::SIGNATURE_HASH,
                    pool_id,
                    swap_ev.sender.into_word(),
                ],
                swap_ev.encode_data().into(),
            ),
            block_hash: None,
            block_number: Some(500),
            block_timestamp: None,
            transaction_hash: None,
            transaction_index: None,
            log_index: Some(1),
            removed: false,
        };
        let ev1 = store.apply_log(&swap_log).expect("should decode V4 Swap");
        assert_eq!(ev1.protocol, DexProtocol::UniswapV4);
        assert_eq!(ev1.pool_address, synth_addr);
        if let Some(DexPool::UniswapV3(p)) = store.get(&synth_addr) {
            assert_eq!(p.sqrt_price_x96, new_sqrt_p);
            assert_eq!(p.liquidity, 25_000u128);
            assert_eq!(p.tick, 40);
            assert_eq!(p.token0, WETH); // 原生 ETH 自动归一化为 WETH
        } else {
            panic!("expected V4 pool");
        }

        // 2. V4 ModifyLiquidity (+5000) 更新活跃流动性与 Tick 净变化
        let mod_ev = IUniswapV4PoolManager::ModifyLiquidity {
            id: pool_id,
            sender: address!("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"),
            tickLower: I24::try_from(0).unwrap(),
            tickUpper: I24::try_from(100).unwrap(),
            liquidityDelta: I256::try_from(5_000i64).unwrap(),
            salt: B256::ZERO,
        };
        let mod_log = Log {
            inner: alloy::primitives::Log::new_unchecked(
                UNISWAP_V4_POOL_MANAGER,
                vec![
                    IUniswapV4PoolManager::ModifyLiquidity::SIGNATURE_HASH,
                    pool_id,
                    mod_ev.sender.into_word(),
                ],
                mod_ev.encode_data().into(),
            ),
            block_hash: None,
            block_number: Some(501),
            block_timestamp: None,
            transaction_hash: None,
            transaction_index: None,
            log_index: Some(2),
            removed: false,
        };
        assert!(store.apply_log(&mod_log).is_some());
        if let Some(DexPool::UniswapV3(p)) = store.get(&synth_addr) {
            assert_eq!(p.liquidity, 30_000u128);
            assert_eq!(p.ticks.get(&0), Some(&5_000i128));
            assert_eq!(p.ticks.get(&100), Some(&-5_000i128));
        }
    }

    #[test]
    fn test_apply_log_ignores_stale_and_out_of_order_logs() {
        let pool_addr = address!("9999999999999999999999999999999999999999");
        let mut store = PoolStore::new();
        store.upsert(DexPool::UniswapV3(UniV3Pool::new(
            pool_addr,
            WETH,
            USDC,
            10_000,
            200,
            get_sqrt_ratio_at_tick(100).unwrap(),
            100,
            1_000_000u128,
        )));
        store.set_snapshot_block(500);

        let make_swap = |blk: u64, li: u64, tick: i32, liq: u128| {
            let sp = get_sqrt_ratio_at_tick(tick).unwrap();
            let ev = IUniswapV3Pool::Swap {
                sender: Address::ZERO,
                recipient: Address::ZERO,
                amount0: I256::ZERO,
                amount1: I256::ZERO,
                sqrtPriceX96: U160::from(sp),
                liquidity: liq,
                tick: I24::try_from(tick).unwrap(),
            };
            Log {
                inner: alloy::primitives::Log::new_unchecked(
                    pool_addr,
                    vec![
                        IUniswapV3Pool::Swap::SIGNATURE_HASH,
                        Address::ZERO.into_word(),
                        Address::ZERO.into_word(),
                    ],
                    ev.encode_data().into(),
                ),
                block_hash: None,
                block_number: Some(blk),
                block_timestamp: None,
                transaction_hash: None,
                transaction_index: None,
                log_index: Some(li),
                removed: false,
            }
        };

        // 1. <= snapshot_block(500) 的慢 WS 日志必须被拦截
        assert!(store.apply_log(&make_swap(500, 10, 50, 999)).is_none());
        assert!(store.apply_log(&make_swap(499, 99, 50, 999)).is_none());

        // 2. 块 501 log_index=20 正常应用
        assert!(store.apply_log(&make_swap(501, 20, 120, 2_000_000)).is_some());

        // 3. 慢节点随后推来同块更早 log_index=5 或更旧块，不得覆盖新状态
        assert!(store.apply_log(&make_swap(501, 5, 90, 500_000)).is_none());
        assert!(store.apply_log(&make_swap(501, 20, 90, 500_000)).is_none());
        if let Some(DexPool::UniswapV3(v3)) = store.get(&pool_addr) {
            assert_eq!(v3.tick, 120);
            assert_eq!(v3.liquidity, 2_000_000);
        }

        // 4. 定点自愈到块 502 后，块 502 任意旧日志均不可倒灌，块 503 正常更新
        let synced = DexPool::UniswapV3(UniV3Pool::new(
            pool_addr,
            WETH,
            USDC,
            10_000,
            200,
            get_sqrt_ratio_at_tick(150).unwrap(),
            150,
            3_000_000u128,
        ));
        store.update_pool_from_resync(synced, 502);
        assert!(store.apply_log(&make_swap(502, 999, 111, 111)).is_none());
        assert!(store.apply_log(&make_swap(503, 1, 160, 3_500_000)).is_some());
        if let Some(DexPool::UniswapV3(v3)) = store.get(&pool_addr) {
            assert_eq!(v3.tick, 160);
            assert_eq!(v3.liquidity, 3_500_000);
        }
    }
}
