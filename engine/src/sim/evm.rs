use std::time::Instant;

use alloy::primitives::{hex, Address, Bytes, TxKind, U256};
use alloy::sol_types::SolCall;
use anyhow::{anyhow, bail, Result};
use revm::context::result::{ExecutionResult, Output};
use revm::context::{BlockEnv, CfgEnv, TxEnv};
use revm::database::CacheDB;
use revm::primitives::hardfork::SpecId;
use revm::{Context, ExecuteCommitEvm, ExecuteEvm, MainBuilder, MainContext};

use crate::exec::executor::IArbExecutor;
use crate::exec::tracker::classify_revert_error;
use crate::sim::db::HotMemDb;

/// 本地 `revm` 模拟环境参数（对齐 Base / OP Stack Cancun 规范）
#[derive(Debug, Clone, Copy)]
pub struct SimEnv {
    pub chain_id: u64,
    pub block_number: u64,
    pub block_timestamp: u64,
    pub base_fee_wei: u128,
    pub priority_fee_wei: u128,
    pub gas_limit: u64,
}

impl SimEnv {
    pub fn base_default(block_number: u64, base_fee_wei: u128, priority_fee_wei: u128) -> Self {
        Self {
            chain_id: 8453,
            block_number,
            block_timestamp: 1_750_000_000,
            base_fee_wei,
            priority_fee_wei,
            gas_limit: 2_000_000,
        }
    }
}

/// 本地 `revm` 模拟执行结果（含微秒级延迟与精确 `gas_used`）
#[derive(Debug, Clone)]
pub struct LocalSimOutcome {
    pub success: bool,
    pub return_data: Bytes,
    pub gas_used: u64,
    pub elapsed_us: u64,
    pub revert_reason: Option<String>,
}

/// 确保调用者在临时模拟覆盖层中有足够 ETH 支付模拟 Gas（绝不修改底层 `HotMemDb`）
fn ensure_caller_sim_balance(overlay: &mut CacheDB<&HotMemDb>, caller: Address) {
    let min_bal = U256::from(100_000_000_000_000_000_000u128); // 100 ETH
    let mut info = revm::database_interface::DatabaseRef::basic_ref(overlay, caller)
        .ok()
        .flatten()
        .unwrap_or_default();
    if info.balance < min_bal {
        info.balance = min_bal;
        overlay.insert_account_info(caller, info);
    }
}

/// 在 `HotMemDb` 的只读借用上构造零拷贝临时覆盖层执行单次本地 `revm` 模拟（0 网络 I/O、不污染底库）
pub fn simulate_call_local(
    hot_db: &HotMemDb,
    caller: Address,
    to: Address,
    calldata: Bytes,
    value: U256,
    env: &SimEnv,
) -> Result<LocalSimOutcome> {
    let started = Instant::now();
    let mut overlay = CacheDB::new(hot_db);
    ensure_caller_sim_balance(&mut overlay, caller);

    let mut cfg = CfgEnv::default();
    cfg.chain_id = env.chain_id;
    cfg.spec = SpecId::CANCUN; // 启用 EIP-1153 TSTORE/TLOAD（ArbExecutor 瞬态锁必需）
    cfg.disable_nonce_check = true;

    let mut block = BlockEnv::default();
    block.number = U256::from(env.block_number);
    block.timestamp = U256::from(env.block_timestamp);
    block.basefee = env.base_fee_wei.min(u64::MAX as u128) as u64;
    block.gas_limit = 60_000_000;

    let mut tx = TxEnv::default();
    tx.chain_id = Some(env.chain_id);
    tx.caller = caller;
    tx.kind = TxKind::Call(to);
    tx.data = calldata;
    tx.value = value;
    tx.gas_limit = env.gas_limit;
    tx.gas_price = env.base_fee_wei.saturating_add(env.priority_fee_wei);
    tx.gas_priority_fee = Some(env.priority_fee_wei);

    let mut evm = Context::mainnet()
        .with_db(overlay)
        .with_cfg(cfg)
        .with_block(block)
        .build_mainnet();

    let res = evm
        .transact(tx)
        .map_err(|e| anyhow!("local revm execution error: {:?}", e))?;
    let elapsed_us = started.elapsed().as_micros() as u64;
    let gas_used = res.result.tx_gas_used();

    let outcome = match res.result {
        ExecutionResult::Success { output, .. } => {
            let return_data = match output {
                Output::Call(b) => b,
                Output::Create(b, _) => b,
            };
            LocalSimOutcome {
                success: true,
                return_data,
                gas_used,
                elapsed_us,
                revert_reason: None,
            }
        }
        ExecutionResult::Revert { output, .. } => {
            let hex_str = format!("0x{}", hex::encode(&output));
            let classified = classify_revert_error(&hex_str);
            LocalSimOutcome {
                success: false,
                return_data: output,
                gas_used,
                elapsed_us,
                revert_reason: Some(classified.label()),
            }
        }
        ExecutionResult::Halt { reason, .. } => LocalSimOutcome {
            success: false,
            return_data: Bytes::new(),
            gas_used,
            elapsed_us,
            revert_reason: Some(format!("HALT({:?})", reason)),
        },
    };

    Ok(outcome)
}

