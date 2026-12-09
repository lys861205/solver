use alloy::consensus::{SignableTransaction, TxEip1559, TxEnvelope};
use alloy::eips::eip2718::Encodable2718;
use alloy::eips::BlockId;
use alloy::primitives::{Address, Bytes, TxKind, B256, U256, U512};
use alloy::providers::{Provider, RootProvider};
use alloy::signers::local::PrivateKeySigner;
use alloy::signers::SignerSync;
use alloy::sol;
use alloy::sol_types::SolCall;
use anyhow::{bail, Context, Result};
use std::collections::HashMap;
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, Mutex, RwLock};
use tracing::{debug, info, warn};

use crate::config::base_addresses::WETH;
use crate::dex::{DexPool, DexProtocol, Pool};
use crate::intent::solver::{estimate_value_in_weth, IntentFillPlan};
use crate::math::u512_to_u256;
use crate::math::v3::mul_div_rounding_up;
use crate::rpc::build_http_rpc_client;
use crate::rpc::store::PoolStore;
use crate::sim::{
    simulate_arb_packed_local, simulate_batch_arb_packed_local, simulate_fill_uniswapx_local,
    HotMemDb, LocalSimOutcome, SimEnv,
};
use crate::strategy::graph::SwapHop;
use crate::strategy::optimizer::{format_eth, ArbOpportunity};

/// Base 动态优先费底价（0.001 Gwei = 1_000_000 wei）
const BASE_FLOOR_PRIORITY_FEE_WEI: u128 = 1_000_000;

/// 单个广播节点超时上限（防止慢节点拖死 Nonce 锁与后续发单）
const BROADCAST_NODE_TIMEOUT: Duration = Duration::from_millis(1_500);

/// Base L1 数据费保守预留（约 0.000005 ETH）
pub const DEFAULT_BASE_L1_DATA_FEE_WEI: u128 = 5_000_000_000_000;

sol! {
    #[sol(rpc)]
    interface IArbExecutor {
        struct SwapStep {
            address pool;
            uint8 protocol;
            bool zeroForOne;
            address tokenIn;
            address tokenOut;
        }

        struct ArbParams {
            SwapStep[] steps;
            uint256 amountIn;
            uint256 minProfit;
        }

        struct PackedArbParams {
            address baseToken;
            bytes packedSteps;
            uint256 amountIn;
            uint256 minProfit;
            uint256 ethRateWad;
        }

        struct SignedOrder {
            bytes order;
            bytes sig;
        }

        function executeArb(
            SwapStep[] calldata steps,
            uint256 amountIn,
            uint256 minProfit,
            uint256 maxBlockNumber
        ) external returns (uint256 profit);

        function executeArbPacked(
            address baseToken,
            bytes calldata packedSteps,
            uint256 amountIn,
            uint256 minProfit,
            uint64 maxBlockNumber
        ) external returns (uint256 profit);

        function executeArbPackedGuarded(
            address baseToken,
            bytes calldata packedSteps,
            uint256 amountIn,
            uint256 minProfit,
            uint64 maxBlockNumber,
            uint256 stateGuard
        ) external returns (uint256 profit);

        function executeBatchArb(
            ArbParams[] calldata batch,
            uint256 maxBlockNumber
        ) external returns (uint256[] memory profits);

        function executeBatchArbPacked(
            PackedArbParams[] calldata batch,
            uint64 maxBlockNumber,
            uint256 minTotalValueWei
        ) external returns (uint256[] memory profits);

        function fillUniswapX(
            address reactor,
            SignedOrder calldata signedOrder,
            SwapStep[] calldata steps,
            uint256 minProfit,
            uint256 maxBlockNumber
        ) external returns (uint256 profit);

        function fillUniswapXPacked(
            address reactor,
            SignedOrder calldata signedOrder,
            bytes calldata packedSteps,
            uint256 minProfit,
            uint64 maxBlockNumber
        ) external returns (uint256 profit);

        function refillOperatorGas() external returns (uint256 refilled);
    }
}

#[inline]
fn is_v2_family(protocol: DexProtocol) -> bool {
    matches!(
        protocol,
        DexProtocol::UniswapV2 | DexProtocol::AerodromeV2 | DexProtocol::AerodromeStable
    )
}

#[inline]
pub fn is_v3_family(protocol: DexProtocol) -> bool {
    matches!(
        protocol,
        DexProtocol::UniswapV3
            | DexProtocol::AerodromeSlipstream
            | DexProtocol::PancakeV3
            | DexProtocol::SushiV3
    )
}

/// 判断整条套利路径是否满足纯 V3/CL 逆序嵌套模式（`PROTOCOL_UNI_V3_NESTED = 4`，每跳边界省 ~25k-35k Gas）
#[inline]
pub fn is_v3_nested_eligible(hops: &[SwapHop]) -> bool {
    hops.len() >= 2 && hops.iter().all(|h| is_v3_family(h.protocol))
}

/// 按单跳协议类型估算实际执行消耗的 L2 Gas（用于精确 `expected_gas_used`，与 `tx_gas_limit` 防 OOG 冗余解耦）
#[inline]
fn estimate_hop_gas_units(protocol: DexProtocol) -> u64 {
    match protocol {
        DexProtocol::UniswapV2 => 75_000,
        DexProtocol::AerodromeV2 => 85_000,
        DexProtocol::AerodromeStable => 105_000,
        DexProtocol::UniswapV3
        | DexProtocol::AerodromeSlipstream
        | DexProtocol::PancakeV3
        | DexProtocol::SushiV3 => 105_000,
        DexProtocol::UniswapV4 => 115_000,
    }
}

/// 按路径跳数、协议类型与池对池直连 / 纯 V3 逆序嵌套省气模型动态估算套利交易的预期实际 L2 `gas_used`（不含防 OOG 冗余）
pub fn estimate_arb_gas_units(hops: &[SwapHop]) -> u64 {
    let mut gas: u64 = 42_000; // 基础交易开销 + EIP-1153 锁 + 余额校验
    let v3_nested = is_v3_nested_eligible(hops);
    for (idx, hop) in hops.iter().enumerate() {
        let mut hop_gas = estimate_hop_gas_units(hop.protocol);
        if v3_nested && idx >= 1 {
            // 纯 V3/CL 逆序嵌套：每个池间边界消除 1 次中间币 ERC20 transfer + balanceOf + 内存回调编码（约省 25k~35k gas）
            hop_gas = hop_gas.saturating_sub(25_000);
        } else if is_v2_family(hop.protocol)
            && ((idx == 1 && !is_v2_family(hops[0].protocol)) || idx >= 2)
        {
            // 池对池直连优化：
            // - Hop 0 为 V3/CL/V4 且 Hop 1 为 V2/AeroV2：首跳直接把产出打进 Hop 1 池，省去 1 次中转 transfer (~22k gas)
            // - 任意中间跳（idx >= 2）若为 V2/AeroV2：上一跳直接把产出打进本跳池，省去 1 次中转 transfer (~22k gas)
            hop_gas = hop_gas.saturating_sub(22_000);
        }
        gas = gas.saturating_add(hop_gas);
    }
    gas
}

/// 按路径跳数与协议类型估算 UniswapX 紧凑吃单交易的预期实际 L2 `gas_used`（含懒授权复用与池对池直连）
pub fn estimate_intent_gas_units(hops: &[SwapHop]) -> u64 {
    let mut gas: u64 = 115_000; // PriorityOrderReactor + Permit2 + callback + 懒授权复用
    for (idx, hop) in hops.iter().enumerate() {
        let mut hop_gas = estimate_hop_gas_units(hop.protocol);
        if idx >= 1 && is_v2_family(hop.protocol) {
            hop_gas = hop_gas.saturating_sub(22_000);
        }
        gas = gas.saturating_add(hop_gas);
    }
    gas
}

/// 将预期实际 `gas_used` 放大安全防 OOG 余量作为交易 `tx_gas_limit`（仅填 `TxEip1559.gas_limit`，不参与竞价分母）
#[inline]
pub fn apply_gas_limit_buffer(expected_gas_used: u64, buffer_pct: u64, floor: u64) -> u64 {
    expected_gas_used
        .saturating_mul(buffer_pct)
        .saturating_div(100)
        .max(floor)
}

/// 按模拟净利润比例动态计算 EIP-1559 Priority Fee（抢占 Base 区块顶部排序）
///
/// 公式：`bribe_per_gas = (simulated_profit_wei * profit_bribe_bps / 10_000) / gas_limit`，
/// 结果限制在 `[floor_priority_fee_wei, max_priority_fee_cap]` 区间内。
pub fn compute_dynamic_priority_fee_wei(
    simulated_profit_wei: U256,
    gas_limit: u64,
    floor_priority_fee_wei: u128,
    max_priority_fee_cap: u128,
    profit_bribe_bps: u64,
) -> u128 {
    if gas_limit == 0 || profit_bribe_bps == 0 || max_priority_fee_cap == 0 {
        return floor_priority_fee_wei.min(max_priority_fee_cap);
    }
    let bribe_budget = simulated_profit_wei
        .saturating_mul(U256::from(profit_bribe_bps))
        / U256::from(10_000u64);
    let per_gas_u256 = bribe_budget / U256::from(gas_limit);
    let per_gas = u128::try_from(per_gas_u256).unwrap_or(u128::MAX);
    per_gas
        .max(floor_priority_fee_wei)
        .min(max_priority_fee_cap)
}

/// 在扣除 L2 Base Fee、动态 Priority Fee 与 L1 Data Fee 后，严格校验盈亏平衡并求解安全 Priority Fee
///
/// 返回 `Some((chosen_priority_fee_wei, net_profit_after_all_gas_wei))`；
/// 若即便按底价优先费出价也无法保证扣除全部 Gas 后净利 >= `min_profit_wei`，则返回 `None`。
#[allow(clippy::too_many_arguments)]
pub fn compute_profitable_priority_fee(
    gross_profit_eth_wei: U256,
    base_fee_wei: u128,
    l1_data_fee_wei: u128,
    gas_limit: u64,
    floor_priority_fee_wei: u128,
    max_priority_fee_cap: u128,
    profit_bribe_bps: u64,
    min_profit_wei: U256,
) -> Option<(u128, U256)> {
    if gas_limit == 0 {
        return None;
    }

    let gas_limit_u256 = U256::from(gas_limit);
    let base_gas_cost = U256::from(base_fee_wei)
        .saturating_mul(gas_limit_u256)
        .saturating_add(U256::from(l1_data_fee_wei));
    let min_required_gross = base_gas_cost.saturating_add(min_profit_wei);
    if gross_profit_eth_wei < min_required_gross {
        return None;
    }

    // 扣除 L2 baseFee、L1 数据费和最低净利门槛后，剩余可用于 priorityFee 竞价的绝对上限
    let available_for_bribe = gross_profit_eth_wei - min_required_gross;
    let max_affordable_pf_u256 = available_for_bribe / gas_limit_u256;
    let max_affordable_pf = u128::try_from(max_affordable_pf_u256).unwrap_or(u128::MAX);
    let effective_floor = floor_priority_fee_wei.min(max_priority_fee_cap);
    if max_affordable_pf < effective_floor {
        return None;
    }

    let net_before_bribe = gross_profit_eth_wei.saturating_sub(base_gas_cost);
    let raw_pf = compute_dynamic_priority_fee_wei(
        net_before_bribe,
        gas_limit,
        floor_priority_fee_wei,
        max_priority_fee_cap,
        profit_bribe_bps,
    );
    let chosen_pf = raw_pf.min(max_affordable_pf).max(effective_floor);
    let total_gas_cost =
        base_gas_cost.saturating_add(U256::from(chosen_pf).saturating_mul(gas_limit_u256));
    if gross_profit_eth_wei < total_gas_cost.saturating_add(min_profit_wei) {
        return None;
    }

    Some((chosen_pf, gross_profit_eth_wei - total_gas_cost))
}

/// 根据实时 `base_fee_wei` 与竞价 `priority_fee_wei` 本地直接计算 `max_fee_per_gas`（零 RPC 往返）
///
/// 取 `max(base_fee * 2, 0.001 gwei) + priority_fee`，足以覆盖连续多个满块 baseFee 上涨而不卡单。
pub fn compute_max_fee_per_gas(base_fee_wei: u128, priority_fee_wei: u128) -> u128 {
    base_fee_wei
        .saturating_mul(2)
        .max(BASE_FLOOR_PRIORITY_FEE_WEI)
        .saturating_add(priority_fee_wei)
}

/// 计算必须写入链上合约 `minProfit` 的本位币底线，确保任意成功成交均覆盖：
/// `全口径 Gas（L2 BaseFee + 动态 PriorityFee + L1 Data Fee） + min_net_profit_wei`，
/// 杜绝部分被抢跑后 `status=1` 成交却倒贴 Priority Fee 净亏钱。
pub fn compute_onchain_min_profit_token(
    token: Address,
    gross_profit_token: U256,
    gross_profit_eth: U256,
    total_gas_cost_wei: U256,
    min_net_profit_wei: U256,
) -> Option<U256> {
    let required_gross_eth = total_gas_cost_wei.saturating_add(min_net_profit_wei);
    if gross_profit_eth < required_gross_eth {
        return None;
    }
    if token == WETH || token.is_zero() {
        return Some(required_gross_eth.max(U256::from(1u64)));
    }
    if gross_profit_token.is_zero() || gross_profit_eth.is_zero() {
        return None;
    }
    let req_tok =
        mul_div_rounding_up(gross_profit_token, required_gross_eth, gross_profit_eth).ok()?;
    Some(req_tok.max(U256::from(1u64)))
}

/// 计算每 `1e18` 最小单位 `base_token` 折算为 WETH wei 的保守汇率（向下取整，传给 `PackedArbParams.ethRateWad`）
///
/// 链上计算方式：`valWei = (profit_token * ethRateWad) / 1e18`，向下取整确保绝不高估跨本位 Batch 总价值。
pub fn compute_eth_rate_wad(
    base_token: Address,
    gross_profit_token: U256,
    gross_profit_eth: U256,
) -> U256 {
    let wad = U256::from(1_000_000_000_000_000_000u128);
    if base_token == WETH || base_token.is_zero() {
        return wad;
    }
    if gross_profit_token.is_zero() || gross_profit_eth.is_zero() {
        return U256::ZERO;
    }
    let num = U512::from(gross_profit_eth) * U512::from(wad);
    let q = num / U512::from(gross_profit_token);
    u512_to_u256(q).unwrap_or(U256::ZERO)
}

/// 按 op-geth 替换交易规则计算卡单 Cancel 交易的 `(priority_fee, max_fee_per_gas)`：
/// 同时保证两者均较原交易至少上浮 20%（满足节点 >=10% 替换门槛），且受控封顶防止失控烧气。
pub fn compute_cancel_replacement_fees(
    old_priority_fee_wei: u128,
    old_max_fee_per_gas: u128,
    current_base_fee_wei: u128,
    max_priority_fee_cap: u128,
) -> (u128, u128) {
    let cancel_pf_cap = max_priority_fee_cap.saturating_mul(2).max(50_000_000_000);
    let min_bumped_pf = old_priority_fee_wei
        .saturating_mul(12)
        .saturating_div(10)
        .max(old_priority_fee_wei.saturating_add(1))
        .max(2_000_000);
    let priority_fee = min_bumped_pf.min(cancel_pf_cap);

    let min_bumped_max_fee = old_max_fee_per_gas
        .saturating_mul(12)
        .saturating_div(10)
        .max(old_max_fee_per_gas.saturating_add(1));
    let max_fee = compute_max_fee_per_gas(current_base_fee_wei, priority_fee)
        .max(min_bumped_max_fee)
        .max(priority_fee);
    (priority_fee, max_fee)
}

