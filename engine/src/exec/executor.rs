use alloy::consensus::{SignableTransaction, TxEip1559, TxEnvelope};
use alloy::eips::eip2718::Encodable2718;
use alloy::primitives::{Address, Bytes, TxKind, B256, U256};
use alloy::providers::{Provider, RootProvider};
use alloy::signers::local::PrivateKeySigner;
use alloy::signers::SignerSync;
use alloy::sol;
use alloy::sol_types::SolCall;
use anyhow::{bail, Context, Result};
use std::str::FromStr;
use std::time::Duration;
use tokio::sync::{mpsc, Mutex};
use tracing::{debug, info, warn};

use crate::config::base_addresses::WETH;
use crate::dex::{DexProtocol, Pool};
use crate::intent::solver::{estimate_value_in_weth, IntentFillPlan};
use crate::math::v3::mul_div_rounding_up;
use crate::rpc::build_http_rpc_client;
use crate::rpc::store::PoolStore;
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

        function executeBatchArb(
            ArbParams[] calldata batch,
            uint256 maxBlockNumber
        ) external returns (uint256[] memory profits);

        function executeBatchArbPacked(
            PackedArbParams[] calldata batch,
            uint64 maxBlockNumber
        ) external returns (uint256[] memory profits);

        function fillUniswapX(
            address reactor,
            SignedOrder calldata signedOrder,
            SwapStep[] calldata steps,
            uint256 minProfit,
            uint256 maxBlockNumber
        ) external returns (uint256 profit);
    }
}

/// 按路径跳数与协议类型动态估算套利交易的 L2 Gas 消耗（单位：gas）
pub fn estimate_arb_gas_units(hops: &[SwapHop]) -> u64 {
    let mut gas: u64 = 45_000; // 基础交易开销 + EIP-1153 锁 + 余额校验
    for hop in hops {
        gas = gas.saturating_add(match hop.protocol {
            DexProtocol::UniswapV2 | DexProtocol::AerodromeV2 => 90_000,
            DexProtocol::AerodromeStable => 110_000,
            DexProtocol::UniswapV3
            | DexProtocol::AerodromeSlipstream
            | DexProtocol::PancakeV3
            | DexProtocol::SushiV3 => 115_000,
        });
    }
    gas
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
        max_block_number: u64,
        priority_fee_wei: u128,
        max_fee_per_gas: u128,
        simulated_profit_wei: U256,
    },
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

        let protocol = match hop.protocol {
            DexProtocol::UniswapV2 => 0u8,
            // Aerodrome Slipstream / PancakeV3 / SushiV3 的 swap() 均与 Uniswap V3 兼容（合约已支持各自回调）
            DexProtocol::UniswapV3
            | DexProtocol::AerodromeSlipstream
            | DexProtocol::PancakeV3
            | DexProtocol::SushiV3 => 1u8,
            DexProtocol::AerodromeV2 | DexProtocol::AerodromeStable => 2u8,
        };
        let zero_for_one = hop.token_in == pool.token0();

        steps.push(IArbExecutor::SwapStep {
            pool: hop.pool_address,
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
        let protocol: u8 = match hop.protocol {
            DexProtocol::UniswapV2 => 0u8,
            DexProtocol::UniswapV3
            | DexProtocol::AerodromeSlipstream
            | DexProtocol::PancakeV3
            | DexProtocol::SushiV3 => 1u8,
            DexProtocol::AerodromeV2 | DexProtocol::AerodromeStable => 2u8,
        };
        let zero_for_one = hop.token_in == pool.token0();
        let flags = (protocol << 1) | u8::from(zero_for_one);
        buf.extend_from_slice(hop.pool_address.as_slice());
        buf.push(flags);
        buf.extend_from_slice(hop.token_out.as_slice());
    }
    Ok(Bytes::from(buf))
}