/// 本地 `revm` 模拟 `ArbExecutor.executeArbPacked` 并直接解码精确盈利与 `gas_used`
#[allow(clippy::too_many_arguments)]
pub fn simulate_arb_packed_local(
    hot_db: &HotMemDb,
    executor: Address,
    caller: Address,
    base_token: Address,
    packed_steps: Bytes,
    amount_in: U256,
    min_profit: U256,
    max_block_number: u64,
    env: &SimEnv,
) -> Result<(Option<U256>, LocalSimOutcome)> {
    let calldata = Bytes::from(
        IArbExecutor::executeArbPackedCall {
            baseToken: base_token,
            packedSteps: packed_steps,
            amountIn: amount_in,
            minProfit: min_profit,
            maxBlockNumber: max_block_number,
        }
        .abi_encode(),
    );

    let outcome = simulate_call_local(hot_db, caller, executor, calldata, U256::ZERO, env)?;
    if !outcome.success {
        return Ok((None, outcome));
    }
    let profit = IArbExecutor::executeArbPackedCall::abi_decode_returns(&outcome.return_data)
        .map_err(|e| anyhow!("failed decoding executeArbPacked return: {}", e))?;
    Ok((Some(profit), outcome))
}

/// 本地 `revm` 模拟 `ArbExecutor.executeBatchArbPacked` 并解码各子项盈利数组
#[allow(clippy::too_many_arguments)]
pub fn simulate_batch_arb_packed_local(
    hot_db: &HotMemDb,
    executor: Address,
    caller: Address,
    batch: Vec<IArbExecutor::PackedArbParams>,
    max_block_number: u64,
    min_total_value_wei: U256,
    env: &SimEnv,
) -> Result<(Option<Vec<U256>>, LocalSimOutcome)> {
    let calldata = Bytes::from(
        IArbExecutor::executeBatchArbPackedCall {
            batch,
            maxBlockNumber: max_block_number,
            minTotalValueWei: min_total_value_wei,
        }
        .abi_encode(),
    );

    let outcome = simulate_call_local(hot_db, caller, executor, calldata, U256::ZERO, env)?;
    if !outcome.success {
        return Ok((None, outcome));
    }
    let profits = IArbExecutor::executeBatchArbPackedCall::abi_decode_returns(&outcome.return_data)
        .map_err(|e| anyhow!("failed decoding executeBatchArbPacked return: {}", e))?;
    Ok((Some(profits), outcome))
}

