use alloy::primitives::Address;
use std::collections::{HashMap, HashSet};

use crate::dex::{DexProtocol, Pool};
use crate::rpc::store::PoolStore;

/// 套利路径中的单跳兑换步骤
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwapHop {
    pub pool_address: Address,
    pub protocol: DexProtocol,
    pub fee_pips: u32,
    pub tick_spacing: i32,
    /// `true` 表示 `token_in == pool.token0()`（常量，避免链上复核时重复查 `token0()`）
    pub zero_for_one: bool,
    pub token_in: Address,
    pub token_out: Address,
}

/// 一条完整的套利闭环（起点代币 == 终点代币，如 WETH -> ... -> WETH）
#[derive(Debug, Clone)]
pub struct ArbCycle {
    pub base_token: Address,
    pub hops: Vec<SwapHop>,
}

/// 代币流动性图与预索引套利闭环（支持多本位币 + 旋转去重 + 按池子倒排索引）
#[derive(Debug, Default, Clone)]
pub struct ArbGraph {
    pub base_tokens: Vec<Address>,
    pub cycles: Vec<ArbCycle>,
    /// pool_address -> 受该池子价格变动影响的闭环下标列表
    pool_to_cycles: HashMap<Address, Vec<usize>>,
}

/// 判断协议是否属于 V2/AeroV2（支持推币入池 `directToSecond` 省气模式）
#[inline]
fn is_v2_family_proto(protocol: DexProtocol) -> bool {
    matches!(
        protocol,
        DexProtocol::UniswapV2 | DexProtocol::AerodromeV2 | DexProtocol::AerodromeStable
    )
}

/// 判断协议是否属于 V3/CL（支持 `recipient = nextPool` 直接出币给下一跳 V2 池）
#[inline]
fn is_v3_family_proto(protocol: DexProtocol) -> bool {
    matches!(
        protocol,
        DexProtocol::UniswapV3
            | DexProtocol::AerodromeSlipstream
            | DexProtocol::PancakeV3
            | DexProtocol::SushiV3
    )
}

/// 若混合 V2/V3 闭环当前未以 `V3 -> V2` 起始，且旋转后起点仍属于 `base_set`，
/// 则优先旋转为 `V3 -> V2` 起始，使链上 `ArbExecutor` 自动触发 `directToSecond`（每条混合环省 ~25k-35k Gas）。
fn orient_cycle_for_direct_to_second(
    hops: &mut [SwapHop],
    base_set: &HashSet<Address>,
    default_base: Address,
) -> Address {
    let n = hops.len();
    if n < 2 {
        return default_base;
    }
    // 已经是 V3->V2 起始，或纯 V3（已走逆序嵌套省气）、或 V4 起始（V4->V2 本身已支持直连 take），无需旋转
    if (is_v3_family_proto(hops[0].protocol) && is_v2_family_proto(hops[1].protocol))
        || hops.iter().all(|h| is_v3_family_proto(h.protocol))
        || hops[0].protocol == DexProtocol::UniswapV4
    {
        return default_base;
    }
    for shift in 1..n {
        let next = (shift + 1) % n;
        if is_v3_family_proto(hops[shift].protocol)
            && is_v2_family_proto(hops[next].protocol)
            && base_set.contains(&hops[shift].token_in)
        {
            hops.rotate_left(shift);
            return hops[0].token_in;
        }
    }
    default_base
}

/// 生成有向池子闭环的旋转规范键：确保 `WETH->USDC->WETH` 与 `USDC->WETH->USDC` 不被重复收录
fn canonical_cycle_key(hops: &[(Address, bool)]) -> Vec<(Address, bool)> {
    let n = hops.len();
    let mut best = hops.to_vec();
    for shift in 1..n {
        let mut rotated = Vec::with_capacity(n);
        rotated.extend_from_slice(&hops[shift..]);
        rotated.extend_from_slice(&hops[..shift]);
        if rotated < best {
            best = rotated;
        }
    }
    best
}

impl ArbGraph {
    /// 从当前内存池仓构建单个本位币的 2 跳与 3 跳闭环（向后兼容入口）
    pub fn build(store: &PoolStore, base_token: Address) -> Self {
        Self::build_multi_base(store, &[base_token])
    }

    /// 从当前内存池仓按优先级为多个本位币（如 WETH / USDC / cbBTC / AERO）构建 2~3 跳闭环，
    /// 并对同向循环位移自动去重，优先保留高优先级本位币作为起点。
    pub fn build_multi_base(store: &PoolStore, base_tokens: &[Address]) -> Self {
        Self::build_multi_base_with_hops(store, base_tokens, 3)
    }