#[derive(Debug)]
pub enum ExecutionOutcome {
    /// eth_call 模拟阶段即失败，未发送链上交易（0 Gas 损失）
    SimulationReverted(String),
    /// 模拟通过但处于 Shadow Mode，未上链
    ShadowSimulated { simulated_profit_wei: U256 },
    /// 已本地签名并并发广播至 RPC 节点
    Executed {
        tx_hash: B256,
        nonce: u64,
        signer_idx: usize,
        max_block_number: u64,
        priority_fee_wei: u128,
        max_fee_per_gas: u128,
        simulated_profit_wei: U256,
    },
}

/// 发单通道类型（用于在多 EOA 并发池中隔离 DEX 套利、UniswapX 意图与运维补气，消除队头阻塞）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignerLane {
    DexArb,
    Intent,
    Maintenance,
}

/// 单个热钱包并发槽位（独立 Nonce 锁 + 实时在途交易计数）
struct SignerSlot {
    signer: PrivateKeySigner,
    cached_nonce: Mutex<Option<u64>>,
    in_flight: AtomicUsize,
}

/// 按池子链上竞争反馈自适应调节竞价比例的 AIMD 控制器：
/// - 竞争性 Revert（被抢跑）时对路径池子 +1000 bps（+10%），最高升至 `max_bribe_bps`；
/// - 盈利确认时对路径池子 -350 bps（-3.5%），最低降至 `min_bribe_bps`，避免在低竞争长尾池长期溢价。
/// 相对 200ms 出块，采用较大的步长以便在数次竞争反馈内快速逼近市场均衡出价。
pub struct AdaptiveBidder {
    enabled: bool,
    base_bribe_bps: u64,
    min_bribe_bps: u64,
    max_bribe_bps: u64,
    pool_bribes: std::sync::RwLock<HashMap<Address, u64>>,
}

impl AdaptiveBidder {
    pub fn new(enabled: bool, base_bribe_bps: u64, max_bribe_bps: u64) -> Self {
        let clamped_base = base_bribe_bps.min(9_500);
        let clamped_max = max_bribe_bps.clamp(clamped_base, 9_500);
        let min_bribe = (clamped_base / 2).max(2_000).min(clamped_base);
        Self {
            enabled,
            base_bribe_bps: clamped_base,
            min_bribe_bps: min_bribe,
            max_bribe_bps: clamped_max,
            pool_bribes: std::sync::RwLock::new(HashMap::new()),
        }
    }

    /// 取路径上所有池子中竞争度最高的竞价比例（短板池决定 PGA 成交门槛）
    pub fn effective_bribe_bps(&self, pools: &[Address]) -> u64 {
        if !self.enabled || pools.is_empty() {
            return self.base_bribe_bps;
        }
        let Ok(guard) = self.pool_bribes.read() else {
            return self.base_bribe_bps;
        };
        pools
            .iter()
            .map(|p| guard.get(p).copied().unwrap_or(self.base_bribe_bps))
            .max()
            .unwrap_or(self.base_bribe_bps)
    }

    /// 竞争性 Revert 反馈：抬高相关池子竞价比例 (+1000 bps)
    pub fn record_outbid(&self, pools: &[Address]) {
        if !self.enabled || pools.is_empty() {
            return;
        }
        if let Ok(mut guard) = self.pool_bribes.write() {
            for &p in pools {
                let entry = guard.entry(p).or_insert(self.base_bribe_bps);
                *entry = entry.saturating_add(1_000).min(self.max_bribe_bps);
            }
        }
    }

    /// 盈利成交反馈：温和回调相关池子竞价比例 (-350 bps)
    pub fn record_win(&self, pools: &[Address]) {
        if !self.enabled || pools.is_empty() {
            return;
        }
        if let Ok(mut guard) = self.pool_bribes.write() {
            for &p in pools {
                let entry = guard.entry(p).or_insert(self.base_bribe_bps);
                *entry = entry.saturating_sub(350).max(self.min_bribe_bps);
            }
        }
    }
}

/// 判断 RPC 报错是否源于 HTTP 负载均衡节点落后于 WS 最新区块
#[inline]
fn is_block_lag_error(err_msg: &str) -> bool {
    let lower = err_msg.to_lowercase();
    lower.contains("header not found")
        || lower.contains("block not found")
        || lower.contains("unknown block")
        || lower.contains("future block")
        || lower.contains("beyond current head")
        || lower.contains("missing trie node")
}

/// 将任意路径（套利闭环或 UniswapX 意图路由）映射为合约 `ArbExecutor.SwapStep[]` 调用参数
pub fn build_steps_from_hops(
    store: &PoolStore,
    hops: &[SwapHop],
) -> Result<Vec<IArbExecutor::SwapStep>> {
    let mut steps = Vec::with_capacity(hops.len());
    for hop in hops {
        let pool = store
            .get(&hop.pool_address)
            .with_context(|| format!("pool {:?} missing from store", hop.pool_address))?;

        let (protocol, pool_field) = match hop.protocol {
            DexProtocol::UniswapV2 => (0u8, hop.pool_address),
            // Aerodrome Slipstream / PancakeV3 / SushiV3 的 swap() 均与 Uniswap V3 兼容（合约已支持各自回调）
            DexProtocol::UniswapV3
            | DexProtocol::AerodromeSlipstream
            | DexProtocol::PancakeV3
            | DexProtocol::SushiV3 => (1u8, hop.pool_address),
            DexProtocol::AerodromeV2 | DexProtocol::AerodromeStable => (2u8, hop.pool_address),
            DexProtocol::UniswapV4 => {
                let meta = match pool {
                    DexPool::UniswapV3(v3) => v3
                        .v4_key
                        .with_context(|| format!("missing V4PoolKey for {:?}", hop.pool_address))?
                        .pack_meta_address(),
                    _ => bail!("invalid pool type for UniswapV4 hop"),
                };
                (3u8, meta)
            }
        };
        let zero_for_one = hop.token_in == pool.token0();

        steps.push(IArbExecutor::SwapStep {
            pool: pool_field,
            protocol,
            zeroForOne: zero_for_one,
            tokenIn: hop.token_in,
            tokenOut: hop.token_out,
        });
    }
    Ok(steps)
}

/// 将离线套利机会映射为合约 `ArbExecutor.SwapStep[]` 调用参数
pub fn build_swap_steps(
    store: &PoolStore,
    opp: &ArbOpportunity,
) -> Result<Vec<IArbExecutor::SwapStep>> {
    build_steps_from_hops(store, &opp.hops)
}

/// 将任意路径编码为 41 字节/跳的紧凑二进制格式：`[pool(20B) | flags(1B: (protocol<<1)|zeroForOne) | tokenOut(20B)]`
pub fn encode_packed_steps(store: &PoolStore, hops: &[SwapHop]) -> Result<Bytes> {
    let mut buf = Vec::with_capacity(hops.len() * 41);
    for hop in hops {
        let pool = store
            .get(&hop.pool_address)
            .with_context(|| format!("pool {:?} missing from store", hop.pool_address))?;
        let (protocol, pool_field): (u8, Address) = match hop.protocol {
            DexProtocol::UniswapV2 => (0u8, hop.pool_address),
            DexProtocol::UniswapV3
            | DexProtocol::AerodromeSlipstream
            | DexProtocol::PancakeV3
            | DexProtocol::SushiV3 => (1u8, hop.pool_address),
            DexProtocol::AerodromeV2 | DexProtocol::AerodromeStable => (2u8, hop.pool_address),
            DexProtocol::UniswapV4 => {
                let meta = match pool {
                    DexPool::UniswapV3(v3) => v3
                        .v4_key
                        .with_context(|| format!("missing V4PoolKey for {:?}", hop.pool_address))?
                        .pack_meta_address(),
                    _ => bail!("invalid pool type for UniswapV4 hop"),
                };
                (3u8, meta)
            }
        };
        let zero_for_one = hop.token_in == pool.token0();
        let flags = (protocol << 1) | u8::from(zero_for_one);
        buf.extend_from_slice(pool_field.as_slice());
        buf.push(flags);
        buf.extend_from_slice(hop.token_out.as_slice());
    }
    Ok(Bytes::from(buf))
}

/// 判断整条套利路径是否实际走纯 V3/CL 逆序嵌套模式（与 `encode_packed_arb_steps` 完全对齐）
#[inline]
pub fn uses_v3_nested_packing(opp: &ArbOpportunity) -> bool {
    let max_int256 = (U256::from(1u8) << 255) - U256::from(1u8);
    is_v3_nested_eligible(&opp.hops)
        && !opp.last_hop_amount_in.is_zero()
        && opp.last_hop_amount_in <= max_int256
}

/// 为套利机会生成最优紧凑路由编码及合约入口 `amountIn`：
/// - 纯 V3/CL 多跳闭环（UniV3 / AeroCL / PancakeV3 / SushiV3）且具备合法 `last_hop_amount_in` 时，
///   自动按**逆序**编码为 `PROTOCOL_UNI_V3_NESTED = 4` 并以 `last_hop_amount_in` 作为最外层 `amountIn`；
///   链上内层池通过 `exactOutput` 直接向其外层池交付中间币，省去全部中间 ERC20 中转（每跳边界省 ~25k-35k gas）。
/// - 其余路径沿用标准正序 `encode_packed_steps` 与 `opp.amount_in`。
pub fn encode_packed_arb_steps(store: &PoolStore, opp: &ArbOpportunity) -> Result<(Bytes, U256)> {
    if uses_v3_nested_packing(opp) {
        let mut buf = Vec::with_capacity(opp.hops.len() * 41);
        for hop in opp.hops.iter().rev() {
            let pool = store
                .get(&hop.pool_address)
                .with_context(|| format!("pool {:?} missing from store", hop.pool_address))?;
            let zero_for_one = hop.token_in == pool.token0();
            let flags = (4u8 << 1) | u8::from(zero_for_one);
            buf.extend_from_slice(hop.pool_address.as_slice());
            buf.push(flags);
            buf.extend_from_slice(hop.token_out.as_slice());
        }
        return Ok((Bytes::from(buf), opp.last_hop_amount_in));
    }
    Ok((encode_packed_steps(store, &opp.hops)?, opp.amount_in))
}

/// 为 `ArbExecutor.executeArbPackedGuarded` 生成 32 字节位打包前置状态校验字（0 表示跳过校验）：
/// - 优先锁定触发本次套利的异动池（`trigger_pool`），其次取路径首个非 V4/非 Stable 池；
/// - 容忍度取本单毛利率 `gross_profit_token / amount_in` 的 85%（范围 [2, 2000] bps），
///   既避免微小噪声误拒，又在同行抢跑打平价差时于入口 ~26k gas 内早退，省去 80%+ Revert Gas。
pub fn encode_arb_state_guard(
    store: &PoolStore,
    opp: &ArbOpportunity,
    trigger_pool: Option<Address>,
    is_v3_nested: bool,
) -> U256 {
    if opp.hops.is_empty() || opp.amount_in.is_zero() || opp.gross_profit_token.is_zero() {
        return U256::ZERO;
    }

    let is_guardable = |hop: &SwapHop| -> bool {
        match store.get(&hop.pool_address) {
            Some(DexPool::UniswapV3(v3)) => {
                v3.protocol != DexProtocol::UniswapV4 && !v3.sqrt_price_x96.is_zero()
            }
            Some(DexPool::UniswapV2(v2)) => {
                !v2.stable && !v2.reserve0.is_zero() && !v2.reserve1.is_zero()
            }
            None => false,
        }
    };

    let chosen_idx = trigger_pool
        .and_then(|tp| {
            opp.hops
                .iter()
                .position(|h| h.pool_address == tp && is_guardable(h))
        })
        .or_else(|| opp.hops.iter().position(is_guardable));

    let Some(hop_idx) = chosen_idx else {
        return U256::ZERO;
    };
    let step_idx = if is_v3_nested {
        opp.hops.len() - 1 - hop_idx
    } else {
        hop_idx
    };
    if step_idx > 255 {
        return U256::ZERO;
    }

    // 计算毛利率（bps）并推导最大可容忍逆向价格漂移（85% 边际价差，保底 2 bps、封顶 2000 bps）
    let edge_bps_u512 =
        (U512::from(opp.gross_profit_token) * U512::from(10_000u64)) / U512::from(opp.amount_in);
    let edge_bps = u64::try_from(edge_bps_u512).unwrap_or(10_000);
    let price_tol_bps = (edge_bps.saturating_mul(85) / 100).clamp(2, 2_000);

    let hop = &opp.hops[hop_idx];
    let Some(pool) = store.get(&hop.pool_address) else {
        return U256::ZERO;
    };
    let zfo = hop.token_in == pool.token0();

    match pool {
        DexPool::UniswapV3(v3) => {
            if v3.protocol == DexProtocol::UniswapV4 || v3.sqrt_price_x96.is_zero() {
                return U256::ZERO;
            }
            // price = (sqrtP / 2^96)^2 => sqrtP 相对变动约为价格相对变动的一半
            let sqrt_tol_bps = (price_tol_bps / 2).max(1);
            let max_u160 = (U256::from(1u8) << 160) - U256::from(1u8);
            let (guard_type, limit_sp) = if zfo {
                // zeroForOne=true 希望 token1/token0 越高越好，抢跑会把 sqrtPriceX96 打低
                let lim = (U512::from(v3.sqrt_price_x96) * U512::from(10_000 - sqrt_tol_bps))
                    / U512::from(10_000u64);
                (1u8, u512_to_u256(lim).unwrap_or(U256::ZERO).min(max_u160))
            } else {
                // zeroForOne=false 希望 token1/token0 越低越好，抢跑会把 sqrtPriceX96 拉高
                let lim = (U512::from(v3.sqrt_price_x96) * U512::from(10_000 + sqrt_tol_bps))
                    / U512::from(10_000u64);
                (2u8, u512_to_u256(lim).unwrap_or(max_u160).min(max_u160))
            };
            if limit_sp.is_zero() {
                return U256::ZERO;
            }
            (U256::from(guard_type) << 248) | (U256::from(step_idx as u64) << 240) | limit_sp
        }
        DexPool::UniswapV2(v2) => {
            if v2.stable || v2.reserve0.is_zero() || v2.reserve1.is_zero() {
                return U256::ZERO;
            }
            // 同比例右移将 r0/r1 归一至 <= 100 bit，乘以 10_000 后 <= 114 bit，严守 120 bit 打包上限且无溢出
            let max_bits = v2.reserve0.bit_len().max(v2.reserve1.bit_len());
            let shift = max_bits.saturating_sub(100);
            let r0_n = v2.reserve0 >> shift;
            let r1_n = v2.reserve1 >> shift;
            if r0_n.is_zero() || r1_n.is_zero() {
                return U256::ZERO;
            }
            let (guard_type, num, den) = if zfo {
                // zeroForOne=true 要求 r1/r0 >= r1_n*(10000-tol)/(r0_n*10000)
                (
                    3u8,
                    r1_n.saturating_mul(U256::from(10_000 - price_tol_bps)),
                    r0_n.saturating_mul(U256::from(10_000u64)),
                )
            } else {
                // zeroForOne=false 要求 r1/r0 <= r1_n*(10000+tol)/(r0_n*10000)
                (
                    4u8,
                    r1_n.saturating_mul(U256::from(10_000 + price_tol_bps)),
                    r0_n.saturating_mul(U256::from(10_000u64)),
                )
            };
            let mask120 = (U256::from(1u8) << 120) - U256::from(1u8);
            if num.is_zero() || den.is_zero() || num > mask120 || den > mask120 {
                return U256::ZERO;
            }
            (U256::from(guard_type) << 248)
                | (U256::from(step_idx as u64) << 240)
                | (num << 120)
                | den
        }
    }
}