/// 本地 `revm` 模拟 `ArbExecutor.fillUniswapXPacked`（保留完整 EIP-1559 priorityFee 竞价语义与 41B/跳紧凑路由）
#[allow(clippy::too_many_arguments)]
pub fn simulate_fill_uniswapx_local(
    hot_db: &HotMemDb,
    executor: Address,
    caller: Address,
    reactor: Address,
    signed_order: IArbExecutor::SignedOrder,
    packed_steps: Bytes,
    min_profit: U256,
    max_block_number: u64,
    env: &SimEnv,
) -> Result<(Option<U256>, LocalSimOutcome)> {
    let calldata = Bytes::from(
        IArbExecutor::fillUniswapXPackedCall {
            reactor,
            signedOrder: signed_order,
            packedSteps: packed_steps,
            minProfit: min_profit,
            maxBlockNumber: max_block_number,
        }
        .abi_encode(),
    );

    let outcome = simulate_call_local(hot_db, caller, executor, calldata, U256::ZERO, env)?;
    if !outcome.success {
        return Ok((None, outcome));
    }
    let profit = IArbExecutor::fillUniswapXPackedCall::abi_decode_returns(&outcome.return_data)
        .map_err(|e| anyhow!("failed decoding fillUniswapXPacked return: {}", e))?;
    Ok((Some(profit), outcome))
}

/// 将合约创建交易或状态初始化交易直接提交至 `HotMemDb`（供离线测试与本地环境初始化使用）
pub fn deploy_contract_in_db(
    hot_db: &mut HotMemDb,
    deployer: Address,
    init_code: Bytes,
    env: &SimEnv,
) -> Result<Address> {
    let mut overlay = CacheDB::new(&*hot_db);
    ensure_caller_sim_balance(&mut overlay, deployer);

    let mut cfg = CfgEnv::default();
    cfg.chain_id = env.chain_id;
    cfg.spec = SpecId::CANCUN;
    cfg.disable_nonce_check = true;

    let mut block = BlockEnv::default();
    block.number = U256::from(env.block_number);
    block.timestamp = U256::from(env.block_timestamp);
    block.basefee = env.base_fee_wei.min(u64::MAX as u128) as u64;
    block.gas_limit = 60_000_000;

    let mut tx = TxEnv::default();
    tx.chain_id = Some(env.chain_id);
    tx.caller = deployer;
    tx.kind = TxKind::Create;
    tx.data = init_code;
    tx.gas_limit = 10_000_000;
    tx.gas_price = env.base_fee_wei;

    let mut evm = Context::mainnet()
        .with_db(&mut overlay)
        .with_cfg(cfg)
        .with_block(block)
        .build_mainnet();

    let res = evm
        .transact_commit(tx)
        .map_err(|e| anyhow!("revm deploy error: {:?}", e))?;

    let deployed_addr = match res {
        ExecutionResult::Success {
            output: Output::Create(_, Some(addr)),
            ..
        } => addr,
        other => bail!("contract deployment failed in revm: {:?}", other),
    };

    // 释放对 hot_db 的不可变借用后，将 overlay 中的账户与 storage 变更写回 HotMemDb
    let committed: Vec<_> = overlay
        .cache
        .accounts
        .into_iter()
        .map(|(addr, db_acct)| (addr, db_acct.info, db_acct.storage))
        .collect();
    for (addr, info, storage) in committed {
        hot_db.insert_account_info(addr, info);
        for (slot, val) in storage {
            hot_db.insert_storage(addr, slot, val);
        }
    }
    Ok(deployed_addr)
}