    /// 与 [`Self::build_multi_base`] 相同，但可配置闭环最大跳数（2~4）。
    /// 4 跳会显著增加闭环数量与运行期 CPU 开销，仅在确需覆盖更长路径时启用。
    pub fn build_multi_base_with_hops(
        store: &PoolStore,
        base_tokens: &[Address],
        max_hops: u32,
    ) -> Self {
        let max_hops = max_hops.clamp(2, 4) as usize;
        // 单跳边：(pool, token_out, protocol, fee_pips, tick_spacing, zero_for_one)
        type Edge = (Address, Address, DexProtocol, u32, i32, bool);
        let mut adj: HashMap<Address, Vec<Edge>> = HashMap::new();

        for pool in store.all_pools() {
            if !pool.has_liquidity() {
                continue;
            }
            let addr = pool.address();
            let proto = pool.protocol();
            let fee = pool.fee_pips();
            let ts = pool.tick_spacing();
            let t0 = pool.token0();
            let t1 = pool.token1();

            adj.entry(t0).or_default().push((addr, t1, proto, fee, ts, true));
            adj.entry(t1).or_default().push((addr, t0, proto, fee, ts, false));
        }

        // 闭环总数安全上限，防止 4 跳在高连接度图上规模失控
        const MAX_CYCLES: usize = 200_000;

        let mut cycles = Vec::new();
        let mut seen_keys: HashSet<Vec<(Address, bool)>> = HashSet::new();
        let base_set: HashSet<Address> = base_tokens.iter().copied().collect();

        fn hop_of(
            token_in: Address,
            edge: &(Address, Address, DexProtocol, u32, i32, bool),
        ) -> SwapHop {
            SwapHop {
                pool_address: edge.0,
                protocol: edge.2,
                fee_pips: edge.3,
                tick_spacing: edge.4,
                zero_for_one: edge.5,
                token_in,
                token_out: edge.1,
            }
        }

        fn visit(
            adj: &HashMap<Address, Vec<(Address, Address, DexProtocol, u32, i32, bool)>>,
            base: Address,
            base_set: &HashSet<Address>,
            max_hops: usize,
            path: &mut Vec<SwapHop>,
            visited_pools: &mut HashSet<Address>,
            cycles: &mut Vec<ArbCycle>,
            seen_keys: &mut HashSet<Vec<(Address, bool)>>,
        ) -> bool {
            if cycles.len() >= MAX_CYCLES {
                return false;
            }
            let tail_token = match path.last() {
                Some(h) => h.token_out,
                None => return true,
            };
            let Some(edges) = adj.get(&tail_token) else {
                return true;
            };
            for edge in edges {
                if visited_pools.contains(&edge.0) {
                    continue;
                }
                let hop = hop_of(tail_token, edge);

                if edge.1 == base {
                    // 闭环必须至少 2 跳且不超过 max_hops
                    if path.len() + 1 >= 2 && path.len() + 1 <= max_hops {
                        let mut key_hops: Vec<(Address, bool)> =
                            path.iter().map(|h| (h.pool_address, h.zero_for_one)).collect();
                        key_hops.push((hop.pool_address, hop.zero_for_one));
                        let key = canonical_cycle_key(&key_hops);
                        if seen_keys.insert(key) {
                            let mut hops = path.clone();
                            hops.push(hop);
                            let oriented_base =
                                orient_cycle_for_direct_to_second(&mut hops, base_set, base);
                            cycles.push(ArbCycle {
                                base_token: oriented_base,
                                hops,
                            });
                        }
                    }
                    continue;
                }

                // 扩展一条非闭合边（需为后续闭合边预留一跳空间）
                if path.len() + 1 < max_hops {
                    visited_pools.insert(edge.0);
                    path.push(hop);
                    if !visit(
                        adj,
                        base,
                        base_set,
                        max_hops,
                        path,
                        visited_pools,
                        cycles,
                        seen_keys,
                    ) {
                        path.pop();
                        visited_pools.remove(&edge.0);
                        return false;
                    }
                    path.pop();
                    visited_pools.remove(&edge.0);
                }
            }
            true
        }

        for &base_token in base_tokens {
            let Some(first_edges) = adj.get(&base_token) else {
                continue;
            };
            for edge in first_edges {
                let mut path: Vec<SwapHop> = vec![hop_of(base_token, edge)];
                let mut visited_pools: HashSet<Address> = HashSet::from([edge.0]);
                if !visit(
                    &adj,
                    base_token,
                    &base_set,
                    max_hops,
                    &mut path,
                    &mut visited_pools,
                    &mut cycles,
                    &mut seen_keys,
                ) {
                    break;
                }
            }
        }

        let mut pool_to_cycles: HashMap<Address, Vec<usize>> = HashMap::new();
        for (idx, cycle) in cycles.iter().enumerate() {
            for hop in &cycle.hops {
                pool_to_cycles.entry(hop.pool_address).or_default().push(idx);
            }
        }

        Self {
            base_tokens: base_tokens.to_vec(),
            cycles,
            pool_to_cycles,
        }
    }

    /// 返回包含指定池子的所有候选闭环（仅重算受影响的路线）
    pub fn affected_cycles(&self, pool_address: &Address) -> Vec<&ArbCycle> {
        self.pool_to_cycles
            .get(pool_address)
            .map(|indices| indices.iter().map(|&i| &self.cycles[i]).collect())
            .unwrap_or_default()
    }