/// 链上套利执行客户端：
/// - 持久化复用 HTTP Keep-Alive 连接池（消除发单时 TCP/TLS 握手延迟）
/// - 多 EOA 热钱包并发池（独立 Nonce 锁 + 通道隔离，消除队头阻塞）
/// - 本地手签 EIP-1559 Raw Tx + 多 RPC 节点并发广播直达 Sequencer
/// - 自适应按池竞价反馈（AdaptiveBidder）与 WS/HTTP 块高对齐预模拟
pub struct ArbExecutorClient {
    chain_id: u64,
    primary_provider: RootProvider,
    broadcast_providers: Vec<RootProvider>,
    executor_address: Address,
    /// 多热钱包并发池（index 0 为主 Operator，1..N 为可选额外 Operator）
    signers: Vec<SignerSlot>,
    gas_limit: u64,
    max_priority_fee_wei: u128,
    /// 合约级 `maxBlockNumber` 相对当前块的偏移（Base 每 2 秒封 1 块、内含 10 个 200ms Flashblock）
    max_block_offset: u64,
    /// 是否使用 `executeArbPackedGuarded` 入口状态断言（被抢跑 ~26k gas 早退省 80%+ Revert Gas）
    enable_state_guard: bool,
    bidder: AdaptiveBidder,
    /// 实盘跳过远程 `eth_call` 预模拟直接本地签名并多节点广播（零前置 RTT，依赖合约 `minProfit` 兜底）
    skip_preflight_sim: bool,
    /// 可选实时最新块高引用（来自 WS `newHeads`/Logs，供远程 `eth_call` 判断是否对齐块高）
    latest_block_number: Option<Arc<AtomicU64>>,
    /// 可选进程内本地 `revm` 热内存库（同步就绪时以 < 1ms 零网络模拟替代远程 `eth_call`，未就绪自动降级）
    local_db: Option<Arc<RwLock<HotMemDb>>>,
}

