use alloy::consensus::{SignableTransaction, TxEip1559, TxEnvelope};
use alloy::eips::eip2718::Encodable2718;
use alloy::primitives::{Address, Bytes, TxKind, B256, U256};
use alloy::providers::Provider;
use alloy::rpc::types::TransactionRequest;
use alloy::signers::local::PrivateKeySigner;
use alloy::signers::SignerSync;
use alloy::sol_types::SolCall;
use anyhow::{bail, Context, Result};
use std::str::FromStr;
use std::sync::Arc;
use tokio::sync::Mutex;
use tracing::{info, warn};

use crate::exec::executor::encode_packed_steps;
use crate::liquidation::types::{ILiqExecutor, LiquidationPlan, LiquidationTarget};
use crate::rpc::store::PoolStore;
use crate::strategy::optimizer::format_eth;

/// 独立清算合约执行客户端（负责 calldata 编码、eth_call 预模拟、EIP-1559 签名与广播）
pub struct LiqExecutorClient<P> {
    provider: P,
    chain_id: u64,
    executor_address: Address,
    signer: PrivateKeySigner,
    nonce_lock: Arc<Mutex<Option<u64>>>,
    max_block_offset: u64,
}

#[derive(Debug, Clone)]
pub enum LiqExecutionOutcome {
    SimulatedOnly {
        simulated_profit_debt: U256,
    },
    Submitted {
        tx_hash: B256,
        simulated_profit_debt: U256,
    },
    SimReverted {
        reason: String,
    },
}