    /// 批量合并多个变动池子对应的候选闭环并去重（供同块 Drain-per-Batch 合并求解使用）
    pub fn affected_cycles_for_pools(&self, pools: &HashSet<Address>) -> Vec<&ArbCycle> {
        let mut seen = HashSet::new();
        let mut result = Vec::new();
        for pool in pools {
            if let Some(indices) = self.pool_to_cycles.get(pool) {
                for &idx in indices {
                    if seen.insert(idx) {
                        result.push(&self.cycles[idx]);
                    }
                }
            }
        }
        result
    }

    /// 轻量就地同步动态费率（如 Aerodrome Slipstream `getSwapFee` 变更）：
    /// 仅更新受影响池子关联的 `SwapHop.fee_pips` 并返回新图副本；若无任何跳费率变化则返回 `None`。
    pub fn with_updated_pool_fees(&self, fee_updates: &HashMap<Address, u32>) -> Option<Self> {
        if fee_updates.is_empty() {
            return None;
        }
        let mut any_affected = false;
        for addr in fee_updates.keys() {
            if self.pool_to_cycles.contains_key(addr) {
                any_affected = true;
                break;
            }
        }
        if !any_affected {
            return None;
        }

        let mut next = self.clone();
        let mut changed = false;
        for (&pool_addr, &new_fee) in fee_updates {
            if let Some(cycle_indices) = next.pool_to_cycles.get(&pool_addr) {
                for &idx in cycle_indices {
                    if let Some(cycle) = next.cycles.get_mut(idx) {
                        for hop in &mut cycle.hops {
                            if hop.pool_address == pool_addr && hop.fee_pips != new_fee {
                                hop.fee_pips = new_fee;
                                changed = true;
                            }
                        }
                    }
                }
            }
        }
        changed.then_some(next)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::base_addresses::{USDC, WETH};
    use crate::dex::{DexPool, UniV3Pool};
    use crate::math::v3::get_sqrt_ratio_at_tick;
    use alloy::primitives::address;

    #[test]
    fn test_with_updated_pool_fees_syncs_affected_hops_without_rebuilding_graph() {
        let mut store = PoolStore::new();
        let p_aero = address!("0000000000000000000000000000000000000a01");
        let p_uni = address!("0000000000000000000000000000000000000b02");
        store.upsert(DexPool::UniswapV3(UniV3Pool::new_aerodrome_cl(
            p_aero,
            WETH,
            USDC,
            500,
            100,
            get_sqrt_ratio_at_tick(0).unwrap(),
            0,
            1_000_000u128,
        )));
        store.upsert(DexPool::UniswapV3(UniV3Pool::new(
            p_uni,
            WETH,
            USDC,
            500,
            10,
            get_sqrt_ratio_at_tick(0).unwrap(),
            0,
            1_000_000u128,
        )));

        let graph = ArbGraph::build(&store, WETH);
        assert_eq!(graph.cycles.len(), 2);

        // 费率未变化时返回 None（避免无谓克隆）
        let mut same = HashMap::new();
        same.insert(p_aero, 500u32);
        assert!(graph.with_updated_pool_fees(&same).is_none());

        // 费率变化后仅同步 p_aero 对应跳，不影响 p_uni
        let mut updates = HashMap::new();
        updates.insert(p_aero, 1250u32);
        let updated = graph
            .with_updated_pool_fees(&updates)
            .expect("should produce updated graph");
        for cycle in &updated.cycles {
            for hop in &cycle.hops {
                if hop.pool_address == p_aero {
                    assert_eq!(hop.fee_pips, 1250);
                } else {
                    assert_eq!(hop.fee_pips, 500);
                }
            }
        }
    }

    #[test]
    fn test_mixed_v2_v3_cycle_rotates_to_v3_first_for_direct_to_second() {
        use crate::dex::UniV2Pool;
        use alloy::primitives::U256;

        let mut store = PoolStore::new();
        let p_v2 = address!("0000000000000000000000000000000000000201");
        let p_v3 = address!("0000000000000000000000000000000000000301");
        store.upsert(DexPool::UniswapV2(UniV2Pool::new(
            p_v2,
            WETH,
            USDC,
            U256::from(100_000_000u64),
            U256::from(100_000_000u64),
        )));
        store.upsert(DexPool::UniswapV3(UniV3Pool::new(
            p_v3,
            WETH,
            USDC,
            500,
            10,
            get_sqrt_ratio_at_tick(0).unwrap(),
            0,
            1_000_000u128,
        )));

        // 多本位币模式下，两个方向都应自动旋转为 V3 首跳 -> V2 次跳，触发 directToSecond 省气
        let graph = ArbGraph::build_multi_base(&store, &[WETH, USDC]);
        assert_eq!(graph.cycles.len(), 2);
        for cycle in &graph.cycles {
            assert_eq!(cycle.hops[0].protocol, DexProtocol::UniswapV3);
            assert_eq!(cycle.hops[1].protocol, DexProtocol::UniswapV2);
            assert_eq!(cycle.base_token, cycle.hops[0].token_in);
        }

        // 单本位币模式下，若次级代币不在 base_tokens 内，保持原起点不变
        let single = ArbGraph::build(&store, WETH);
        assert_eq!(single.cycles.len(), 2);
        assert!(single.cycles.iter().all(|c| c.base_token == WETH));
    }
}