impl ArbExecutorClient {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        chain_id: u64,
        http_rpc_url: String,
        broadcast_rpc_urls: &[String],
        executor_address: Address,
        private_key_hex: &str,
        estimated_gas_units: u64,
        max_priority_fee_wei: u128,
        profit_bribe_bps: u64,
        skip_preflight_sim: bool,
    ) -> Result<Self> {
        let primary_signer = PrivateKeySigner::from_str(private_key_hex)
            .context("failed to parse PRIVATE_KEY for ArbExecutorClient")?;
        let primary_provider = RootProvider::new(build_http_rpc_client(&http_rpc_url)?);

        let mut broadcast_providers = vec![primary_provider.clone()];
        for url in broadcast_rpc_urls {
            match build_http_rpc_client(url) {
                Ok(client) => broadcast_providers.push(RootProvider::new(client)),
                Err(e) => warn!(url = %url, error = %e, "Skipping invalid broadcast RPC URL"),
            }
        }

        // 预留 30% Gas 余量避免临界 Out-of-Gas
        let gas_limit = estimated_gas_units.saturating_mul(13) / 10;
        let signers = vec![SignerSlot {
            signer: primary_signer,
            cached_nonce: Mutex::new(None),
            in_flight: AtomicUsize::new(0),
        }];
        Ok(Self {
            chain_id,
            primary_provider,
            broadcast_providers,
            executor_address,
            signers,
            gas_limit,
            max_priority_fee_wei,
            max_block_offset: 2,
            enable_state_guard: true,
            bidder: AdaptiveBidder::new(false, profit_bribe_bps, profit_bribe_bps.max(9_000)),
            skip_preflight_sim,
            latest_block_number: None,
            local_db: None,
        })
    }

    /// 注册额外热钱包进入多 EOA 并发池（自动去重，需 Owner 已在合约调用 `setAllowedOperator` 授权）
    pub fn with_extra_signers(mut self, extra_private_keys: &[String]) -> Result<Self> {
        for key_hex in extra_private_keys {
            let trimmed = key_hex.trim();
            if trimmed.is_empty() {
                continue;
            }
            let signer = PrivateKeySigner::from_str(trimmed)
                .context("failed to parse EXTRA_PRIVATE_KEYS entry")?;
            let addr = signer.address();
            if self.signers.iter().any(|s| s.signer.address() == addr) {
                continue;
            }
            self.signers.push(SignerSlot {
                signer,
                cached_nonce: Mutex::new(None),
                in_flight: AtomicUsize::new(0),
            });
        }
        Ok(self)
    }

    /// 配置合约级 `maxBlockNumber` 相对当前块的偏移（Base 每 2s 封 1 块）
    pub fn with_max_block_offset(mut self, offset: u64) -> Self {
        self.max_block_offset = offset;
        self
    }

    /// 配置是否启用合约入口前置价格/储备状态断言（`executeArbPackedGuarded`）
    pub fn with_state_guard(mut self, enabled: bool) -> Self {
        self.enable_state_guard = enabled;
        self
    }

    /// 判断目标发单通道是否存在当前 `in_flight == 0` 的空闲 EOA 槽位（供新块到来时决定是否绕过旧块 HTTP 回执等待）
    pub fn has_idle_signer(&self, lane: SignerLane) -> bool {
        let n = self.signers.len();
        if n == 0 {
            return false;
        }
        match lane {
            SignerLane::Maintenance => self.signers[0].in_flight.load(Ordering::Acquire) == 0,
            SignerLane::Intent | SignerLane::DexArb => self
                .signers
                .iter()
                .any(|s| s.in_flight.load(Ordering::Acquire) == 0),
        }
    }

    /// 配置按池自适应竞价控制器（AIMD：被抢跑 +10%，成功成交 -3.5%）
    pub fn with_adaptive_bidding(mut self, enabled: bool, max_bribe_bps: u64) -> Self {
        self.bidder = AdaptiveBidder::new(enabled, self.bidder.base_bribe_bps, max_bribe_bps);
        self
    }

    /// 绑定 WS 实时最新块高原子引用，供远程 `eth_call` 预模拟检测 HTTP 节点落后
    pub fn with_latest_block(mut self, latest_block: Arc<AtomicU64>) -> Self {
        self.latest_block_number = Some(latest_block);
        self
    }

    /// 挂载进程内本地 `revm` 热内存状态库（启用 < 1ms 本地预模拟优先通道）
    pub fn with_local_db(mut self, db: Arc<RwLock<HotMemDb>>) -> Self {
        self.local_db = Some(db);
        self
    }

    #[allow(clippy::too_many_arguments)]
    async fn try_local_revm_arb(
        &self,
        base_token: Address,
        packed_steps: Bytes,
        amount_in: U256,
        max_block_u64: u64,
        current_block_hint: Option<u64>,
        current_base_fee_wei: u128,
    ) -> Option<Result<(Option<U256>, LocalSimOutcome)>> {
        let db_arc = self.local_db.as_ref()?;
        let db = db_arc.read().await;
        let synced = db.synced_block();
        if synced == 0 || current_block_hint.is_some_and(|b| synced.saturating_add(1) < b) {
            return None;
        }
        let sim_block = current_block_hint.unwrap_or(synced).max(synced);
        let env = SimEnv::base_default(sim_block, current_base_fee_wei, BASE_FLOOR_PRIORITY_FEE_WEI);
        Some(simulate_arb_packed_local(
            &db,
            self.executor_address,
            self.signer_address(),
            base_token,
            packed_steps,
            amount_in,
            U256::from(1u64),
            max_block_u64,
            &env,
        ))
    }

    async fn try_local_revm_batch(
        &self,
        batch: Vec<IArbExecutor::PackedArbParams>,
        max_block_u64: u64,
        min_total_value_wei: U256,
        current_block_hint: Option<u64>,
        current_base_fee_wei: u128,
    ) -> Option<Result<(Option<Vec<U256>>, LocalSimOutcome)>> {
        let db_arc = self.local_db.as_ref()?;
        let db = db_arc.read().await;
        let synced = db.synced_block();
        if synced == 0 || current_block_hint.is_some_and(|b| synced.saturating_add(1) < b) {
            return None;
        }
        let sim_block = current_block_hint.unwrap_or(synced).max(synced);
        let env = SimEnv::base_default(sim_block, current_base_fee_wei, BASE_FLOOR_PRIORITY_FEE_WEI);
        Some(simulate_batch_arb_packed_local(
            &db,
            self.executor_address,
            self.signer_address(),
            batch,
            max_block_u64,
            min_total_value_wei,
            &env,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    async fn try_local_revm_intent(
        &self,
        reactor: Address,
        signed: IArbExecutor::SignedOrder,
        packed_steps: Bytes,
        max_block_u64: u64,
        auction_start_block: u64,
        current_block_hint: Option<u64>,
        current_base_fee_wei: u128,
        bid_priority_fee_wei: u128,
    ) -> Option<Result<(Option<U256>, LocalSimOutcome)>> {
        let db_arc = self.local_db.as_ref()?;
        let db = db_arc.read().await;
        let synced = db.synced_block();
        if synced == 0 || current_block_hint.is_some_and(|b| synced.saturating_add(1) < b) {
            return None;
        }
        // 目标落块为下一区块（且至少达到 auction_start_block），避免在 startBlock-1 提前提交时因 block.number 偏小误 Revert
        let sim_block = current_block_hint
            .unwrap_or(synced)
            .max(synced)
            .saturating_add(1)
            .max(auction_start_block);
        let env = SimEnv::base_default(sim_block, current_base_fee_wei, bid_priority_fee_wei);
        Some(simulate_fill_uniswapx_local(
            &db,
            self.executor_address,
            self.signer_address(),
            reactor,
            signed,
            packed_steps,
            U256::from(1u64),
            max_block_u64,
            &env,
        ))
    }

    pub fn signer_address(&self) -> Address {
        self.signers[0].signer.address()
    }

    pub fn signer_address_at(&self, idx: usize) -> Address {
        self.signers
            .get(idx)
            .unwrap_or(&self.signers[0])
            .signer
            .address()
    }

    pub fn signer_addresses(&self) -> Vec<Address> {
        self.signers.iter().map(|s| s.signer.address()).collect()
    }

    pub fn signer_count(&self) -> usize {
        self.signers.len()
    }

    pub fn executor_address(&self) -> Address {
        self.executor_address
    }

    pub fn provider(&self) -> &RootProvider {
        &self.primary_provider
    }

    pub fn broadcast_node_count(&self) -> usize {
        self.broadcast_providers.len()
    }

    pub fn effective_bribe_bps(&self, pools: &[Address]) -> u64 {
        self.bidder.effective_bribe_bps(pools)
    }

    pub fn record_bid_win(&self, pools: &[Address]) {
        self.bidder.record_win(pools);
    }

    pub fn record_bid_outbid(&self, pools: &[Address]) {
        self.bidder.record_outbid(pools);
    }

    /// 按发单通道与当前在途交易数选择最优 EOA 槽位，优先避开有在途单的钱包以消除 Nonce 队头阻塞
    pub fn select_signer_idx(&self, lane: SignerLane) -> usize {
        let n = self.signers.len();
        if n <= 1 {
            return 0;
        }
        match lane {
            SignerLane::Maintenance => 0,
            SignerLane::Intent => {
                // 多钱包时优先把 UniswapX 意图单调度到 1..n 隔离通道，不堵塞 0 号 DEX 主通道
                if let Some(idle) = (1..n)
                    .find(|&i| self.signers[i].in_flight.load(Ordering::Acquire) == 0)
                {
                    return idle;
                }
                if self.signers[0].in_flight.load(Ordering::Acquire) == 0 {
                    return 0;
                }
                (1..n)
                    .chain(std::iter::once(0))
                    .min_by_key(|&i| self.signers[i].in_flight.load(Ordering::Acquire))
                    .unwrap_or(1)
            }
            SignerLane::DexArb => {
                if let Some(idle) = (0..n)
                    .find(|&i| self.signers[i].in_flight.load(Ordering::Acquire) == 0)
                {
                    return idle;
                }
                (0..n)
                    .min_by_key(|&i| self.signers[i].in_flight.load(Ordering::Acquire))
                    .unwrap_or(0)
            }
        }
    }

    /// 标记指定 EOA 槽位的一笔在途交易已终态（确认/Revert/Cancel），释放并发负载计数
    pub fn mark_signer_tx_settled(&self, signer_idx: usize) {
        if let Some(slot) = self.signers.get(signer_idx) {
            let _ = slot
                .in_flight
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |cur| {
                    Some(cur.saturating_sub(1))
                });
        }
    }

    pub async fn reset_nonce(&self, signer_idx: usize) {
        if let Some(slot) = self.signers.get(signer_idx) {
            let mut guard = slot.cached_nonce.lock().await;
            *guard = None;
        }
    }

    /// 判断是否应将远程 `eth_call` 锚定到 `event_block`（仅当 `event_block` 是最新块时锚定，
    /// 以便立即暴露 HTTP 节点落后；若 WS 已推进到更新块则直接用 `latest` 防止在过期状态上误判盈利）
    fn should_pin_event_block(&self, event_block: Option<u64>) -> Option<u64> {
        let bn = event_block?;
        if bn == 0 {
            return None;
        }
        if let Some(ref latest_atomic) = self.latest_block_number {
            let latest = latest_atomic.load(Ordering::Relaxed);
            if latest > bn {
                return None;
            }
        }
        Some(bn)
    }

    /// 原子串行化签发并广播：仅锁定被选中 EOA 槽位的 `cached_nonce`，多 EOA 之间完全并行无阻塞。
    async fn sign_and_broadcast_serialized(
        &self,
        lane: SignerLane,
        to: Address,
        calldata: Bytes,
        gas_limit: u64,
        max_priority_fee_per_gas: u128,
        max_fee_per_gas: u128,
    ) -> Result<(B256, u64, usize)> {
        let signer_idx = self.select_signer_idx(lane);
        let slot = &self.signers[signer_idx];
        let mut guard = slot.cached_nonce.lock().await;
        let nonce = match *guard {
            Some(n) => n,
            None => {
                let fresh = self
                    .primary_provider
                    .get_transaction_count(slot.signer.address())
                    .pending()
                    .await
                    .context("failed to fetch pending signer nonce")?;
                *guard = Some(fresh);
                fresh
            }
        };

        let (_local_hash, raw_tx) = self.sign_eip1559_raw_tx_with(
            &slot.signer,
            to,
            calldata,
            nonce,
            gas_limit,
            max_priority_fee_per_gas,
            max_fee_per_gas,
        )?;

        match self.broadcast_raw_tx(&raw_tx).await {
            Ok(tx_hash) => {
                *guard = Some(nonce.saturating_add(1));
                slot.in_flight.fetch_add(1, Ordering::SeqCst);
                Ok((tx_hash, nonce, signer_idx))
            }
            Err(e) => {
                *guard = None;
                Err(e)
            }
        }
    }

    /// 本地离线签名 EIP-1559 交易（主热钱包快捷入口）
    #[cfg_attr(not(test), allow(dead_code))]
    fn sign_eip1559_raw_tx(
        &self,
        to: Address,
        calldata: Bytes,
        nonce: u64,
        gas_limit: u64,
        max_priority_fee_per_gas: u128,
        max_fee_per_gas: u128,
    ) -> Result<(B256, Vec<u8>)> {
        self.sign_eip1559_raw_tx_with(
            &self.signers[0].signer,
            to,
            calldata,
            nonce,
            gas_limit,
            max_priority_fee_per_gas,
            max_fee_per_gas,
        )
    }

    /// 使用指定 EOA 本地离线签名 EIP-1559 交易（零额外 RPC 往返）
    #[allow(clippy::too_many_arguments)]
    fn sign_eip1559_raw_tx_with(
        &self,
        signer: &PrivateKeySigner,
        to: Address,
        calldata: Bytes,
        nonce: u64,
        gas_limit: u64,
        max_priority_fee_per_gas: u128,
        max_fee_per_gas: u128,
    ) -> Result<(B256, Vec<u8>)> {
        let tx = TxEip1559 {
            chain_id: self.chain_id,
            nonce,
            gas_limit,
            max_fee_per_gas,
            max_priority_fee_per_gas,
            to: TxKind::Call(to),
            value: U256::ZERO,
            input: calldata,
            access_list: Default::default(),
        };
        let sig_hash = tx.signature_hash();
        let sig = signer
            .sign_hash_sync(&sig_hash)
            .context("failed to sign EIP-1559 tx hash")?;
        let signed = tx.into_signed(sig);
        let tx_hash = *signed.hash();
        let envelope = TxEnvelope::from(signed);
        Ok((tx_hash, envelope.encoded_2718()))
    }

    /// 并发向所有配置的 RPC 节点广播 Raw Tx：首个节点接收即立刻返回释放 Nonce 锁，
    /// 其余节点继续在后台完成冗余广播，单节点超时（1.5s）不阻塞主流程。
    async fn broadcast_raw_tx(&self, raw_tx: &[u8]) -> Result<B256> {
        let node_count = self.broadcast_providers.len();
        if node_count == 0 {
            bail!("no broadcast RPC providers configured");
        }

        let (tx, mut rx) = mpsc::channel::<Result<B256, String>>(node_count);
        let raw_bytes: std::sync::Arc<[u8]> = std::sync::Arc::from(raw_tx);

        for (idx, provider) in self.broadcast_providers.iter().cloned().enumerate() {
            let tx_clone = tx.clone();
            let raw_clone = std::sync::Arc::clone(&raw_bytes);
            tokio::spawn(async move {
                let res = match tokio::time::timeout(
                    BROADCAST_NODE_TIMEOUT,
                    provider.send_raw_transaction(&raw_clone),
                )
                .await
                {
                    Ok(Ok(pending)) => Ok(*pending.tx_hash()),
                    Ok(Err(e)) => {
                        debug!(node_idx = idx, error = %e, "Broadcast node rejected raw tx");
                        Err(e.to_string())
                    }
                    Err(_) => {
                        debug!(
                            node_idx = idx,
                            timeout_ms = BROADCAST_NODE_TIMEOUT.as_millis() as u64,
                            "Broadcast node timed out"
                        );
                        Err(format!("node {} timed out", idx))
                    }
                };
                let _ = tx_clone.send(res).await;
            });
        }
        drop(tx);

        let mut last_err = None;
        while let Some(res) = rx.recv().await {
            match res {
                Ok(hash) => return Ok(hash),
                Err(e) => last_err = Some(e),
            }
        }
        Err(anyhow::anyhow!(
            "all {} broadcast RPCs rejected or timed out raw tx: {:?}",
            node_count,
            last_err
        ))
    }

    /// 卡单自救：仅锁定指定 EOA 槽位的 Nonce 互斥锁，按 op-geth 规则同时上浮 `priorityFee` 与 `maxFeePerGas` >=20%，
    /// 发送 0 ETH 自转交易释放阻塞队列，并返回 `(cancel_tx_hash, priority_fee, max_fee)` 供追踪实际 Gas 成本。
    pub async fn cancel_stuck_nonce(
        &self,
        signer_idx: usize,
        nonce: u64,
        old_priority_fee_wei: u128,
        old_max_fee_per_gas: u128,
        current_base_fee_wei: u128,
    ) -> Result<(B256, u128, u128)> {
        let slot = self.signers.get(signer_idx).unwrap_or(&self.signers[0]);
        let _nonce_guard = slot.cached_nonce.lock().await;
        let (priority_fee, max_fee) = compute_cancel_replacement_fees(
            old_priority_fee_wei,
            old_max_fee_per_gas,
            current_base_fee_wei,
            self.max_priority_fee_wei,
        );
        let (expected_hash, raw_tx) = self.sign_eip1559_raw_tx_with(
            &slot.signer,
            slot.signer.address(),
            Bytes::new(),
            nonce,
            21_000,
            priority_fee,
            max_fee,
        )?;
        let tx_hash = self.broadcast_raw_tx(&raw_tx).await?;
        warn!(
            tx = %tx_hash,
            expected = %expected_hash,
            signer_idx,
            signer = %slot.signer.address(),
            nonce,
            priority_fee_wei = priority_fee,
            max_fee_wei = max_fee,
            "Broadcasted 0-ETH self-transfer to cancel stuck nonce"
        );
        Ok((tx_hash, priority_fee, max_fee))
    }

    /// 判断 RPC 报错是否源于节点不支持 `pending` 块标签（回退 `latest`）
    #[inline]
    fn is_pending_unsupported_err(err_msg: &str) -> bool {
        let lower = err_msg.to_lowercase();
        lower.contains("pending")
            || lower.contains("unsupported")
            || lower.contains("invalid block")
            || lower.contains("invalid params")
    }

    /// 计算合约级 `maxBlockNumber`：
    /// - Flashblock 事件的 `current_block_hint = N` 本身就是正在打包的未封块，故偏移减 1（至少保留 `N+1` 兼容子块 9 临界换块）；
    /// - 规范封块事件的 `N` 已完成封块，按 `N + max_block_offset` 覆盖后续目标块。
    #[inline]
    pub fn compute_max_block_number(
        &self,
        current_block_hint: Option<u64>,
        is_flashblock: bool,
    ) -> u64 {
        let Some(b) = current_block_hint else {
            return 0;
        };
        let eff_offset = if is_flashblock {
            self.max_block_offset.saturating_sub(1).max(1)
        } else {
            self.max_block_offset
        };
        b.saturating_add(eff_offset)
    }

    /// 块高对齐的单路径远程 `eth_call` 预模拟：
    /// - 若为 Base 200ms Flashblock 事件（`is_flashblock = true`），目标块 `N` 尚未封块，优先在 `BlockId::pending()` 上预模拟，
    ///   避免钉死 `BlockId::number(N)` 报 `block not found` 后退回旧块 `latest (N-1)` 误判 Revert 漏单；
    /// - 若为已封块 WS 事件，先锁定 `BlockId::number(bn)` 立刻暴露 HTTP 节点落后，遇落后仅停顿 25ms 后回退 `latest` 重试一次。
    #[allow(clippy::too_many_arguments)]
    async fn preflight_single_eth_call_aligned(
        &self,
        base_token: Address,
        packed_steps: Bytes,
        amount_in: U256,
        max_block_u64: u64,
        state_guard: U256,
        event_block: Option<u64>,
        is_flashblock: bool,
    ) -> Result<U256, String> {
        let contract = IArbExecutor::new(self.executor_address, &self.primary_provider);
        let caller = self.signer_address();
        let use_guard = self.enable_state_guard && !state_guard.is_zero();

        macro_rules! call_at_block {
            ($blk_opt:expr) => {{
                if use_guard {
                    let builder = contract
                        .executeArbPackedGuarded(
                            base_token,
                            packed_steps.clone(),
                            amount_in,
                            U256::from(1u64),
                            max_block_u64,
                            state_guard,
                        )
                        .from(caller);
                    match $blk_opt {
                        Some(bid) => builder.block(bid).call().await,
                        None => builder.call().await,
                    }
                } else {
                    let builder = contract
                        .executeArbPacked(
                            base_token,
                            packed_steps.clone(),
                            amount_in,
                            U256::from(1u64),
                            max_block_u64,
                        )
                        .from(caller);
                    match $blk_opt {
                        Some(bid) => builder.block(bid).call().await,
                        None => builder.call().await,
                    }
                }
            }};
        }

        if is_flashblock {
            match call_at_block!(Some(BlockId::pending())) {
                Ok(profit) => return Ok(profit),
                Err(e) if Self::is_pending_unsupported_err(&e.to_string()) => {
                    debug!(
                        event_block = ?event_block,
                        error = %e,
                        "HTTP RPC does not support pending block tag for Flashblock single eth_call; falling back to latest"
                    );
                }
                Err(e) => return Err(e.to_string()),
            }
            return call_at_block!(None).map_err(|e| e.to_string());
        }

        if let Some(pin_bn) = self.should_pin_event_block(event_block) {
            match call_at_block!(Some(BlockId::number(pin_bn))) {
                Ok(profit) => return Ok(profit),
                Err(e) if is_block_lag_error(&e.to_string()) => {
                    debug!(
                        pin_block = pin_bn,
                        error = %e,
                        "HTTP RPC lagged behind WS block during single eth_call; retrying latest after 25ms"
                    );
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                Err(e) => return Err(e.to_string()),
            }
        }
        call_at_block!(None).map_err(|e| e.to_string())
    }

    /// 块高对齐的批量远程 `eth_call` 预模拟（Flashblock 事件优先使用 `BlockId::pending()`）
    async fn preflight_batch_eth_call_aligned(
        &self,
        probe_params: Vec<IArbExecutor::PackedArbParams>,
        max_block_u64: u64,
        event_block: Option<u64>,
        is_flashblock: bool,
    ) -> Result<Vec<U256>, String> {
        let contract = IArbExecutor::new(self.executor_address, &self.primary_provider);
        let caller = self.signer_address();

        if is_flashblock {
            let res = contract
                .executeBatchArbPacked(probe_params.clone(), max_block_u64, U256::ZERO)
                .from(caller)
                .block(BlockId::pending())
                .call()
                .await;
            match res {
                Ok(profits) => return Ok(profits),
                Err(e) if Self::is_pending_unsupported_err(&e.to_string()) => {
                    debug!(
                        event_block = ?event_block,
                        error = %e,
                        "HTTP RPC does not support pending block tag for Flashblock batch eth_call; falling back to latest"
                    );
                }
                Err(e) => return Err(e.to_string()),
            }
            return contract
                .executeBatchArbPacked(probe_params, max_block_u64, U256::ZERO)
                .from(caller)
                .call()
                .await
                .map_err(|e| e.to_string());
        }

        if let Some(pin_bn) = self.should_pin_event_block(event_block) {
            let res = contract
                .executeBatchArbPacked(probe_params.clone(), max_block_u64, U256::ZERO)
                .from(caller)
                .block(BlockId::number(pin_bn))
                .call()
                .await;
            match res {
                Ok(profits) => return Ok(profits),
                Err(e) if is_block_lag_error(&e.to_string()) => {
                    debug!(
                        pin_block = pin_bn,
                        error = %e,
                        "HTTP RPC lagged behind WS block during batch eth_call; retrying latest after 25ms"
                    );
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                Err(e) => return Err(e.to_string()),
            }
        }
        contract
            .executeBatchArbPacked(probe_params, max_block_u64, U256::ZERO)
            .from(caller)
            .call()
            .await
            .map_err(|e| e.to_string())
    }

    /// 单路径定价、链上 `minProfit` 封底与广播复用内核（供 `simulate_and_execute` 与 Batch 缩容至 1 条时零 RTT 直发复用）
    #[allow(clippy::too_many_arguments)]
    async fn finalize_and_execute_single(
        &self,
        opp: &ArbOpportunity,
        packed_steps: Bytes,
        call_amount_in: U256,
        state_guard: U256,
        gross_profit_token: U256,
        gross_profit_eth: U256,
        expected_gas_used: u64,
        tx_gas_limit: u64,
        min_profit_wei: U256,
        shadow_mode: bool,
        max_block_u64: u64,
        current_base_fee_wei: u128,
        l1_data_fee_wei: u128,
    ) -> Result<ExecutionOutcome> {
        let route_pools: Vec<Address> = opp.hops.iter().map(|h| h.pool_address).collect();
        let effective_bribe_bps = self.bidder.effective_bribe_bps(&route_pools);

        // 严格全口径盈亏平衡校验（使用 expected_gas_used 而非含冗余的 tx_gas_limit，避免 PGA 系统性少出价）
        let Some((dynamic_priority_fee, net_profit_after_all_gas)) =
            compute_profitable_priority_fee(
                gross_profit_eth,
                current_base_fee_wei,
                l1_data_fee_wei,
                expected_gas_used,
                BASE_FLOOR_PRIORITY_FEE_WEI,
                self.max_priority_fee_wei,
                effective_bribe_bps,
                min_profit_wei,
            )
        else {
            return Ok(ExecutionOutcome::SimulationReverted(format!(
                "gross ETH profit {} cannot cover L2+priority+L1 gas + min_profit {}",
                gross_profit_eth, min_profit_wei
            )));
        };

        // 将本次实际竞价的全口径 Gas 成本写入链上 minProfit 底线，彻底杜绝“状态成功但倒贴 PriorityFee 净亏钱”
        let total_gas_cost_wei = U256::from(current_base_fee_wei.saturating_add(dynamic_priority_fee))
            .saturating_mul(U256::from(expected_gas_used))
            .saturating_add(U256::from(l1_data_fee_wei));
        let Some(onchain_min_profit) = compute_onchain_min_profit_token(
            opp.base_token,
            gross_profit_token,
            gross_profit_eth,
            total_gas_cost_wei,
            min_profit_wei,
        ) else {
            return Ok(ExecutionOutcome::SimulationReverted(format!(
                "failed to derive gas-covered minProfit for token {:?}",
                opp.base_token
            )));
        };

        if shadow_mode {
            info!(
                base_token = %opp.base_token,
                gross_profit_eth = %format_eth(gross_profit_eth),
                net_after_all_gas = %format_eth(net_profit_after_all_gas),
                onchain_min_profit_raw = %onchain_min_profit,
                bribe_bps = effective_bribe_bps,
                dynamic_priority_fee_wei = dynamic_priority_fee,
                expected_gas_used,
                tx_gas_limit,
                max_block = max_block_u64,
                "[SHADOW] eth_call executeArbPacked simulation PASSED (tx not broadcast)"
            );
            return Ok(ExecutionOutcome::ShadowSimulated {
                simulated_profit_wei: net_profit_after_all_gas,
            });
        }

        // 实盘：按多 EOA 通道选槽获取 Nonce + 本地手签 Raw EIP-1559 Tx + 多节点并发广播
        let max_fee_per_gas = compute_max_fee_per_gas(current_base_fee_wei, dynamic_priority_fee);
        let guarded = self.enable_state_guard && !state_guard.is_zero();
        let calldata = if guarded {
            Bytes::from(
                IArbExecutor::executeArbPackedGuardedCall {
                    baseToken: opp.base_token,
                    packedSteps: packed_steps,
                    amountIn: call_amount_in,
                    minProfit: onchain_min_profit,
                    maxBlockNumber: max_block_u64,
                    stateGuard: state_guard,
                }
                .abi_encode(),
            )
        } else {
            Bytes::from(
                IArbExecutor::executeArbPackedCall {
                    baseToken: opp.base_token,
                    packedSteps: packed_steps,
                    amountIn: call_amount_in,
                    minProfit: onchain_min_profit,
                    maxBlockNumber: max_block_u64,
                }
                .abi_encode(),
            )
        };

        info!(
            mode = if self.skip_preflight_sim { "BLIND_SEND" } else { "PREFLIGHT_SIM" },
            state_guard = guarded,
            base_token = %opp.base_token,
            gross_profit_eth = %format_eth(gross_profit_eth),
            est_net_profit_eth = %format_eth(net_profit_after_all_gas),
            onchain_min_profit_raw = %onchain_min_profit,
            amount_in_raw = %opp.amount_in,
            calldata_bytes = calldata.len(),
            expected_gas_used,
            tx_gas_limit,
            bribe_bps = effective_bribe_bps,
            priority_fee_wei = dynamic_priority_fee,
            max_fee_wei = max_fee_per_gas,
            max_block = max_block_u64,
            nodes = self.broadcast_providers.len(),
            "Broadcasting raw packed Flash Swap arbitrage tx..."
        );

        let (tx_hash, nonce, signer_idx) = self
            .sign_and_broadcast_serialized(
                SignerLane::DexArb,
                self.executor_address,
                calldata,
                tx_gas_limit,
                dynamic_priority_fee,
                max_fee_per_gas,
            )
            .await
            .context("failed to broadcast executeArbPacked raw tx")?;

        info!(
            tx = %tx_hash,
            signer_idx,
            nonce,
            "Arbitrage raw transaction broadcast successfully"
        );

        Ok(ExecutionOutcome::Executed {
            tx_hash,
            nonce,
            signer_idx,
            max_block_number: max_block_u64,
            priority_fee_wei: dynamic_priority_fee,
            max_fee_per_gas,
            simulated_profit_wei: net_profit_after_all_gas,
        })
    }

    /// 核心发单入口：先用持久化连接执行块高对齐的免费 `eth_call` 预模拟（Flashblock 走 `pending` 块）；实盘时本地手签 Raw Tx 并并发广播
    #[allow(clippy::too_many_arguments)]
    pub async fn simulate_and_execute(
        &self,
        store: &PoolStore,
        opp: &ArbOpportunity,
        trigger_pool: Option<Address>,
        min_profit_wei: U256,
        shadow_mode: bool,
        current_block_hint: Option<u64>,
        is_flashblock: bool,
        current_base_fee_wei: u128,
        l1_data_fee_wei: u128,
    ) -> Result<ExecutionOutcome> {
        if opp.hops.len() < 2 {
            bail!("arbitrage path must have at least 2 hops");
        }
        let is_v3_nested = uses_v3_nested_packing(opp);
        let (packed_steps, call_amount_in) = encode_packed_arb_steps(store, opp)?;
        let state_guard = if self.enable_state_guard {
            encode_arb_state_guard(store, opp, trigger_pool, is_v3_nested)
        } else {
            U256::ZERO
        };

        let max_block_u64 = self.compute_max_block_number(current_block_hint, is_flashblock);
        // 严格解耦预期实际消耗（用于 priorityFee 竞价分母与盈亏平衡）与交易上限（防 OOG 缓冲）
        let mut expected_gas_used = estimate_arb_gas_units(&opp.hops);
        let mut tx_gas_limit = apply_gas_limit_buffer(expected_gas_used, 130, self.gas_limit);

        // 1. 获取折算为 WETH wei 的毛利润与本位币毛利润（优先 < 1ms 本地 revm 模拟，未启用或未同步时无缝降级块高对齐远程 eth_call）
        let local_arb_res = if !shadow_mode && self.skip_preflight_sim || is_flashblock {
            None
        } else {
            self.try_local_revm_arb(
                opp.base_token,
                packed_steps.clone(),
                call_amount_in,
                max_block_u64,
                current_block_hint,
                current_base_fee_wei,
            )
            .await
        };

        let (gross_profit_token, gross_profit_eth) = if !shadow_mode && self.skip_preflight_sim {
            // 盲发模式：按本地估算毛利的 85% 保守折算
            let tok = opp
                .gross_profit_token
                .saturating_mul(U256::from(85u64))
                / U256::from(100u64);
            let eth = opp
                .gross_profit_wei
                .saturating_mul(U256::from(85u64))
                / U256::from(100u64);
            (tok, eth)
        } else if let Some(Ok((local_profit_opt, sim_out))) = local_arb_res {
            match local_profit_opt {
                Some(simulated_profit_token) => {
                    expected_gas_used = sim_out.gas_used.max(80_000);
                    tx_gas_limit = apply_gas_limit_buffer(expected_gas_used, 120, 150_000);
                    debug!(
                        sim_us = sim_out.elapsed_us,
                        gas_used = sim_out.gas_used,
                        tx_gas_limit,
                        profit_raw = %simulated_profit_token,
                        "[LOCAL REVM] executeArbPacked pre-flight simulation PASSED"
                    );
                    let eth = if opp.base_token == WETH {
                        simulated_profit_token
                    } else {
                        estimate_value_in_weth(store, opp.base_token, simulated_profit_token)
                    };
                    (simulated_profit_token, eth)
                }
                None => {
                    let reason = sim_out
                        .revert_reason
                        .unwrap_or_else(|| "local_revm_reverted".to_string());
                    debug!(
                        sim_us = sim_out.elapsed_us,
                        reason = %reason,
                        "[LOCAL REVM] executeArbPacked reverted; aborted with 0 gas & 0 RPC RTT"
                    );
                    return Ok(ExecutionOutcome::SimulationReverted(format!(
                        "local_revm({}us): {}",
                        sim_out.elapsed_us, reason
                    )));
                }
            }
        } else {
            let simulated_profit_token = match self
                .preflight_single_eth_call_aligned(
                    opp.base_token,
                    packed_steps.clone(),
                    call_amount_in,
                    max_block_u64,
                    state_guard,
                    current_block_hint,
                    is_flashblock,
                )
                .await
            {
                Ok(profit) => profit,
                Err(e) => {
                    warn!(error = %e, is_flashblock, "eth_call pre-flight simulation reverted; aborted with 0 gas spent");
                    return Ok(ExecutionOutcome::SimulationReverted(e));
                }
            };

            let eth = if opp.base_token == WETH {
                simulated_profit_token
            } else {
                estimate_value_in_weth(store, opp.base_token, simulated_profit_token)
            };
            (simulated_profit_token, eth)
        };

        self.finalize_and_execute_single(
            opp,
            packed_steps,
            call_amount_in,
            state_guard,
            gross_profit_token,
            gross_profit_eth,
            expected_gas_used,
            tx_gas_limit,
            min_profit_wei,
            shadow_mode,
            max_block_u64,
            current_base_fee_wei,
            l1_data_fee_wei,
        )
        .await
    }

    /// 原子合批执行多条不冲突套利闭环（调用紧凑编码 `executeBatchArbPacked`，合约内含 `try/catch` 失败隔离）
    #[allow(clippy::too_many_arguments)]
    pub async fn simulate_and_execute_batch(
        &self,
        store: &PoolStore,
        opps: &[ArbOpportunity],
        min_profit_wei: U256,
        shadow_mode: bool,
        current_block_hint: Option<u64>,
        is_flashblock: bool,
        current_base_fee_wei: u128,
        l1_data_fee_wei: u128,
    ) -> Result<ExecutionOutcome> {
        if opps.is_empty() {
            bail!("batch arbitrage requires at least 1 opportunity");
        }
        if opps.len() == 1 {
            return self
                .simulate_and_execute(
                    store,
                    &opps[0],
                    None,
                    min_profit_wei,
                    shadow_mode,
                    current_block_hint,
                    is_flashblock,
                    current_base_fee_wei,
                    l1_data_fee_wei,
                )
                .await;
        }

        let max_block_u64 = self.compute_max_block_number(current_block_hint, is_flashblock);

        let mut probe_params = Vec::with_capacity(opps.len());
        let mut packed_steps_vec = Vec::with_capacity(opps.len());
        let mut call_amount_in_vec = Vec::with_capacity(opps.len());
        let mut item_marginal_gas = Vec::with_capacity(opps.len());

        for opp in opps {
            if opp.hops.len() < 2 {
                bail!("arbitrage path must have at least 2 hops");
            }
            let (packed_steps, call_amount_in) = encode_packed_arb_steps(store, opp)?;
            let marginal = estimate_arb_gas_units(&opp.hops).saturating_sub(21_000);
            item_marginal_gas.push(marginal);
            packed_steps_vec.push(packed_steps.clone());
            call_amount_in_vec.push(call_amount_in);
            probe_params.push(IArbExecutor::PackedArbParams {
                baseToken: opp.base_token,
                packedSteps: packed_steps,
                amountIn: call_amount_in,
                minProfit: U256::from(1u64),
                ethRateWad: U256::ZERO,
            });
        }

        // 1. 预模拟（优先本地 < 1ms revm，或盲发 85% 折算，最后降级远程 eth_call），自动剔除已失效子项
        let mut active: Vec<(usize, U256, U256)> = Vec::with_capacity(opps.len());
        let mut exact_batch_gas_used: Option<u64> = None;

        let local_batch_res = if !shadow_mode && self.skip_preflight_sim || is_flashblock {
            None
        } else {
            self.try_local_revm_batch(
                probe_params.clone(),
                max_block_u64,
                U256::ZERO,
                current_block_hint,
                current_base_fee_wei,
            )
            .await
        };

        if !shadow_mode && self.skip_preflight_sim {
            for (i, opp) in opps.iter().enumerate() {
                let tok = opp
                    .gross_profit_token
                    .saturating_mul(U256::from(85u64))
                    / U256::from(100u64);
                let eth = opp
                    .gross_profit_wei
                    .saturating_mul(U256::from(85u64))
                    / U256::from(100u64);
                if !tok.is_zero() && !eth.is_zero() {
                    active.push((i, tok, eth));
                }
            }
        } else if let Some(Ok((local_profits_opt, sim_out))) = local_batch_res {
            match local_profits_opt {
                Some(profits) => {
                    exact_batch_gas_used = Some(sim_out.gas_used);
                    debug!(
                        batch_len = opps.len(),
                        sim_us = sim_out.elapsed_us,
                        gas_used = sim_out.gas_used,
                        "[LOCAL REVM] executeBatchArbPacked pre-flight simulation PASSED"
                    );
                    for (i, (opp, p_token)) in opps.iter().zip(profits.iter()).enumerate() {
                        if p_token.is_zero() {
                            continue;
                        }
                        let p_eth = if opp.base_token == WETH {
                            *p_token
                        } else {
                            estimate_value_in_weth(store, opp.base_token, *p_token)
                        };
                        if !p_eth.is_zero() {
                            active.push((i, *p_token, p_eth));
                        }
                    }
                }
                None => {
                    return Ok(ExecutionOutcome::SimulationReverted(format!(
                        "local_revm_batch({}us): {}",
                        sim_out.elapsed_us,
                        sim_out.revert_reason.unwrap_or_default()
                    )));
                }
            }
        } else {
            let profits = match self
                .preflight_batch_eth_call_aligned(
                    probe_params,
                    max_block_u64,
                    current_block_hint,
                    is_flashblock,
                )
                .await
            {
                Ok(p) => p,
                Err(e) => {
                    warn!(
                        batch_len = opps.len(),
                        error = %e,
                        "eth_call executeBatchArbPacked simulation reverted; aborted with 0 gas spent"
                    );
                    return Ok(ExecutionOutcome::SimulationReverted(e));
                }
            };

            for (i, (opp, p_token)) in opps.iter().zip(profits.iter()).enumerate() {
                if p_token.is_zero() {
                    continue;
                }
                let p_eth = if opp.base_token == WETH {
                    *p_token
                } else {
                    estimate_value_in_weth(store, opp.base_token, *p_token)
                };
                if !p_eth.is_zero() {
                    active.push((i, *p_token, p_eth));
                }
            }
        }

        let initial_active_len = active.len();

        // 2. 解耦 expected_gas_used 与 tx_gas_limit，并自动剔除在当前动态竞价下连自身边际 Gas 都覆盖不了的弱子项
        let (
            surviving_expected_gas,
            batch_tx_gas_limit,
            gross_profit_eth,
            dynamic_priority_fee,
            net_profit_after_all_gas,
            min_total_value_wei,
            batch_params,
        ) = loop {
            if active.is_empty() {
                return Ok(ExecutionOutcome::SimulationReverted(
                    "all batch items yielded 0 profit or failed marginal gas check".to_string(),
                ));
            }
            // 若仅剩 1 条有效机会，直接复用刚刚预模拟出的利润零 RTT 降级为单路径执行（省去第 2 次远程 eth_call）
            if active.len() == 1 {
                let (idx, g_tok, g_eth) = active[0];
                let opp = &opps[idx];
                let single_expected_gas = estimate_arb_gas_units(&opp.hops);
                let single_tx_gas_limit =
                    apply_gas_limit_buffer(single_expected_gas, 130, self.gas_limit);
                let single_guard = if self.enable_state_guard {
                    encode_arb_state_guard(store, opp, None, uses_v3_nested_packing(opp))
                } else {
                    U256::ZERO
                };
                return self
                    .finalize_and_execute_single(
                        opp,
                        packed_steps_vec[idx].clone(),
                        call_amount_in_vec[idx],
                        single_guard,
                        g_tok,
                        g_eth,
                        single_expected_gas,
                        single_tx_gas_limit,
                        min_profit_wei,
                        shadow_mode,
                        max_block_u64,
                        current_base_fee_wei,
                        l1_data_fee_wei,
                    )
                    .await;
            }

            let static_expected_gas: u64 = 25_000u64.saturating_add(
                active
                    .iter()
                    .map(|&(idx, _, _)| item_marginal_gas[idx])
                    .sum::<u64>(),
            );
            let use_exact_sim = exact_batch_gas_used.is_some() && active.len() == initial_active_len;
            let expected_gas = if use_exact_sim {
                exact_batch_gas_used.unwrap_or(static_expected_gas).max(100_000)
            } else {
                static_expected_gas
            };
            let tx_gas_limit = if use_exact_sim {
                apply_gas_limit_buffer(expected_gas, 120, 160_000)
            } else {
                apply_gas_limit_buffer(expected_gas, 130, 160_000)
            };

            let batch_l1_fee = l1_data_fee_wei
                .saturating_mul((active.len() as u128).saturating_add(1))
                .saturating_div(2);
            let gross_eth = active
                .iter()
                .fold(U256::ZERO, |acc, &(_, _, v)| acc.saturating_add(v));
            let batch_pools: Vec<Address> = active
                .iter()
                .flat_map(|&(idx, _, _)| opps[idx].hops.iter().map(|h| h.pool_address))
                .collect();
            let effective_bribe_bps = self.bidder.effective_bribe_bps(&batch_pools);

            let Some((dyn_pf, net_after_gas)) = compute_profitable_priority_fee(
                gross_eth,
                current_base_fee_wei,
                batch_l1_fee,
                expected_gas,
                BASE_FLOOR_PRIORITY_FEE_WEI,
                self.max_priority_fee_wei,
                effective_bribe_bps,
                min_profit_wei,
            ) else {
                return Ok(ExecutionOutcome::SimulationReverted(format!(
                    "batch gross ETH profit {} cannot cover L2+priority+L1 gas + min_profit {}",
                    gross_eth, min_profit_wei
                )));
            };

            let gas_price_per_unit = U256::from(current_base_fee_wei.saturating_add(dyn_pf));
            let prev_len = active.len();
            active.retain(|&(idx, _, g_eth)| {
                let marginal_gas_eth =
                    gas_price_per_unit.saturating_mul(U256::from(item_marginal_gas[idx]));
                g_eth > marginal_gas_eth
            });
            if active.len() < prev_len {
                continue;
            }

            // 批级总 ETH 价值底线 = 整笔交易全口径 Gas + min_profit_wei；
            // 即使 try/catch 隔离了部分被抢跑子项，剩余成交总价值若覆盖不了整笔 Gas 也会整体 Revert，彻底杜绝净亏成交。
            let total_batch_gas_wei = gas_price_per_unit
                .saturating_mul(U256::from(expected_gas))
                .saturating_add(U256::from(batch_l1_fee));
            let batch_min_total_wei = total_batch_gas_wei.saturating_add(min_profit_wei);

            let mut params = Vec::with_capacity(active.len());
            for &(idx, g_tok, g_eth) in &active {
                let opp = &opps[idx];
                let marginal_gas_eth =
                    gas_price_per_unit.saturating_mul(U256::from(item_marginal_gas[idx]));
                let Some(item_min_profit_tok) = compute_onchain_min_profit_token(
                    opp.base_token,
                    g_tok,
                    g_eth,
                    marginal_gas_eth,
                    U256::ZERO,
                ) else {
                    return Ok(ExecutionOutcome::SimulationReverted(format!(
                        "failed to derive marginal-gas minProfit for batch item {}",
                        idx
                    )));
                };
                let eth_rate_wad = compute_eth_rate_wad(opp.base_token, g_tok, g_eth);
                params.push(IArbExecutor::PackedArbParams {
                    baseToken: opp.base_token,
                    packedSteps: packed_steps_vec[idx].clone(),
                    amountIn: call_amount_in_vec[idx],
                    minProfit: item_min_profit_tok,
                    ethRateWad: eth_rate_wad,
                });
            }

            break (
                expected_gas,
                tx_gas_limit,
                gross_eth,
                dyn_pf,
                net_after_gas,
                batch_min_total_wei,
                params,
            );
        };

        if shadow_mode {
            info!(
                batch_len = batch_params.len(),
                gross_profit_eth = %format_eth(gross_profit_eth),
                net_after_all_gas = %format_eth(net_profit_after_all_gas),
                min_total_value_eth = %format_eth(min_total_value_wei),
                dynamic_priority_fee_wei = dynamic_priority_fee,
                expected_gas_used = surviving_expected_gas,
                tx_gas_limit = batch_tx_gas_limit,
                "[SHADOW BATCH] eth_call executeBatchArbPacked simulation PASSED"
            );
            return Ok(ExecutionOutcome::ShadowSimulated {
                simulated_profit_wei: net_profit_after_all_gas,
            });
        }

        let max_fee_per_gas = compute_max_fee_per_gas(current_base_fee_wei, dynamic_priority_fee);
        let batch_len = batch_params.len();
        let calldata = Bytes::from(
            IArbExecutor::executeBatchArbPackedCall {
                batch: batch_params,
                maxBlockNumber: max_block_u64,
                minTotalValueWei: min_total_value_wei,
            }
            .abi_encode(),
        );

        info!(
            batch_len,
            gross_profit_eth = %format_eth(gross_profit_eth),
            est_net_profit_eth = %format_eth(net_profit_after_all_gas),
            min_total_value_eth = %format_eth(min_total_value_wei),
            calldata_bytes = calldata.len(),
            expected_gas_used = surviving_expected_gas,
            tx_gas_limit = batch_tx_gas_limit,
            priority_fee_wei = dynamic_priority_fee,
            max_fee_wei = max_fee_per_gas,
            max_block = max_block_u64,
            nodes = self.broadcast_providers.len(),
            "Broadcasting atomic executeBatchArbPacked raw tx..."
        );

        let (tx_hash, nonce, signer_idx) = self
            .sign_and_broadcast_serialized(
                SignerLane::DexArb,
                self.executor_address,
                calldata,
                batch_tx_gas_limit,
                dynamic_priority_fee,
                max_fee_per_gas,
            )
            .await
            .context("failed to broadcast executeBatchArbPacked raw tx")?;

        Ok(ExecutionOutcome::Executed {
            tx_hash,
            nonce,
            signer_idx,
            max_block_number: max_block_u64,
            priority_fee_wei: dynamic_priority_fee,
            max_fee_per_gas,
            simulated_profit_wei: net_profit_after_all_gas,
        })
    }

    /// 热钱包低余额自补充：先免费 `eth_call` 预演合约 `refillOperatorGas()`（冷却未满/未启用/合约无 WETH 均 0 Gas 退出），
    /// 通过后再持 Nonce 互斥锁串行签名广播，避免 7x24 运行热钱包 Gas 耗尽停机。
    pub async fn try_refill_operator_gas(
        &self,
        current_base_fee_wei: u128,
    ) -> Result<Option<(B256, u64, U256)>> {
        let contract = IArbExecutor::new(self.executor_address, &self.primary_provider);
        let refilled_wei = match contract
            .refillOperatorGas()
            .from(self.signer_address())
            .call()
            .await
        {
            Ok(amt) if !amt.is_zero() => amt,
            Ok(_) => return Ok(None),
            Err(e) => {
                debug!(error = %e, "refillOperatorGas pre-flight skipped (disabled/cooldown/no WETH)");
                return Ok(None);
            }
        };

        let priority_fee = BASE_FLOOR_PRIORITY_FEE_WEI
            .saturating_mul(2)
            .min(self.max_priority_fee_wei.max(BASE_FLOOR_PRIORITY_FEE_WEI));
        let max_fee_per_gas = compute_max_fee_per_gas(current_base_fee_wei, priority_fee);
        let calldata = Bytes::from(IArbExecutor::refillOperatorGasCall {}.abi_encode());

        let (tx_hash, nonce, signer_idx) = self
            .sign_and_broadcast_serialized(
                SignerLane::Maintenance,
                self.executor_address,
                calldata,
                100_000,
                priority_fee,
                max_fee_per_gas,
            )
            .await
            .context("failed to broadcast refillOperatorGas tx")?;
        // 补气交易不进入套利 TxTracker，立即释放槽位在途计数
        self.mark_signer_tx_settled(signer_idx);

        info!(
            tx = %tx_hash,
            signer_idx,
            nonce,
            refilled = %format_eth(refilled_wei),
            "Broadcasted ArbExecutor.refillOperatorGas() tx to top up hot wallet ETH"
        );
        Ok(Some((tx_hash, nonce, refilled_wei)))
    }

    /// UniswapX 意图吃单入口：持久化连接 `eth_call` 预演后，本地手签并并发广播（41B/跳紧凑编码 + 懒授权复用 + `maxBlockNumber` 保护）
    #[allow(clippy::too_many_arguments)]
    pub async fn simulate_and_fill_intent(
        &self,
        store: &PoolStore,
        plan: &IntentFillPlan,
        min_profit_output_token: U256,
        min_profit_eth_wei: U256,
        shadow_mode: bool,
        current_block_hint: Option<u64>,
        current_base_fee_wei: u128,
        l1_data_fee_wei: u128,
    ) -> Result<ExecutionOutcome> {
        if plan.hops.is_empty() {
            bail!("intent route must have at least 1 hop");
        }
        let packed_steps = encode_packed_steps(store, &plan.hops)?;

        // 目标打包区块为下一块且不早于 auction_start_block（在 startBlock - 1 提前打入 startBlock 当块）
        let target_block =
            current_block_hint.map(|b| b.saturating_add(1).max(plan.order.auction_start_block));
        let max_block_u64 = target_block
            .map(|b| b.saturating_add(self.max_block_offset))
            .unwrap_or(0);

        let signed = IArbExecutor::SignedOrder {
            order: plan.order.encoded_order.clone(),
            sig: plan.order.signature.clone(),
        };

        let bid_priority_fee = plan.priority_fee_wei.min(self.max_priority_fee_wei);
        let max_fee_per_gas = compute_max_fee_per_gas(current_base_fee_wei, bid_priority_fee);
        let mut expected_gas_used = estimate_intent_gas_units(&plan.hops);
        let mut intent_tx_gas_limit =
            apply_gas_limit_buffer(expected_gas_used, 130, self.gas_limit.max(260_000));

        // 优先使用进程内 < 1ms revm 模拟（已注入 bid_priority_fee 与目标起拍块号），未启用或未同步时降级远程 eth_call
        let simulated_profit = if let Some(Ok((local_profit_opt, sim_out))) = self
            .try_local_revm_intent(
                plan.order.reactor,
                signed.clone(),
                packed_steps.clone(),
                max_block_u64,
                plan.order.auction_start_block,
                current_block_hint,
                current_base_fee_wei,
                bid_priority_fee,
            )
            .await
        {
            match local_profit_opt {
                Some(profit) => {
                    expected_gas_used = sim_out.gas_used.max(120_000);
                    intent_tx_gas_limit = apply_gas_limit_buffer(expected_gas_used, 120, 180_000);
                    debug!(
                        order_hash = %plan.order.order_hash,
                        sim_us = sim_out.elapsed_us,
                        gas_used = sim_out.gas_used,
                        tx_gas_limit = intent_tx_gas_limit,
                        "[LOCAL REVM INTENT] fillUniswapXPacked pre-flight simulation PASSED"
                    );
                    profit
                }
                None => {
                    let reason = sim_out
                        .revert_reason
                        .unwrap_or_else(|| "local_revm_intent_reverted".to_string());
                    return Ok(ExecutionOutcome::SimulationReverted(format!(
                        "local_revm_intent({}us): {}",
                        sim_out.elapsed_us, reason
                    )));
                }
            }
        } else {
            let contract = IArbExecutor::new(self.executor_address, &self.primary_provider);
            let caller = self.signer_address();
            let pre_start_block =
                current_block_hint.is_some_and(|b| b < plan.order.auction_start_block);

            // 注入真实 EIP-1559 竞价参数：PriorityOrderReactor 依赖 tx.gasprice - block.basefee
            // 按 mpsPerPriorityFeeWei 动态缩放用户应收输出；若在 startBlock-1 提前抢跑起拍块，优先在 pending 块（latest+1）模拟
            let call_res = if pre_start_block {
                let pending_res = contract
                    .fillUniswapXPacked(
                        plan.order.reactor,
                        signed.clone(),
                        packed_steps.clone(),
                        U256::from(1u64),
                        max_block_u64,
                    )
                    .from(caller)
                    .max_fee_per_gas(max_fee_per_gas)
                    .max_priority_fee_per_gas(bid_priority_fee)
                    .block(BlockId::pending())
                    .call()
                    .await;
                match pending_res {
                    Ok(profit) => Ok(profit),
                    Err(e) => {
                        let msg = e.to_string().to_lowercase();
                        if msg.contains("pending") || msg.contains("unsupported") {
                            contract
                                .fillUniswapXPacked(
                                    plan.order.reactor,
                                    signed.clone(),
                                    packed_steps.clone(),
                                    U256::from(1u64),
                                    max_block_u64,
                                )
                                .from(caller)
                                .max_fee_per_gas(max_fee_per_gas)
                                .max_priority_fee_per_gas(bid_priority_fee)
                                .call()
                                .await
                        } else {
                            Err(e)
                        }
                    }
                }
            } else {
                contract
                    .fillUniswapXPacked(
                        plan.order.reactor,
                        signed.clone(),
                        packed_steps.clone(),
                        U256::from(1u64),
                        max_block_u64,
                    )
                    .from(caller)
                    .max_fee_per_gas(max_fee_per_gas)
                    .max_priority_fee_per_gas(bid_priority_fee)
                    .call()
                    .await
            };

            match call_res {
                Ok(profit) => profit,
                Err(e) => {
                    warn!(
                        order_hash = %plan.order.order_hash,
                        bid_priority_fee_wei = bid_priority_fee,
                        pre_start_block,
                        error = %e,
                        "[INTENT] eth_call pre-flight simulation reverted; aborted with 0 gas spent"
                    );
                    return Ok(ExecutionOutcome::SimulationReverted(e.to_string()));
                }
            }
        };

        let sim_profit_eth =
            estimate_value_in_weth(store, plan.order.output_token, simulated_profit);
        let total_gas_cost_wei = U256::from(current_base_fee_wei.saturating_add(bid_priority_fee))
            .saturating_mul(U256::from(expected_gas_used))
            .saturating_add(U256::from(l1_data_fee_wei));
        let Some(gas_covered_min_profit) = compute_onchain_min_profit_token(
            plan.order.output_token,
            simulated_profit,
            sim_profit_eth,
            total_gas_cost_wei,
            min_profit_eth_wei,
        ) else {
            return Ok(ExecutionOutcome::SimulationReverted(format!(
                "simulated intent ETH profit {} cannot cover total gas {} + min_profit {}",
                sim_profit_eth, total_gas_cost_wei, min_profit_eth_wei
            )));
        };
        let onchain_min_profit = min_profit_output_token.max(gas_covered_min_profit);
        if simulated_profit < onchain_min_profit {
            return Ok(ExecutionOutcome::SimulationReverted(format!(
                "simulated intent profit {} < gas-covered min_profit {}",
                simulated_profit, onchain_min_profit
            )));
        }
        let net_profit_eth = sim_profit_eth - total_gas_cost_wei;

        if shadow_mode {
            info!(
                order_hash = %plan.order.order_hash,
                sim_profit_token = %simulated_profit,
                onchain_min_profit = %onchain_min_profit,
                net_profit_eth = %format_eth(net_profit_eth),
                bid_priority_fee_wei = bid_priority_fee,
                expected_gas_used,
                tx_gas_limit = intent_tx_gas_limit,
                max_block = max_block_u64,
                "[SHADOW INTENT] eth_call fillUniswapXPacked simulation PASSED (tx not broadcast)"
            );
            return Ok(ExecutionOutcome::ShadowSimulated {
                simulated_profit_wei: net_profit_eth,
            });
        }

        let calldata = Bytes::from(
            IArbExecutor::fillUniswapXPackedCall {
                reactor: plan.order.reactor,
                signedOrder: signed,
                packedSteps: packed_steps,
                minProfit: onchain_min_profit,
                maxBlockNumber: max_block_u64,
            }
            .abi_encode(),
        );

        info!(
            order_hash = %plan.order.order_hash,
            est_net_profit_eth = %format_eth(net_profit_eth),
            onchain_min_profit = %onchain_min_profit,
            calldata_bytes = calldata.len(),
            expected_gas_used,
            tx_gas_limit = intent_tx_gas_limit,
            priority_fee_wei = bid_priority_fee,
            max_fee_wei = max_fee_per_gas,
            max_block = max_block_u64,
            nodes = self.broadcast_providers.len(),
            "Broadcasting raw UniswapX fillUniswapXPacked tx..."
        );

        let (tx_hash, nonce, signer_idx) = self
            .sign_and_broadcast_serialized(
                SignerLane::Intent,
                self.executor_address,
                calldata,
                intent_tx_gas_limit,
                bid_priority_fee,
                max_fee_per_gas,
            )
            .await
            .context("failed to broadcast fillUniswapXPacked raw tx")?;

        info!(
            tx = %tx_hash,
            signer_idx,
            nonce,
            order_hash = %plan.order.order_hash,
            "UniswapX intent fill raw tx broadcast"
        );

        Ok(ExecutionOutcome::Executed {
            tx_hash,
            nonce,
            signer_idx,
            max_block_number: max_block_u64,
            priority_fee_wei: bid_priority_fee,
            max_fee_per_gas,
            simulated_profit_wei: net_profit_eth,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::base_addresses::{USDC, WETH};
    use crate::dex::{DexPool, UniV2Pool, UniV3Pool};
    use crate::math::v3::get_sqrt_ratio_at_tick;
    use crate::strategy::graph::SwapHop;
    use alloy::primitives::address;
    use alloy::sol_types::SolCall;

    #[test]
    fn test_build_swap_steps_and_abi_encoding() {
        let mut store = PoolStore::new();
        let p1 = address!("0000000000000000000000000000000000000011");
        let p2 = address!("0000000000000000000000000000000000000022");

        store.upsert(DexPool::UniswapV2(UniV2Pool::new(
            p1,
            WETH,
            USDC,
            U256::from(100u64),
            U256::from(200u64),
        )));
        store.upsert(DexPool::UniswapV3(UniV3Pool::new(
            p2,
            WETH,
            USDC,
            500,
            10,
            get_sqrt_ratio_at_tick(0).unwrap(),
            0,
            1_000_000u128,
        )));

        let opp = ArbOpportunity {
            base_token: WETH,
            hops: vec![
                SwapHop {
                    pool_address: p1,
                    protocol: DexProtocol::UniswapV2,
                    fee_pips: 3000,
                    tick_spacing: 0,
                    zero_for_one: true,
                    token_in: WETH,
                    token_out: USDC,
                },
                SwapHop {
                    pool_address: p2,
                    protocol: DexProtocol::UniswapV3,
                    fee_pips: 500,
                    tick_spacing: 10,
                    zero_for_one: false,
                    token_in: USDC,
                    token_out: WETH,
                },
            ],
            amount_in: U256::from(1_000_000_000_000_000_000u128),
            last_hop_amount_in: U256::ZERO,
            expected_out: U256::from(1_050_000_000_000_000_000u128),
            gross_profit_token: U256::from(50_000_000_000_000_000u128),
            gross_profit_wei: U256::from(50_000_000_000_000_000u128),
            estimated_gas_cost_wei: U256::from(10_000_000_000_000u128),
            net_profit_wei: U256::from(49_990_000_000_000_000u128),
        };

        let steps = build_swap_steps(&store, &opp).unwrap();
        assert_eq!(steps.len(), 2);
        assert_eq!(steps[0].protocol, 0);
        assert!(steps[0].zeroForOne);
        assert_eq!(steps[1].protocol, 1);
        assert!(!steps[1].zeroForOne);

        // 验证 ABI 编码可正常生成非空 calldata（含 4 字节函数选择器）
        let call = IArbExecutor::executeArbCall {
            steps,
            amountIn: opp.amount_in,
            minProfit: U256::from(1_000u64),
            maxBlockNumber: U256::from(12_345_678u64),
        };
        let encoded_legacy = call.abi_encode();
        assert!(encoded_legacy.len() > 4);

        // 验证 41B/跳紧凑二进制编码与 executeArbPacked Calldata 显著更小
        let packed = encode_packed_steps(&store, &opp.hops).unwrap();
        assert_eq!(packed.len(), 82); // 2 hops * 41 bytes
        assert_eq!(&packed[0..20], p1.as_slice());
        assert_eq!(packed[20], (0u8 << 1) | 1u8); // UniV2 + zeroForOne=true
        assert_eq!(&packed[21..41], USDC.as_slice());
        assert_eq!(&packed[41..61], p2.as_slice());
        assert_eq!(packed[61], (1u8 << 1) | 0u8); // UniV3 + zeroForOne=false
        assert_eq!(&packed[62..82], WETH.as_slice());

        let encoded_packed = IArbExecutor::executeArbPackedCall {
            baseToken: WETH,
            packedSteps: packed,
            amountIn: opp.amount_in,
            minProfit: U256::from(1_000u64),
            maxBlockNumber: 12_345_678u64,
        }
        .abi_encode();
        assert!(
            encoded_packed.len() * 10 < encoded_legacy.len() * 7,
            "packed calldata ({}B) should be >30% smaller than legacy ({}B)",
            encoded_packed.len(),
            encoded_legacy.len()
        );

        // 验证 Uniswap V4 原生 ETH 池（protocol=3, fee=500, ts=10, isNative0=true）41B 紧凑位打包编码
        let v4_key = crate::dex::V4PoolKey::hookless(Address::ZERO, USDC, 500, 10).unwrap();
        let v4_pool = UniV3Pool::new_uniswap_v4(
            v4_key,
            500,
            get_sqrt_ratio_at_tick(0).unwrap(),
            0,
            1_000_000u128,
        );
        let v4_addr = v4_pool.address;
        store.upsert(DexPool::UniswapV3(v4_pool));
        let v4_hops = vec![
            SwapHop {
                pool_address: v4_addr,
                protocol: DexProtocol::UniswapV4,
                fee_pips: 500,
                tick_spacing: 10,
                zero_for_one: true,
                token_in: WETH,
                token_out: USDC,
            },
            SwapHop {
                pool_address: p2,
                protocol: DexProtocol::UniswapV3,
                fee_pips: 500,
                tick_spacing: 10,
                zero_for_one: false,
                token_in: USDC,
                token_out: WETH,
            },
        ];
        let v4_packed = encode_packed_steps(&store, &v4_hops).unwrap();
        assert_eq!(v4_packed.len(), 82);
        assert_eq!(&v4_packed[0..3], &[0x00, 0x01, 0xf4]); // fee = 500
        assert_eq!(&v4_packed[3..6], &[0x00, 0x00, 0x0a]); // tickSpacing = 10
        assert_eq!(v4_packed[6], 1u8); // isNative0 = true
        assert_eq!(v4_packed[20], (3u8 << 1) | 1u8); // PROTOCOL_UNI_V4(3) + zeroForOne=true
        assert_eq!(&v4_packed[21..41], USDC.as_slice());
    }

    #[test]
    fn test_dynamic_priority_fee_bidding() {
        let gas_limit = 250_000u64;
        let floor = 1_000_000u128; // 0.001 Gwei
        let cap = 50_000_000_000u128; // 50 Gwei

        // 1. 利润 0.01 ETH，35% 竞价 -> 0.0035 ETH / 250_000 = 14 Gwei
        let fee_normal = compute_dynamic_priority_fee_wei(
            U256::from(10_000_000_000_000_000u128),
            gas_limit,
            floor,
            cap,
            3500,
        );
        assert_eq!(fee_normal, 14_000_000_000u128);

        // 2. 极小利润触发底价保护
        let fee_floor = compute_dynamic_priority_fee_wei(
            U256::from(100_000_000_000u128),
            gas_limit,
            floor,
            cap,
            3500,
        );
        assert_eq!(fee_floor, floor);

        // 3. 暴利单触发上限保护（绝不超过 MAX_PRIORITY_FEE_WEI）
        let fee_capped = compute_dynamic_priority_fee_wei(
            U256::from(10_000_000_000_000_000_000u128),
            gas_limit,
            floor,
            cap,
            3500,
        );
        assert_eq!(fee_capped, cap);
    }

    #[test]
    fn test_compute_max_fee_and_local_eip1559_signing() {
        // base_fee = 10_000_000 (0.01 gwei), priority_fee = 5_000_000 => 20_000_000 + 5_000_000 = 25_000_000
        assert_eq!(compute_max_fee_per_gas(10_000_000, 5_000_000), 25_000_000);
        // base_fee = 0 时至少保底 0.001 gwei + priority_fee
        assert_eq!(compute_max_fee_per_gas(0, 2_000_000), 3_000_000);

        let client = ArbExecutorClient::new(
            8453,
            "http://127.0.0.1:8545".to_string(),
            &[],
            address!("1111111111111111111111111111111111111111"),
            "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
            220_000,
            5_000_000_000,
            3500,
            true,
        )
        .unwrap();

        let (tx_hash, raw_tx) = client
            .sign_eip1559_raw_tx(
                address!("2222222222222222222222222222222222222222"),
                Bytes::from_static(&[0xde, 0xad, 0xbe, 0xef]),
                7,
                250_000,
                5_000_000,
                25_000_000,
            )
            .unwrap();
        assert_ne!(tx_hash, B256::ZERO);
        // EIP-2718 EIP-1559 交易类型前缀为 0x02
        assert_eq!(raw_tx[0], 0x02);
    }

    #[test]
    fn test_compute_profitable_priority_fee_enforces_breakeven() {
        let gas_limit = 250_000u64;
        let base_fee = 10_000_000u128; // 0.01 gwei => base_gas = 2.5e12 wei
        let l1_fee = 5_000_000_000_000u128; // 5e12 wei => total base+l1 = 7.5e12 wei
        let floor = 1_000_000u128; // 0.001 gwei => floor_pf_gas = 0.25e12 wei
        let cap = 50_000_000_000u128; // 50 gwei
        let min_profit = U256::from(500_000_000_000_000u128); // 0.0005 ETH

        // 1. 毛利不足以覆盖 baseFee + L1 + min_profit => 直接拒绝
        let too_small = compute_profitable_priority_fee(
            U256::from(505_000_000_000_000u128),
            base_fee,
            l1_fee,
            gas_limit,
            floor,
            cap,
            3500,
            min_profit,
        );
        assert!(too_small.is_none());

        // 2. 紧边缘单：毛利刚够 min_profit + base + l1 + 少量 bribe，
        //    即使 35% 理论 bribe 会越界，也必须自动压低 priority_fee 保证净利 >= min_profit
        let tight_gross = U256::from(600_000_000_000_000u128); // 0.0006 ETH
        let (pf_tight, net_tight) = compute_profitable_priority_fee(
            tight_gross,
            base_fee,
            l1_fee,
            gas_limit,
            floor,
            cap,
            3500,
            min_profit,
        )
        .expect("tight opportunity should clamp bribe instead of losing money");
        assert!(pf_tight >= floor);
        assert!(net_tight >= min_profit);

        // 3. 丰厚单：0.01 ETH 毛利，35% 竞价后仍远高于 min_profit
        let big_gross = U256::from(10_000_000_000_000_000u128);
        let (pf_big, net_big) = compute_profitable_priority_fee(
            big_gross,
            base_fee,
            l1_fee,
            gas_limit,
            floor,
            cap,
            3500,
            min_profit,
        )
        .expect("large opportunity should pass");
        assert!(pf_big > pf_tight);
        assert!(net_big > U256::from(6_000_000_000_000_000u128));
    }

    #[test]
    fn test_estimate_arb_gas_units_scales_by_protocol_and_hops() {
        let v2_hop = SwapHop {
            pool_address: Address::ZERO,
            protocol: DexProtocol::UniswapV2,
            fee_pips: 3000,
            tick_spacing: 0,
            zero_for_one: true,
            token_in: WETH,
            token_out: USDC,
        };
        let v3_hop = SwapHop {
            pool_address: Address::ZERO,
            protocol: DexProtocol::UniswapV3,
            fee_pips: 500,
            tick_spacing: 10,
            zero_for_one: false,
            token_in: USDC,
            token_out: WETH,
        };

        let g2_v2 = estimate_arb_gas_units(&[v2_hop.clone(), v2_hop.clone()]);
        let g2_mix = estimate_arb_gas_units(&[v2_hop.clone(), v3_hop.clone()]);
        let g3_v3 = estimate_arb_gas_units(&[v3_hop.clone(), v3_hop.clone(), v3_hop]);
        assert!(g2_mix > g2_v2);
        assert!(g3_v3 > g2_mix);
    }

    #[test]
    fn test_compute_onchain_min_profit_token_covers_full_gas_and_min_net() {
        // 1. WETH 本位：毛利 0.01 ETH，总 Gas（含高额 priorityFee）0.0035 ETH，最低净利 0.0005 ETH
        //    链上 minProfit 必须设为 0.0040 ETH，防止滑点后以 0.0020 ETH 成交倒贴 Gas
        let gross_eth = U256::from(10_000_000_000_000_000u128);
        let total_gas = U256::from(3_500_000_000_000_000u128);
        let min_net = U256::from(500_000_000_000_000u128);
        let min_weth =
            compute_onchain_min_profit_token(WETH, gross_eth, gross_eth, total_gas, min_net)
                .expect("should cover gas + min_net");
        assert_eq!(min_weth, U256::from(4_000_000_000_000_000u128));

        // 2. 非 WETH 本位（USDC）：毛利 30 USDC (= 0.01 ETH)，要求覆盖 0.0040 ETH => 链上底线 12 USDC
        let gross_usdc = U256::from(30_000_000u64);
        let min_usdc =
            compute_onchain_min_profit_token(USDC, gross_usdc, gross_eth, total_gas, min_net)
                .expect("should scale to USDC");
        assert_eq!(min_usdc, U256::from(12_000_000u64));

        // 3. 毛利不足覆盖总 Gas + 最低净利 => 返回 None
        assert!(compute_onchain_min_profit_token(
            WETH,
            U256::from(3_900_000_000_000_000u128),
            U256::from(3_900_000_000_000_000u128),
            total_gas,
            min_net
        )
        .is_none());
    }

    #[test]
    fn test_compute_cancel_replacement_fees_bumps_both_priority_and_max_fee() {
        // 即使发单后 baseFee 大幅回落，Cancel 替换交易的 max_fee 仍须 >= 原 max_fee * 1.2
        let old_pf = 1_000_000_000u128; // 1 gwei
        let old_max_fee = 10_000_000_000u128; // 10 gwei
        let dropped_base_fee = 10_000_000u128; // 0.01 gwei
        let (new_pf, new_max_fee) =
            compute_cancel_replacement_fees(old_pf, old_max_fee, dropped_base_fee, 5_000_000_000);
        assert!(new_pf >= old_pf * 11 / 10);
        assert!(new_max_fee >= old_max_fee * 11 / 10);
        assert!(new_max_fee >= new_pf);
    }

    #[test]
    fn test_compute_eth_rate_wad_handles_weth_usdc_and_low_price_tokens() {
        let wad = U256::from(1_000_000_000_000_000_000u128);
        // 1. WETH 恒为 1e18
        assert_eq!(
            compute_eth_rate_wad(WETH, U256::from(100u64), U256::from(100u64)),
            wad
        );

        // 2. USDC (6 decimals): 30 USDC (= 30_000_000) == 0.01 WETH (= 1e16 wei)
        let gross_usdc = U256::from(30_000_000u64);
        let gross_eth = U256::from(10_000_000_000_000_000u128);
        let rate_usdc = compute_eth_rate_wad(USDC, gross_usdc, gross_eth);
        // 链上换算：(p * rate) / 1e18 不得高估，且误差 <= 1 wei
        let reconstructed = (gross_usdc * rate_usdc) / wad;
        assert!(reconstructed <= gross_eth);
        assert!(gross_eth - reconstructed <= U256::from(1u64));

        // 3. 零值保护
        assert_eq!(
            compute_eth_rate_wad(USDC, U256::ZERO, gross_eth),
            U256::ZERO
        );
    }

    #[test]
    fn test_expected_gas_decoupled_from_tx_gas_limit_boosts_pga_priority_fee() {
        let hops = vec![
            SwapHop {
                pool_address: Address::ZERO,
                protocol: DexProtocol::UniswapV3,
                fee_pips: 500,
                tick_spacing: 10,
                zero_for_one: true,
                token_in: WETH,
                token_out: USDC,
            },
            SwapHop {
                pool_address: Address::ZERO,
                protocol: DexProtocol::UniswapV3,
                fee_pips: 3000,
                tick_spacing: 60,
                zero_for_one: false,
                token_in: USDC,
                token_out: WETH,
            },
        ];
        let expected_gas = estimate_arb_gas_units(&hops);
        let tx_gas_limit = apply_gas_limit_buffer(expected_gas, 130, 220_000);
        assert!(tx_gas_limit > expected_gas);

        let gross = U256::from(10_000_000_000_000_000u128); // 0.01 ETH
        let base_fee = 10_000_000u128;
        let l1_fee = 5_000_000_000_000u128;
        let min_profit = U256::from(500_000_000_000_000u128);

        let (pf_expected, _) = compute_profitable_priority_fee(
            gross,
            base_fee,
            l1_fee,
            expected_gas,
            BASE_FLOOR_PRIORITY_FEE_WEI,
            50_000_000_000,
            3500,
            min_profit,
        )
        .unwrap();
        let (pf_diluted, _) = compute_profitable_priority_fee(
            gross,
            base_fee,
            l1_fee,
            tx_gas_limit,
            BASE_FLOOR_PRIORITY_FEE_WEI,
            50_000_000_000,
            3500,
            min_profit,
        )
        .unwrap();

        // 解耦后使用 expected_gas 作为分母，priorityFee 应显著高于被 1.3x gas_limit 稀释后的报价
        assert!(
            pf_expected > pf_diluted * 12 / 10,
            "expected decoupled priority_fee ({}) to be >20% higher than diluted ({})",
            pf_expected,
            pf_diluted
        );

        let intent_1hop = estimate_intent_gas_units(&hops[..1]);
        let intent_2hop = estimate_intent_gas_units(&hops);
        assert!(intent_2hop > intent_1hop);

        // 验证池对池直连省气模型：V3->V2 应低于 V2->V3（V3 可直接把输出打入 V2 池省去 1 次中转 transfer）
        let v2_hop = SwapHop {
            pool_address: Address::ZERO,
            protocol: DexProtocol::UniswapV2,
            fee_pips: 3000,
            tick_spacing: 0,
            zero_for_one: false,
            token_in: USDC,
            token_out: WETH,
        };
        let v3_to_v2 = estimate_arb_gas_units(&[hops[0].clone(), v2_hop.clone()]);
        let v2_to_v3 = estimate_arb_gas_units(&[v2_hop, hops[0].clone()]);
        assert!(
            v3_to_v2 < v2_to_v3,
            "direct V3->V2 ({}) should save gas vs V2->V3 ({})",
            v3_to_v2,
            v2_to_v3
        );
    }

    #[test]
    fn test_adaptive_bidder_ramps_on_outbid_and_decays_on_win() {
        let p_hot = address!("0000000000000000000000000000000000000a01");
        let p_cold = address!("0000000000000000000000000000000000000a02");
        let bidder = AdaptiveBidder::new(true, 5000, 9000);

        assert_eq!(bidder.effective_bribe_bps(&[p_hot, p_cold]), 5000);

        // 连续 3 次被抢跑：+3000 bps => 8000 bps
        bidder.record_outbid(&[p_hot]);
        bidder.record_outbid(&[p_hot]);
        bidder.record_outbid(&[p_hot]);
        assert_eq!(bidder.effective_bribe_bps(&[p_hot]), 8000);
        // 路径含高竞争池 + 低竞争池时，取竞争度更高的池子出价比例
        assert_eq!(bidder.effective_bribe_bps(&[p_hot, p_cold]), 8000);
        // 低竞争池不受影响
        assert_eq!(bidder.effective_bribe_bps(&[p_cold]), 5000);

        // 盈利成交温和回调 -350 bps
        bidder.record_win(&[p_hot]);
        assert_eq!(bidder.effective_bribe_bps(&[p_hot]), 7650);

        // 连续赢单也不会跌破 min_bribe_bps (2500)
        for _ in 0..30 {
            bidder.record_win(&[p_cold]);
        }
        assert_eq!(bidder.effective_bribe_bps(&[p_cold]), 2500);

        // 连续被抢跑封顶于 max_bribe_bps (9000)
        for _ in 0..20 {
            bidder.record_outbid(&[p_hot]);
        }
        assert_eq!(bidder.effective_bribe_bps(&[p_hot]), 9000);
    }

    #[test]
    fn test_multi_eoa_signer_pool_lane_isolation_and_inflight_dispatch() {
        // Hardhat 默认测试私钥 #0 与 #1
        let pk0 = "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";
        let pk1 = "0x59c6995e998f97a5a0044966f0945389dc9e86dae88c7a8412f4603b6b78690d";
        let latest_blk = Arc::new(AtomicU64::new(100));

        let client = ArbExecutorClient::new(
            8453,
            "http://127.0.0.1:8545".to_string(),
            &[],
            address!("1111111111111111111111111111111111111111"),
            pk0,
            220_000,
            500_000_000_000,
            5000,
            false,
        )
        .unwrap()
        .with_extra_signers(&[pk1.to_string(), pk0.to_string()]) // 重复私钥应自动去重
        .unwrap()
        .with_latest_block(Arc::clone(&latest_blk));

        assert_eq!(client.signer_count(), 2);
        // 默认空闲时：DexArb 走槽位 0，Intent 走隔离槽位 1，Maintenance 走槽位 0
        assert_eq!(client.select_signer_idx(SignerLane::DexArb), 0);
        assert_eq!(client.select_signer_idx(SignerLane::Intent), 1);
        assert_eq!(client.select_signer_idx(SignerLane::Maintenance), 0);

        // 槽位 0 有一笔在途单时，新 DexArb 自动切到空闲槽位 1（零队头阻塞）
        client.signers[0].in_flight.fetch_add(1, Ordering::SeqCst);
        assert_eq!(client.select_signer_idx(SignerLane::DexArb), 1);

        // 结算后恢复空闲
        client.mark_signer_tx_settled(0);
        assert_eq!(client.select_signer_idx(SignerLane::DexArb), 0);

        // 块高对齐锚定判断：仅当事件块 >= latest 才锚定，避免在过期块误判盈利
        assert_eq!(client.should_pin_event_block(Some(100)), Some(100));
        assert_eq!(client.should_pin_event_block(Some(101)), Some(101));
        assert_eq!(client.should_pin_event_block(Some(99)), None);
        assert!(is_block_lag_error("header not found"));
        assert!(!is_block_lag_error("execution reverted: InsufficientProfit"));
    }

    #[test]
    fn test_encode_packed_arb_steps_uses_reverse_v3_nested_and_lowers_gas_estimate() {
        use crate::config::base_addresses::{CBBTC, USDC, WETH};
        use crate::dex::{DexPool, UniV3Pool};
        use crate::math::v3::get_sqrt_ratio_at_tick;

        let mut store = PoolStore::new();
        let p_a = address!("000000000000000000000000000000000000a001");
        let p_b = address!("000000000000000000000000000000000000b002");
        let p_c = address!("000000000000000000000000000000000000c003");
        let sp = get_sqrt_ratio_at_tick(0).unwrap();

        store.upsert(DexPool::UniswapV3(UniV3Pool::new(
            p_a, WETH, USDC, 500, 10, sp, 0, 1_000_000u128,
        )));
        store.upsert(DexPool::UniswapV3(UniV3Pool::new_aerodrome_cl(
            p_b, USDC, CBBTC, 500, 100, sp, 0, 1_000_000u128,
        )));
        store.upsert(DexPool::UniswapV3(UniV3Pool::new_with_protocol(
            DexProtocol::PancakeV3,
            p_c,
            CBBTC,
            WETH,
            500,
            10,
            sp,
            0,
            1_000_000u128,
        )));

        let hops_2 = vec![
            SwapHop {
                pool_address: p_a,
                protocol: DexProtocol::UniswapV3,
                fee_pips: 500,
                tick_spacing: 10,
                zero_for_one: true,
                token_in: WETH,
                token_out: USDC,
            },
            SwapHop {
                pool_address: p_b,
                protocol: DexProtocol::AerodromeSlipstream,
                fee_pips: 500,
                tick_spacing: 100,
                zero_for_one: false,
                token_in: USDC,
                token_out: WETH,
            },
        ];
        assert!(is_v3_nested_eligible(&hops_2));
        // 2 跳纯 V3 嵌套：42k + 105k + (105k - 25k) = 227k
        assert_eq!(estimate_arb_gas_units(&hops_2), 227_000);

        let hops_3 = vec![
            SwapHop {
                pool_address: p_a,
                protocol: DexProtocol::UniswapV3,
                fee_pips: 500,
                tick_spacing: 10,
                zero_for_one: true,
                token_in: WETH,
                token_out: USDC,
            },
            SwapHop {
                pool_address: p_b,
                protocol: DexProtocol::AerodromeSlipstream,
                fee_pips: 500,
                tick_spacing: 100,
                zero_for_one: true,
                token_in: USDC,
                token_out: CBBTC,
            },
            SwapHop {
                pool_address: p_c,
                protocol: DexProtocol::PancakeV3,
                fee_pips: 500,
                tick_spacing: 10,
                zero_for_one: true,
                token_in: CBBTC,
                token_out: WETH,
            },
        ];
        // 3 跳纯 V3 嵌套：42k + 105k + 80k + 80k = 307k（较标准 357k 省 50k）
        assert_eq!(estimate_arb_gas_units(&hops_3), 307_000);

        let last_in = U256::from(123_456u64);
        let opp = ArbOpportunity {
            base_token: WETH,
            hops: hops_3,
            amount_in: U256::from(1_000_000u64),
            last_hop_amount_in: last_in,
            expected_out: U256::from(1_050_000u64),
            gross_profit_token: U256::from(50_000u64),
            gross_profit_wei: U256::from(50_000u64),
            estimated_gas_cost_wei: U256::from(1_000u64),
            net_profit_wei: U256::from(49_000u64),
        };

        let (packed, call_amount_in) = encode_packed_arb_steps(&store, &opp).unwrap();
        assert_eq!(call_amount_in, last_in);
        assert_eq!(packed.len(), 3 * 41);
        // 第 0 步必须是原末跳 p_c（protocol = 4, zero_for_one = true => flags = (4<<1)|1 = 9, tokenOut = WETH）
        assert_eq!(&packed[0..20], p_c.as_slice());
        assert_eq!(packed[20], (4u8 << 1) | 1u8);
        assert_eq!(&packed[21..41], WETH.as_slice());
        // 第 1 步是中跳 p_b
        assert_eq!(&packed[41..61], p_b.as_slice());
        assert_eq!(packed[61], (4u8 << 1) | 1u8);
        assert_eq!(&packed[62..82], CBBTC.as_slice());
        // 第 2 步是原首跳 p_a
        assert_eq!(&packed[82..102], p_a.as_slice());
        assert_eq!(packed[102], (4u8 << 1) | 1u8);
        assert_eq!(&packed[103..123], USDC.as_slice());
    }

    #[test]
    fn test_encode_arb_state_guard_v3_nested_and_v2_ratio() {
        let mut store = PoolStore::new();
        let p_v3_a = address!("0000000000000000000000000000000000000a01");
        let p_v3_b = address!("0000000000000000000000000000000000000a02");
        let p_v2 = address!("0000000000000000000000000000000000000b01");
        let sp_a = get_sqrt_ratio_at_tick(100).unwrap();
        let sp_b = get_sqrt_ratio_at_tick(0).unwrap();

        store.upsert(DexPool::UniswapV3(UniV3Pool::new(
            p_v3_a, WETH, USDC, 500, 10, sp_a, 100, 1_000_000u128,
        )));
        store.upsert(DexPool::UniswapV3(UniV3Pool::new(
            p_v3_b, WETH, USDC, 500, 10, sp_b, 0, 1_000_000u128,
        )));
        store.upsert(DexPool::UniswapV2(UniV2Pool::new(
            p_v2,
            WETH,
            USDC,
            U256::from(100_000_000_000_000_000_000u128),
            U256::from(310_000_000_000u128),
        )));

        // 1. 纯 V3 逆序嵌套：trigger_pool = p_v3_a (hop 0 -> packedSteps 逆序下标 1), zero_for_one=true => guardType=1
        let opp_v3 = ArbOpportunity {
            base_token: WETH,
            hops: vec![
                SwapHop {
                    pool_address: p_v3_a,
                    protocol: DexProtocol::UniswapV3,
                    fee_pips: 500,
                    tick_spacing: 10,
                    zero_for_one: true,
                    token_in: WETH,
                    token_out: USDC,
                },
                SwapHop {
                    pool_address: p_v3_b,
                    protocol: DexProtocol::UniswapV3,
                    fee_pips: 500,
                    tick_spacing: 10,
                    zero_for_one: false,
                    token_in: USDC,
                    token_out: WETH,
                },
            ],
            amount_in: U256::from(1_000_000u64),
            last_hop_amount_in: U256::from(1_010_000u64),
            expected_out: U256::from(1_020_000u64),
            gross_profit_token: U256::from(20_000u64), // 200 bps edge -> ~85 bps sqrt tol
            gross_profit_wei: U256::from(20_000u64),
            estimated_gas_cost_wei: U256::ZERO,
            net_profit_wei: U256::from(20_000u64),
        };
        let g_v3 = encode_arb_state_guard(&store, &opp_v3, Some(p_v3_a), true);
        assert!(!g_v3.is_zero());
        let g_type = u8::try_from(g_v3 >> 248).unwrap();
        let step_idx = u8::try_from((g_v3 >> 240) & U256::from(0xffu64)).unwrap();
        let limit_sp = g_v3 & ((U256::from(1u8) << 160) - U256::from(1u8));
        assert_eq!(g_type, 1, "zeroForOne=true V3 guard must be GTE (1)");
        assert_eq!(step_idx, 1, "nested V3 hop 0 must map to reversed stepIdx 1");
        assert!(limit_sp < sp_a && limit_sp > sp_a * U256::from(98u64) / U256::from(100u64));

        // 2. V2 -> V3 正序：trigger_pool = p_v2 (hop 0 -> stepIdx 0), zero_for_one=true => guardType=3
        let opp_v2 = ArbOpportunity {
            base_token: WETH,
            hops: vec![
                SwapHop {
                    pool_address: p_v2,
                    protocol: DexProtocol::UniswapV2,
                    fee_pips: 3000,
                    tick_spacing: 0,
                    zero_for_one: true,
                    token_in: WETH,
                    token_out: USDC,
                },
                SwapHop {
                    pool_address: p_v3_b,
                    protocol: DexProtocol::UniswapV3,
                    fee_pips: 500,
                    tick_spacing: 10,
                    zero_for_one: false,
                    token_in: USDC,
                    token_out: WETH,
                },
            ],
            amount_in: U256::from(1_000_000u64),
            last_hop_amount_in: U256::ZERO,
            expected_out: U256::from(1_050_000u64),
            gross_profit_token: U256::from(50_000u64),
            gross_profit_wei: U256::from(50_000u64),
            estimated_gas_cost_wei: U256::ZERO,
            net_profit_wei: U256::from(50_000u64),
        };
        let g_v2 = encode_arb_state_guard(&store, &opp_v2, Some(p_v2), false);
        assert!(!g_v2.is_zero());
        assert_eq!(u8::try_from(g_v2 >> 248).unwrap(), 3);
        assert_eq!(u8::try_from((g_v2 >> 240) & U256::from(0xffu64)).unwrap(), 0);
        let mask120 = (U256::from(1u8) << 120) - U256::from(1u8);
        let num = (g_v2 >> 120) & mask120;
        let den = g_v2 & mask120;
        // 当前储备 r1*den >= num*r0 必须成立（未抢跑放行）
        let r0 = U256::from(100_000_000_000_000_000_000u128);
        let r1 = U256::from(310_000_000_000u128);
        assert!(r1 * den >= num * r0);
        // 价格跌 10% 后 r1_stale*den < num*r0 必须触发早退
        let r1_stale = U256::from(279_000_000_000u128);
        assert!(r1_stale * den < num * r0);
    }

    #[test]
    fn test_compute_max_block_number_distinguishes_flashblock_vs_sealed() {
        let client = ArbExecutorClient::new(
            8453,
            "http://127.0.0.1:8545".to_string(),
            &[],
            address!("1111111111111111111111111111111111111111"),
            "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
            220_000,
            5_000_000_000,
            3500,
            false,
        )
        .unwrap()
        .with_max_block_offset(2);

        // 已封块 N => N + 2
        assert_eq!(client.compute_max_block_number(Some(1000), false), 1002);
        // Flashblock 未封块 N => N + 1（避免横跨 4~6 秒过期踩坑）
        assert_eq!(client.compute_max_block_number(Some(1000), true), 1001);
        assert!(client.has_idle_signer(SignerLane::DexArb));
    }
}