/// 链上套利执行客户端：
/// - 持久化复用 HTTP Keep-Alive 连接池（消除发单时 TCP/TLS 握手延迟）
/// - 本地手签 EIP-1559 Raw Tx（零 `eth_chainId` / `eth_feeHistory` 隐式 RPC 往返）
/// - 支持多 RPC 节点并发广播直达 Sequencer
pub struct ArbExecutorClient {
    chain_id: u64,
    primary_provider: RootProvider,
    broadcast_providers: Vec<RootProvider>,
    executor_address: Address,
    signer: PrivateKeySigner,
    gas_limit: u64,
    max_priority_fee_wei: u128,
    profit_bribe_bps: u64,
    /// 实盘跳过远程 `eth_call` 预模拟直接本地签名并多节点广播（零前置 RTT，依赖合约 `minProfit` 兜底）
    skip_preflight_sim: bool,
    /// 本地 Nonce 缓存：首次发单时从链上拉取，成功递增，失败自动清空重同步（省去每次发单 1 次 RPC 往返）
    cached_nonce: Mutex<Option<u64>>,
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
        let signer = PrivateKeySigner::from_str(private_key_hex)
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
        Ok(Self {
            chain_id,
            primary_provider,
            broadcast_providers,
            executor_address,
            signer,
            gas_limit,
            max_priority_fee_wei,
            profit_bribe_bps,
            skip_preflight_sim,
            cached_nonce: Mutex::new(None),
        })
    }

    pub fn signer_address(&self) -> Address {
        self.signer.address()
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

    pub async fn reset_nonce(&self) {
        let mut guard = self.cached_nonce.lock().await;
        *guard = None;
    }

    /// 原子串行化签发并广播：全程持有 `cached_nonce` 互斥锁，
    /// 彻底杜绝并发 Worker（DEX 套利 + UniswapX 意图单）拿到重复 Nonce 或产生 Nonce 空洞。
    async fn sign_and_broadcast_serialized(
        &self,
        to: Address,
        calldata: Bytes,
        gas_limit: u64,
        max_priority_fee_per_gas: u128,
        max_fee_per_gas: u128,
    ) -> Result<(B256, u64)> {
        let mut guard = self.cached_nonce.lock().await;
        let nonce = match *guard {
            Some(n) => n,
            None => {
                let fresh = self
                    .primary_provider
                    .get_transaction_count(self.signer.address())
                    .pending()
                    .await
                    .context("failed to fetch pending signer nonce")?;
                *guard = Some(fresh);
                fresh
            }
        };

        let (_local_hash, raw_tx) = self.sign_eip1559_raw_tx(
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
                Ok((tx_hash, nonce))
            }
            Err(e) => {
                *guard = None;
                Err(e)
            }
        }
    }

    /// 本地离线签名 EIP-1559 交易（零额外 RPC 往返）
    fn sign_eip1559_raw_tx(
        &self,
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
        let sig = self
            .signer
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

    /// 卡单自救：持 Nonce 互斥锁串行化发单，按 op-geth 规则同时上浮 `priorityFee` 与 `maxFeePerGas` >=20%，
    /// 发送 0 ETH 自转交易释放阻塞队列，并返回 `(cancel_tx_hash, priority_fee, max_fee)` 供追踪实际 Gas 成本。
    pub async fn cancel_stuck_nonce(
        &self,
        nonce: u64,
        old_priority_fee_wei: u128,
        old_max_fee_per_gas: u128,
        current_base_fee_wei: u128,
    ) -> Result<(B256, u128, u128)> {
        let _nonce_guard = self.cached_nonce.lock().await;
        let (priority_fee, max_fee) = compute_cancel_replacement_fees(
            old_priority_fee_wei,
            old_max_fee_per_gas,
            current_base_fee_wei,
            self.max_priority_fee_wei,
        );
        let (expected_hash, raw_tx) = self.sign_eip1559_raw_tx(
            self.signer.address(),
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
            nonce,
            priority_fee_wei = priority_fee,
            max_fee_wei = max_fee,
            "Broadcasted 0-ETH self-transfer to cancel stuck nonce"
        );
        Ok((tx_hash, priority_fee, max_fee))
    }

    /// 核心发单入口：先用持久化连接执行免费 `eth_call` 预模拟；实盘时本地手签 Raw Tx 并并发广播
    ///
    /// - `current_block_hint`: 若提供当前块高 `B`，自动设置合约级过期保护 `maxBlockNumber = B + 2`，防止延迟上链踩坑。
    /// - `current_base_fee_wei`: 来自 `newHeads` 的实时 `baseFeePerGas`，用于零往返计算 `max_fee_per_gas`。
    /// - `l1_data_fee_wei`: 来自 Base `GasPriceOracle` 的实时 L1 数据费。
    #[allow(clippy::too_many_arguments)]
    pub async fn simulate_and_execute(
        &self,
        store: &PoolStore,
        opp: &ArbOpportunity,
        min_profit_wei: U256,
        shadow_mode: bool,
        current_block_hint: Option<u64>,
        current_base_fee_wei: u128,
        l1_data_fee_wei: u128,
    ) -> Result<ExecutionOutcome> {
        if opp.hops.len() < 2 {
            bail!("arbitrage path must have at least 2 hops");
        }
        let packed_steps = encode_packed_steps(store, &opp.hops)?;

        let max_block_u64 = current_block_hint.map(|b| b.saturating_add(2)).unwrap_or(0);
        let path_gas_limit = estimate_arb_gas_units(&opp.hops)
            .saturating_mul(13)
            .saturating_div(10)
            .max(self.gas_limit);

        // 1. 获取折算为 WETH wei 的毛利润与本位币毛利润（用于扣除全口径 Gas + 动态竞价后的盈亏平衡校验）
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
        } else {
            let contract = IArbExecutor::new(self.executor_address, &self.primary_provider);
            // 预模拟先以 1 wei 探明链上真实毛利，再据此精确计算动态 priorityFee 与含全口径 Gas 的链上 minProfit
            let call_builder = contract
                .executeArbPacked(
                    opp.base_token,
                    packed_steps.clone(),
                    opp.amount_in,
                    U256::from(1u64),
                    max_block_u64,
                )
                .from(self.signer.address());

            let simulated_profit_token = match call_builder.call().await {
                Ok(profit) => profit,
                Err(e) => {
                    warn!(error = %e, "eth_call pre-flight simulation reverted; aborted with 0 gas spent");
                    return Ok(ExecutionOutcome::SimulationReverted(e.to_string()));
                }
            };

            let eth = if opp.base_token == WETH {
                simulated_profit_token
            } else {
                estimate_value_in_weth(store, opp.base_token, simulated_profit_token)
            };
            (simulated_profit_token, eth)
        };

        // 2. 严格全口径盈亏平衡校验：扣除 L2 baseFee + 动态 priorityFee + L1 Data Fee 后仍须 >= min_profit_wei
        let Some((dynamic_priority_fee, net_profit_after_all_gas)) =
            compute_profitable_priority_fee(
                gross_profit_eth,
                current_base_fee_wei,
                l1_data_fee_wei,
                path_gas_limit,
                BASE_FLOOR_PRIORITY_FEE_WEI,
                self.max_priority_fee_wei,
                self.profit_bribe_bps,
                min_profit_wei,
            )
        else {
            return Ok(ExecutionOutcome::SimulationReverted(format!(
                "gross ETH profit {} cannot cover L2+priority+L1 gas + min_profit {}",
                gross_profit_eth, min_profit_wei
            )));
        };

        // 3. 将本次实际竞价的全口径 Gas 成本写入链上 minProfit 底线，彻底杜绝“状态成功但倒贴 PriorityFee 净亏钱”
        let total_gas_cost_wei = U256::from(current_base_fee_wei.saturating_add(dynamic_priority_fee))
            .saturating_mul(U256::from(path_gas_limit))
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
                dynamic_priority_fee_wei = dynamic_priority_fee,
                gas_limit = path_gas_limit,
                max_block = max_block_u64,
                "[SHADOW] eth_call executeArbPacked simulation PASSED (tx not broadcast)"
            );
            return Ok(ExecutionOutcome::ShadowSimulated {
                simulated_profit_wei: net_profit_after_all_gas,
            });
        }

        // 4. 实盘：原子串行化获取 Nonce + 本地手签 Raw EIP-1559 Tx + 多节点并发广播
        let max_fee_per_gas = compute_max_fee_per_gas(current_base_fee_wei, dynamic_priority_fee);
        let calldata = Bytes::from(
            IArbExecutor::executeArbPackedCall {
                baseToken: opp.base_token,
                packedSteps: packed_steps,
                amountIn: opp.amount_in,
                minProfit: onchain_min_profit,
                maxBlockNumber: max_block_u64,
            }
            .abi_encode(),
        );

        info!(
            mode = if self.skip_preflight_sim { "BLIND_SEND" } else { "PREFLIGHT_SIM" },
            base_token = %opp.base_token,
            gross_profit_eth = %format_eth(gross_profit_eth),
            est_net_profit_eth = %format_eth(net_profit_after_all_gas),
            onchain_min_profit_raw = %onchain_min_profit,
            amount_in_raw = %opp.amount_in,
            calldata_bytes = calldata.len(),
            gas_limit = path_gas_limit,
            priority_fee_wei = dynamic_priority_fee,
            max_fee_wei = max_fee_per_gas,
            max_block = max_block_u64,
            nodes = self.broadcast_providers.len(),
            "Broadcasting raw packed Flash Swap arbitrage tx..."
        );

        let (tx_hash, nonce) = self
            .sign_and_broadcast_serialized(
                self.executor_address,
                calldata,
                path_gas_limit,
                dynamic_priority_fee,
                max_fee_per_gas,
            )
            .await
            .context("failed to broadcast executeArbPacked raw tx")?;

        info!(tx = %tx_hash, nonce, "Arbitrage raw transaction broadcast successfully");

        Ok(ExecutionOutcome::Executed {
            tx_hash,
            nonce,
            max_block_number: max_block_u64,
            priority_fee_wei: dynamic_priority_fee,
            max_fee_per_gas,
            simulated_profit_wei: net_profit_after_all_gas,
        })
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
                    min_profit_wei,
                    shadow_mode,
                    current_block_hint,
                    current_base_fee_wei,
                    l1_data_fee_wei,
                )
                .await;
        }

        let max_block_u64 = current_block_hint.map(|b| b.saturating_add(2)).unwrap_or(0);

        let mut probe_params = Vec::with_capacity(opps.len());
        let mut packed_steps_vec = Vec::with_capacity(opps.len());
        let mut item_marginal_gas = Vec::with_capacity(opps.len());
        let mut total_est_gas: u64 = 25_000;

        for opp in opps {
            if opp.hops.len() < 2 {
                bail!("arbitrage path must have at least 2 hops");
            }
            let packed_steps = encode_packed_steps(store, &opp.hops)?;
            let marginal = estimate_arb_gas_units(&opp.hops).saturating_sub(21_000);
            total_est_gas = total_est_gas.saturating_add(marginal);
            item_marginal_gas.push(marginal);
            packed_steps_vec.push(packed_steps.clone());
            probe_params.push(IArbExecutor::PackedArbParams {
                baseToken: opp.base_token,
                packedSteps: packed_steps,
                amountIn: opp.amount_in,
                minProfit: U256::from(1u64),
            });
        }

        // 1. 预模拟（或盲发 85% 保守折算）获取每条子项的真实毛利，自动剔除模拟已失效的子项
        let mut active_indices: Vec<usize> = Vec::with_capacity(opps.len());
        let mut item_gross_tokens: Vec<U256> = Vec::with_capacity(opps.len());
        let mut item_gross_eths: Vec<U256> = Vec::with_capacity(opps.len());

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
                    active_indices.push(i);
                    item_gross_tokens.push(tok);
                    item_gross_eths.push(eth);
                }
            }
        } else {
            let contract = IArbExecutor::new(self.executor_address, &self.primary_provider);
            let profits = match contract
                .executeBatchArbPacked(probe_params, max_block_u64)
                .from(self.signer.address())
                .call()
                .await
            {
                Ok(p) => p,
                Err(e) => {
                    warn!(
                        batch_len = opps.len(),
                        error = %e,
                        "eth_call executeBatchArbPacked simulation reverted; aborted with 0 gas spent"
                    );
                    return Ok(ExecutionOutcome::SimulationReverted(e.to_string()));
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
                    active_indices.push(i);
                    item_gross_tokens.push(*p_token);
                    item_gross_eths.push(p_eth);
                }
            }
        }

        if active_indices.is_empty() {
            return Ok(ExecutionOutcome::SimulationReverted(
                "all batch items yielded 0 profit in simulation".to_string(),
            ));
        }

        // 若预模拟后仅剩 1 条有效机会，自动降级为更省 Gas 的单路径执行
        if active_indices.len() == 1 {
            return self
                .simulate_and_execute(
                    store,
                    &opps[active_indices[0]],
                    min_profit_wei,
                    shadow_mode,
                    current_block_hint,
                    current_base_fee_wei,
                    l1_data_fee_wei,
                )
                .await;
        }

        let surviving_est_gas: u64 = 25_000u64.saturating_add(
            active_indices
                .iter()
                .map(|&idx| item_marginal_gas[idx])
                .sum::<u64>(),
        );
        let batch_gas_limit = surviving_est_gas.saturating_mul(13).saturating_div(10);
        let batch_l1_fee = l1_data_fee_wei
            .saturating_mul((active_indices.len() as u128).saturating_add(1))
            .saturating_div(2);
        let gross_profit_eth = item_gross_eths
            .iter()
            .fold(U256::ZERO, |acc, &v| acc.saturating_add(v));

        let Some((dynamic_priority_fee, net_profit_after_all_gas)) =
            compute_profitable_priority_fee(
                gross_profit_eth,
                current_base_fee_wei,
                batch_l1_fee,
                batch_gas_limit,
                BASE_FLOOR_PRIORITY_FEE_WEI,
                self.max_priority_fee_wei,
                self.profit_bribe_bps,
                min_profit_wei,
            )
        else {
            return Ok(ExecutionOutcome::SimulationReverted(format!(
                "batch gross ETH profit {} cannot cover L2+priority+L1 gas + min_profit {}",
                gross_profit_eth, min_profit_wei
            )));
        };

        // 2. 为每条子项计算包含其分摊全口径 Gas 的链上 minProfit 底线（防止单条在 try/catch 下倒贴 Gas 成交）
        let total_batch_gas_wei =
            U256::from(current_base_fee_wei.saturating_add(dynamic_priority_fee))
                .saturating_mul(U256::from(batch_gas_limit))
                .saturating_add(U256::from(batch_l1_fee));
        let total_required_eth = total_batch_gas_wei.saturating_add(min_profit_wei);

        let mut batch_params = Vec::with_capacity(active_indices.len());
        for (pos, &idx) in active_indices.iter().enumerate() {
            let opp = &opps[idx];
            let g_tok = item_gross_tokens[pos];
            let g_eth = item_gross_eths[pos];
            let share_req_eth =
                mul_div_rounding_up(total_required_eth, g_eth, gross_profit_eth)
                    .unwrap_or(g_eth)
                    .min(g_eth);
            let Some(item_min_profit_tok) = compute_onchain_min_profit_token(
                opp.base_token,
                g_tok,
                g_eth,
                share_req_eth,
                U256::ZERO,
            ) else {
                return Ok(ExecutionOutcome::SimulationReverted(format!(
                    "failed to derive gas-covered batch minProfit for item {}",
                    idx
                )));
            };
            batch_params.push(IArbExecutor::PackedArbParams {
                baseToken: opp.base_token,
                packedSteps: packed_steps_vec[idx].clone(),
                amountIn: opp.amount_in,
                minProfit: item_min_profit_tok,
            });
        }

        if shadow_mode {
            info!(
                batch_len = batch_params.len(),
                gross_profit_eth = %format_eth(gross_profit_eth),
                net_after_all_gas = %format_eth(net_profit_after_all_gas),
                dynamic_priority_fee_wei = dynamic_priority_fee,
                gas_limit = batch_gas_limit,
                "[SHADOW BATCH] eth_call executeBatchArbPacked simulation PASSED"
            );
            return Ok(ExecutionOutcome::ShadowSimulated {
                simulated_profit_wei: net_profit_after_all_gas,
            });
        }

        let max_fee_per_gas = compute_max_fee_per_gas(current_base_fee_wei, dynamic_priority_fee);
        let calldata = Bytes::from(
            IArbExecutor::executeBatchArbPackedCall {
                batch: batch_params,
                maxBlockNumber: max_block_u64,
            }
            .abi_encode(),
        );

        info!(
            batch_len = active_indices.len(),
            gross_profit_eth = %format_eth(gross_profit_eth),
            est_net_profit_eth = %format_eth(net_profit_after_all_gas),
            calldata_bytes = calldata.len(),
            gas_limit = batch_gas_limit,
            priority_fee_wei = dynamic_priority_fee,
            max_fee_wei = max_fee_per_gas,
            max_block = max_block_u64,
            nodes = self.broadcast_providers.len(),
            "Broadcasting atomic executeBatchArbPacked raw tx..."
        );

        let (tx_hash, nonce) = self
            .sign_and_broadcast_serialized(
                self.executor_address,
                calldata,
                batch_gas_limit,
                dynamic_priority_fee,
                max_fee_per_gas,
            )
            .await
            .context("failed to broadcast executeBatchArbPacked raw tx")?;

        Ok(ExecutionOutcome::Executed {
            tx_hash,
            nonce,
            max_block_number: max_block_u64,
            priority_fee_wei: dynamic_priority_fee,
            max_fee_per_gas,
            simulated_profit_wei: net_profit_after_all_gas,
        })
    }

    /// UniswapX 意图吃单入口：持久化连接 `eth_call` 预演后，本地手签并并发广播（含全口径 Gas 覆盖的 `minProfit` + `maxBlockNumber` 保护）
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
        let steps = build_steps_from_hops(store, &plan.hops)?;
        if steps.is_empty() {
            bail!("intent route must have at least 1 hop");
        }

        let max_block_u64 = current_block_hint.map(|b| b.saturating_add(3)).unwrap_or(0);
        let max_block_number = U256::from(max_block_u64);

        let signed = IArbExecutor::SignedOrder {
            order: plan.order.encoded_order.clone(),
            sig: plan.order.signature.clone(),
        };

        let bid_priority_fee = plan.priority_fee_wei.min(self.max_priority_fee_wei);
        let max_fee_per_gas = compute_max_fee_per_gas(current_base_fee_wei, bid_priority_fee);
        let intent_gas_limit = self.gas_limit.max(280_000);

        let contract = IArbExecutor::new(self.executor_address, &self.primary_provider);

        // 注入真实 EIP-1559 竞价参数：PriorityOrderReactor 依赖 tx.gasprice - block.basefee
        // 按 mpsPerPriorityFeeWei 动态缩放用户应收输出，缺省 gas_price 会导致模拟失真或误 Revert。
        let simulated_profit = match contract
            .fillUniswapX(
                plan.order.reactor,
                signed.clone(),
                steps.clone(),
                U256::from(1u64),
                max_block_number,
            )
            .from(self.signer.address())
            .max_fee_per_gas(max_fee_per_gas)
            .max_priority_fee_per_gas(bid_priority_fee)
            .call()
            .await
        {
            Ok(profit) => profit,
            Err(e) => {
                warn!(
                    order_hash = %plan.order.order_hash,
                    bid_priority_fee_wei = bid_priority_fee,
                    error = %e,
                    "[INTENT] eth_call pre-flight simulation reverted; aborted with 0 gas spent"
                );
                return Ok(ExecutionOutcome::SimulationReverted(e.to_string()));
            }
        };

        let sim_profit_eth =
            estimate_value_in_weth(store, plan.order.output_token, simulated_profit);
        let total_gas_cost_wei = U256::from(current_base_fee_wei.saturating_add(bid_priority_fee))
            .saturating_mul(U256::from(intent_gas_limit))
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
                max_block = max_block_u64,
                "[SHADOW INTENT] eth_call fillUniswapX simulation PASSED (tx not broadcast)"
            );
            return Ok(ExecutionOutcome::ShadowSimulated {
                simulated_profit_wei: net_profit_eth,
            });
        }

        let calldata = Bytes::from(
            IArbExecutor::fillUniswapXCall {
                reactor: plan.order.reactor,
                signedOrder: signed,
                steps,
                minProfit: onchain_min_profit,
                maxBlockNumber: max_block_number,
            }
            .abi_encode(),
        );

        info!(
            order_hash = %plan.order.order_hash,
            est_net_profit_eth = %format_eth(net_profit_eth),
            onchain_min_profit = %onchain_min_profit,
            priority_fee_wei = bid_priority_fee,
            max_fee_wei = max_fee_per_gas,
            max_block = max_block_u64,
            nodes = self.broadcast_providers.len(),
            "Broadcasting raw UniswapX fillUniswapX tx..."
        );

        let (tx_hash, nonce) = self
            .sign_and_broadcast_serialized(
                self.executor_address,
                calldata,
                intent_gas_limit,
                bid_priority_fee,
                max_fee_per_gas,
            )
            .await
            .context("failed to broadcast fillUniswapX raw tx")?;

        info!(tx = %tx_hash, nonce, order_hash = %plan.order.order_hash, "UniswapX intent fill raw tx broadcast");

        Ok(ExecutionOutcome::Executed {
            tx_hash,
            nonce,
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
}