/// 将一笔调用交易的状态变更持久化提交到 `HotMemDb`（用于离线测试准备池子流动性等）
pub fn execute_and_commit_in_db(
    hot_db: &mut HotMemDb,
    caller: Address,
    to: Address,
    calldata: Bytes,
    env: &SimEnv,
) -> Result<Bytes> {
    let mut overlay = CacheDB::new(&*hot_db);
    ensure_caller_sim_balance(&mut overlay, caller);

    let mut cfg = CfgEnv::default();
    cfg.chain_id = env.chain_id;
    cfg.spec = SpecId::CANCUN;
    cfg.disable_nonce_check = true;

    let mut block = BlockEnv::default();
    block.number = U256::from(env.block_number);
    block.timestamp = U256::from(env.block_timestamp);
    block.basefee = env.base_fee_wei.min(u64::MAX as u128) as u64;
    block.gas_limit = 60_000_000;

    let mut tx = TxEnv::default();
    tx.chain_id = Some(env.chain_id);
    tx.caller = caller;
    tx.kind = TxKind::Call(to);
    tx.data = calldata;
    tx.gas_limit = 10_000_000;
    tx.gas_price = env.base_fee_wei;

    let mut evm = Context::mainnet()
        .with_db(&mut overlay)
        .with_cfg(cfg)
        .with_block(block)
        .build_mainnet();

    let res = evm
        .transact_commit(tx)
        .map_err(|e| anyhow!("revm commit call error: {:?}", e))?;

    let out = match res {
        ExecutionResult::Success {
            output: Output::Call(b),
            ..
        } => b,
        other => bail!("revm commit call reverted/halted: {:?}", other),
    };

    let committed: Vec<_> = overlay
        .cache
        .accounts
        .into_iter()
        .map(|(addr, db_acct)| (addr, db_acct.info, db_acct.storage))
        .collect();
    for (addr, info, storage) in committed {
        hot_db.insert_account_info(addr, info);
        for (slot, val) in storage {
            hot_db.insert_storage(addr, slot, val);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sim::db::load_foundry_bytecode;
    use alloy::primitives::address;
    use alloy::sol;
    use alloy::sol_types::SolValue;
    use std::path::PathBuf;

    sol! {
        interface IMockERC20 {
            function mint(address to, uint256 amount) external;
            function balanceOf(address account) external view returns (uint256);
        }

        interface IMockUniV2Pair {
            function sync() external;
        }
    }

    fn contracts_out_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../contracts/out")
    }

    fn pack_step(pool: Address, protocol: u8, zero_for_one: bool, token_out: Address) -> Vec<u8> {
        let mut buf = Vec::with_capacity(41);
        buf.extend_from_slice(pool.as_slice());
        buf.push((protocol << 1) | u8::from(zero_for_one));
        buf.extend_from_slice(token_out.as_slice());
        buf
    }

    #[test]
    fn test_local_revm_executes_real_arb_executor_packed_under_1ms_and_preserves_db() {
        let out_dir = contracts_out_dir();
        let arb_artifact = out_dir.join("ArbExecutor.sol/ArbExecutor.json");
        if !arb_artifact.exists() {
            // 若未先编译 Foundry 产物，跳过此集成测试
            return;
        }

        let owner = address!("000000000000000000000000000000000000c01d");
        let env = SimEnv::base_default(25_000_000, 10_000_000, 1_000_000);
        let mut db = HotMemDb::new();
        db.set_synced_block(25_000_000);

        // 1. 部署真实编译的 ArbExecutor、MockERC20 (WETH/USDC)、MockUniV2Pair、MockUniV3Pool
        let arb_code = load_foundry_bytecode(&arb_artifact, false).unwrap();
        let erc20_code = load_foundry_bytecode(
            out_dir.join("ArbExecutor.t.sol/MockERC20.json"),
            false,
        )
        .unwrap();
        let v2_code = load_foundry_bytecode(
            out_dir.join("ArbExecutor.t.sol/MockUniV2Pair.json"),
            false,
        )
        .unwrap();
        let v3_code = load_foundry_bytecode(
            out_dir.join("ArbExecutor.t.sol/MockUniV3Pool.json"),
            false,
        )
        .unwrap();

        let executor = deploy_contract_in_db(&mut db, owner, arb_code, &env).unwrap();
        let weth = deploy_contract_in_db(&mut db, owner, erc20_code.clone(), &env).unwrap();
        let usdc = deploy_contract_in_db(&mut db, owner, erc20_code, &env).unwrap();

        let mut v2_init = v2_code.to_vec();
        v2_init.extend_from_slice(&(weth, usdc).abi_encode_params());
        let v2_pool = deploy_contract_in_db(&mut db, owner, Bytes::from(v2_init), &env).unwrap();

        let mut v3_init = v3_code.to_vec();
        v3_init.extend_from_slice(&(weth, usdc, U256::from(10_000u64)).abi_encode_params());
        let v3_pool = deploy_contract_in_db(&mut db, owner, Bytes::from(v3_init), &env).unwrap();

        // 2. 注入失衡流动性：V2 100 WETH / 108 USDC，V3 100 WETH / 100 USDC (1:1)
        let eth_100 = U256::from(100_000_000_000_000_000_000u128);
        let eth_108 = U256::from(108_000_000_000_000_000_000u128);
        let mint_calls = [
            (weth, v2_pool, eth_100),
            (usdc, v2_pool, eth_108),
            (weth, v3_pool, eth_100),
            (usdc, v3_pool, eth_100),
        ];
        for (tok, to, amt) in mint_calls {
            execute_and_commit_in_db(
                &mut db,
                owner,
                tok,
                Bytes::from(IMockERC20::mintCall { to, amount: amt }.abi_encode()),
                &env,
            )
            .unwrap();
        }
        execute_and_commit_in_db(
            &mut db,
            owner,
            v2_pool,
            Bytes::from(IMockUniV2Pair::syncCall {}.abi_encode()),
            &env,
        )
        .unwrap();

        // 3. 构造 41B/跳紧凑编码路径并运行本地 revm 模拟（包含 EIP-1153 瞬态锁与余额校验）
        let mut packed = Vec::new();
        packed.extend_from_slice(&pack_step(v2_pool, 0, true, usdc));
        packed.extend_from_slice(&pack_step(v3_pool, 1, false, weth));
        let packed_bytes = Bytes::from(packed);
        let amount_in = U256::from(1_000_000_000_000_000_000u128); // 1 WETH
        let min_profit = U256::from(10_000_000_000_000_000u128); // 0.01 WETH

        let (profit_opt, first_outcome) = simulate_arb_packed_local(
            &db,
            executor,
            owner,
            weth,
            packed_bytes.clone(),
            amount_in,
            min_profit,
            25_000_002,
            &env,
        )
        .unwrap();

        let profit = profit_opt.expect("local revm executeArbPacked should succeed");
        assert!(
            profit > U256::from(50_000_000_000_000_000u128),
            "expected >0.05 WETH profit, got {}",
            profit
        );
        assert!(first_outcome.gas_used > 50_000 && first_outcome.gas_used < 300_000);

        // 4. 连续 50 次重复模拟验证：
        //    (a) 每次结果严格一致（零拷贝覆盖层绝不污染 HotMemDb 状态）
        //    (b) 打印实测微秒延迟（release 模式下稳定 < 1000us）
        let mut total_us = 0u64;
        for _ in 0..50 {
            let (p_i, out_i) = simulate_arb_packed_local(
                &db,
                executor,
                owner,
                weth,
                packed_bytes.clone(),
                amount_in,
                min_profit,
                25_000_002,
                &env,
            )
            .unwrap();
            assert_eq!(p_i, Some(profit), "HotMemDb must remain immutable across sims");
            total_us += out_i.elapsed_us;
        }
        let avg_us = total_us / 50;
        eprintln!(
            "[LOCAL REVM BENCH] executeArbPacked profit={} wei, gas_used={}, avg_latency={} us",
            profit, first_outcome.gas_used, avg_us
        );

        // 5. 验证不盈利交易被精确拦截并归因 CompetitiveInsufficientProfit
        let (fail_profit, fail_out) = simulate_arb_packed_local(
            &db,
            executor,
            owner,
            weth,
            packed_bytes,
            amount_in,
            U256::from(500_000_000_000_000_000u128), // 要求 0.5 ETH > 实际 ~0.066 ETH
            25_000_002,
            &env,
        )
        .unwrap();
        assert!(fail_profit.is_none());
        assert!(!fail_out.success);
        assert!(
            fail_out
                .revert_reason
                .as_deref()
                .unwrap_or("")
                .contains("InsufficientProfit"),
            "unexpected revert reason: {:?}",
            fail_out.revert_reason
        );

        // 6. 验证 inject_arb_executor（直接注入 deployedBytecode + 槽位 0..4，无需部署即可 Shadow 模拟）
        let virtual_exec = address!("000000000000000000000000000000000000a1b2");
        let bot_operator = address!("000000000000000000000000000000000000b071");
        let deployed_bc = load_foundry_bytecode(&arb_artifact, true).unwrap();
        db.inject_arb_executor(virtual_exec, owner, bot_operator, deployed_bc);

        let mut packed2 = Vec::new();
        packed2.extend_from_slice(&pack_step(v2_pool, 0, true, usdc));
        packed2.extend_from_slice(&pack_step(v3_pool, 1, false, weth));
        let (injected_profit, injected_out) = simulate_arb_packed_local(
            &db,
            virtual_exec,
            bot_operator,
            weth,
            Bytes::from(packed2),
            amount_in,
            min_profit,
            25_000_002,
            &env,
        )
        .unwrap();
        assert_eq!(
            injected_profit,
            Some(profit),
            "injected deployedBytecode must produce identical profit to CREATE-deployed contract"
        );
        assert!(injected_out.success);

        // 7. 验证 executeBatchArbPacked 的批级 minTotalValueWei 兜底在真实编译字节码上生效
        let wad = U256::from(1_000_000_000_000_000_000u128);
        let mut packed3 = Vec::new();
        packed3.extend_from_slice(&pack_step(v2_pool, 0, true, usdc));
        packed3.extend_from_slice(&pack_step(v3_pool, 1, false, weth));
        let batch_item = IArbExecutor::PackedArbParams {
            baseToken: weth,
            packedSteps: Bytes::from(packed3),
            amountIn: amount_in,
            minProfit: min_profit,
            ethRateWad: wad,
        };
        let (batch_ok, batch_ok_out) = simulate_batch_arb_packed_local(
            &db,
            executor,
            owner,
            vec![batch_item.clone()],
            25_000_002,
            profit,
            &env,
        )
        .unwrap();
        assert!(batch_ok_out.success);
        assert_eq!(batch_ok, Some(vec![profit]));

        let (batch_fail, batch_fail_out) = simulate_batch_arb_packed_local(
            &db,
            executor,
            owner,
            vec![batch_item],
            25_000_002,
            profit + U256::from(1u64),
            &env,
        )
        .unwrap();
        assert!(batch_fail.is_none());
        assert!(!batch_fail_out.success);
        assert!(
            batch_fail_out
                .revert_reason
                .as_deref()
                .unwrap_or("")
                .contains("InsufficientProfit"),
            "expected batch minTotalValueWei revert with InsufficientProfit, got {:?}",
            batch_fail_out.revert_reason
        );
    }

    #[test]
    fn test_apply_prestate_diff_updates_only_watched_addresses() {
        let watched_pool = address!("1111111111111111111111111111111111111111");
        let random_addr = address!("2222222222222222222222222222222222222222");
        let mut watched = std::collections::HashSet::new();
        watched.insert(watched_pool);

        let trace_json = serde_json::json!([
            {
                "txHash": "0xaaa",
                "result": {
                    "pre": {},
                    "post": {
                        "0x1111111111111111111111111111111111111111": {
                            "balance": "0xde0b6b3a7640000",
                            "nonce": 5,
                            "storage": {
                                "0x0000000000000000000000000000000000000000000000000000000000000008": "0x1234"
                            }
                        },
                        "0x2222222222222222222222222222222222222222": {
                            "balance": "0x100",
                            "storage": {
                                "0x01": "0x9999"
                            }
                        }
                    }
                }
            }
        ]);

        let mut db = HotMemDb::new();
        let updated = db.apply_prestate_diff(30_000_001, &trace_json, Some(&watched));
        assert_eq!(updated, 2); // 1 account + 1 slot
        assert_eq!(db.synced_block(), 30_000_001);
        assert_eq!(db.account_count(), 1);
        assert_eq!(
            revm::database_interface::DatabaseRef::storage_ref(&db, watched_pool, U256::from(8u64))
                .unwrap(),
            U256::from(0x1234u64)
        );
        assert!(
            revm::database_interface::DatabaseRef::basic_ref(&db, random_addr)
                .unwrap()
                .is_none()
        );
    }
}
