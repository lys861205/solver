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
#[derive(Debug, Default)]
pub struct ArbGraph {
    pub base_tokens: Vec<Address>,
    pub cycles: Vec<ArbCycle>,
    /// pool_address -> 受该池子价格变动影响的闭环下标列表
    pool_to_cycles: HashMap<Address, Vec<usize>>,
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
        let mut adj: HashMap<Address, Vec<(Address, Address, DexProtocol, u32, i32, bool)>> =
            HashMap::new();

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

        let mut cycles = Vec::new();
        let mut seen_keys: HashSet<Vec<(Address, bool)>> = HashSet::new();

        for &base_token in base_tokens {
            let Some(first_edges) = adj.get(&base_token) else {
                continue;
            };
            for &(p1, t1, proto1, fee1, ts1, zfo1) in first_edges {
                let hop1 = SwapHop {
                    pool_address: p1,
                    protocol: proto1,
                    fee_pips: fee1,
                    tick_spacing: ts1,
                    zero_for_one: zfo1,
                    token_in: base_token,
                    token_out: t1,
                };

                if let Some(second_edges) = adj.get(&t1) {
                    for &(p2, t2, proto2, fee2, ts2, zfo2) in second_edges {
                        if p2 == p1 {
                            continue;
                        }
                        let hop2 = SwapHop {
                            pool_address: p2,
                            protocol: proto2,
                            fee_pips: fee2,
                            tick_spacing: ts2,
                            zero_for_one: zfo2,
                            token_in: t1,
                            token_out: t2,
                        };

                        // 2 跳闭环：base -> t1 -> base
                        if t2 == base_token {
                            let key = canonical_cycle_key(&[(p1, zfo1), (p2, zfo2)]);
                            if seen_keys.insert(key) {
                                cycles.push(ArbCycle {
                                    base_token,
                                    hops: vec![hop1.clone(), hop2],
                                });
                            }
                            continue;
                        }

                        // 3 跳三角闭环：base -> t1 -> t2 -> base
                        if let Some(third_edges) = adj.get(&t2) {
                            for &(p3, t3, proto3, fee3, ts3, zfo3) in third_edges {
                                if t3 != base_token || p3 == p1 || p3 == p2 {
                                    continue;
                                }
                                let key =
                                    canonical_cycle_key(&[(p1, zfo1), (p2, zfo2), (p3, zfo3)]);
                                if seen_keys.insert(key) {
                                    let hop3 = SwapHop {
                                        pool_address: p3,
                                        protocol: proto3,
                                        fee_pips: fee3,
                                        tick_spacing: ts3,
                                        zero_for_one: zfo3,
                                        token_in: t2,
                                        token_out: base_token,
                                    };
                                    cycles.push(ArbCycle {
                                        base_token,
                                        hops: vec![hop1.clone(), hop2.clone(), hop3],
                                    });
                                }
                            }
                        }
                    }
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
}