impl<P: Provider + Clone + Send + Sync + 'static> LiqExecutorClient<P> {
    pub fn new(
        provider: P,
        chain_id: u64,
        executor_address: Address,
        private_key_hex: &str,
        max_block_offset: u64,
    ) -> Result<Self> {
        let cleaned = private_key_hex.trim().trim_start_matches("0x");
        let signer = PrivateKeySigner::from_str(cleaned)
            .context("invalid PRIVATE_KEY for LiqExecutorClient")?;
        Ok(Self {
            provider,
            chain_id,
            executor_address,
            signer,
            nonce_lock: Arc::new(Mutex::new(None)),
            max_block_offset,
        })
    }

    pub fn operator_address(&self) -> Address {
        self.signer.address()
    }

    /// 将 `LiquidationPlan` 编码为 `LiqExecutor.sol` 紧凑 Calldata
    pub fn encode_calldata(
        store: &PoolStore,
        plan: &LiquidationPlan,
        max_block_number: u64,
    ) -> Result<Bytes> {
        let packed_steps = if plan.hops.is_empty() {
            Bytes::new()
        } else {
            encode_packed_steps(store, &plan.hops)?
        };

        let encoded = match &plan.target {
            LiquidationTarget::Morpho {
                market,
                borrower,
                seized_assets,
                repaid_shares,
            } => ILiqExecutor::executeMorphoLiquidationCall {
                marketParams: market.to_sol_params(),
                borrower: *borrower,
                seizedAssets: *seized_assets,
                repaidShares: *repaid_shares,
                packedSteps: packed_steps,
                minProfit: plan.min_profit_debt,
                maxBlockNumber: max_block_number,
            }
            .abi_encode(),
            LiquidationTarget::AaveV3 {
                lending_pool,
                borrower,
                collateral_asset,
                debt_asset,
                debt_to_cover,
                ..
            } => ILiqExecutor::executeAaveV3LiquidationCall {
                lendingPool: *lending_pool,
                collateralAsset: *collateral_asset,
                debtAsset: *debt_asset,
                borrower: *borrower,
                debtToCover: *debt_to_cover,
                packedSteps: packed_steps,
                minProfit: plan.min_profit_debt,
                maxBlockNumber: max_block_number,
            }
            .abi_encode(),
        };

        Ok(Bytes::from(encoded))
    }

    /// 预模拟并在非 Shadow 模式下签发清算交易
    pub async fn simulate_and_execute(
        &self,
        store: &PoolStore,
        plan: &LiquidationPlan,
        current_block: u64,
        base_fee_wei: u128,
        gas_limit: u64,
        shadow_mode: bool,
    ) -> Result<LiqExecutionOutcome> {
        let max_block = if self.max_block_offset == 0 {
            0
        } else {
            current_block.saturating_add(self.max_block_offset)
        };
        let calldata = Self::encode_calldata(store, plan, max_block)?;

        // 1. 发单前确定性 eth_call 预模拟（防止抢跑/坏账烧 Gas）
        let call_req = TransactionRequest::default()
            .from(self.signer.address())
            .to(self.executor_address)
            .input(calldata.clone().into());

        let sim_bytes = match self.provider.call(call_req).await {
            Ok(bytes) => bytes,
            Err(err) => {
                return Ok(LiqExecutionOutcome::SimReverted {
                    reason: format!("{err}"),
                });
            }
        };

        let simulated_profit = if sim_bytes.len() >= 32 {
            U256::from_be_slice(&sim_bytes[sim_bytes.len() - 32..])
        } else {
            U256::ZERO
        };

        if simulated_profit < plan.min_profit_debt {
            return Ok(LiqExecutionOutcome::SimReverted {
                reason: format!(
                    "simulated_profit {} < min_profit {}",
                    simulated_profit, plan.min_profit_debt
                ),
            });
        }

        if shadow_mode {
            info!(
                "[LIQ][SHADOW] eth_call PASSED | proto={} borrower={:#x} debt_cover={} sim_profit_debt={} est_net_eth={}",
                plan.protocol,
                plan.borrower,
                plan.debt_to_cover,
                simulated_profit,
                format_eth(plan.net_profit_eth_wei),
            );
            return Ok(LiqExecutionOutcome::SimulatedOnly {
                simulated_profit_debt: simulated_profit,
            });
        }

        // 2. 实盘 EIP-1559 签名并广播
        let mut nonce_guard = self.nonce_lock.lock().await;
        let nonce = match *nonce_guard {
            Some(n) => n,
            None => self
                .provider
                .get_transaction_count(self.signer.address())
                .await
                .context("fetch operator nonce for liquidation")?,
        };

        let max_fee_per_gas = base_fee_wei
            .saturating_mul(2)
            .saturating_add(plan.priority_fee_wei);

        let tx = TxEip1559 {
            chain_id: self.chain_id,
            nonce,
            gas_limit,
            max_fee_per_gas,
            max_priority_fee_per_gas: plan.priority_fee_wei,
            to: TxKind::Call(self.executor_address),
            value: U256::ZERO,
            access_list: Default::default(),
            input: calldata,
        };

        let sig = self
            .signer
            .sign_hash_sync(&tx.signature_hash())
            .context("sign liquidation tx")?;
        let envelope = TxEnvelope::Eip1559(tx.into_signed(sig));
        let mut raw = Vec::new();
        envelope.encode_2718(&mut raw);

        match self.provider.send_raw_transaction(&raw).await {
            Ok(pending) => {
                *nonce_guard = Some(nonce + 1);
                let tx_hash = *pending.tx_hash();
                info!(
                    "[LIQ][LIVE] tx submitted | hash={:#x} proto={} borrower={:#x} prio={}gwei est_net={}",
                    tx_hash,
                    plan.protocol,
                    plan.borrower,
                    plan.priority_fee_wei as f64 / 1e9,
                    format_eth(plan.net_profit_eth_wei),
                );
                Ok(LiqExecutionOutcome::Submitted {
                    tx_hash,
                    simulated_profit_debt: simulated_profit,
                })
            }
            Err(err) => {
                // Nonce 可能漂移，清空本地缓存下次重拉
                *nonce_guard = None;
                warn!("[LIQ][LIVE] broadcast failed: {err}");
                bail!("liquidation broadcast failed: {err}")
            }
        }
    }
}
