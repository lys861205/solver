use std::collections::HashSet;

use alloy::eips::BlockId;
use alloy::primitives::{Address, Bytes, U256};
use alloy::providers::Provider;
use anyhow::{Context, Result};
use tracing::debug;

use crate::sim::db::HotMemDb;

/// 从 RPC 预拉取好的单账户快照（避免持 `HotMemDb` 写锁期间执行网络 I/O）
pub struct HydratedAccount {
    pub address: Address,
    pub balance: U256,
    pub nonce: u64,
    pub bytecode: Option<Bytes>,
}

/// 异步拉取关心合约（池子、代币、ArbExecutor、Reactor）的字节码与余额（不持任何内存锁）
pub async fn fetch_accounts_from_rpc<P: Provider>(
    provider: &P,
    addresses: &[Address],
    block_number: Option<u64>,
) -> Result<Vec<HydratedAccount>> {
    let block_id = block_number
        .map(BlockId::number)
        .unwrap_or_else(BlockId::latest);

    let mut out = Vec::with_capacity(addresses.len());
    for &addr in addresses {
        let code = provider
            .get_code_at(addr)
            .block_id(block_id)
            .await
            .with_context(|| format!("failed to fetch code for {:?}", addr))?;
        let balance = provider
            .get_balance(addr)
            .block_id(block_id)
            .await
            .unwrap_or_default();
        let nonce = provider
            .get_transaction_count(addr)
            .block_id(block_id)
            .await
            .unwrap_or(0);

        out.push(HydratedAccount {
            address: addr,
            balance,
            nonce,
            bytecode: if code.is_empty() { None } else { Some(code) },
        });
    }
    Ok(out)
}

/// 兼容便捷入口：拉取并写入 `HotMemDb`
pub async fn hydrate_accounts_from_rpc<P: Provider>(
    provider: &P,
    db: &mut HotMemDb,
    addresses: &[Address],
    block_number: Option<u64>,
) -> Result<usize> {
    let accounts = fetch_accounts_from_rpc(provider, addresses, block_number).await?;
    let count = accounts.len();
    for acct in accounts {
        db.insert_account(acct.address, acct.balance, acct.nonce, acct.bytecode);
    }
    if let Some(bn) = block_number {
        db.set_synced_block(bn);
    }
    Ok(count)
}

/// 异步拉取整块 `debug_traceBlockByNumber` (`prestateTracer` + `diffMode: true`) 原始 JSON（不持锁）
pub async fn fetch_block_prestate_diff<P: Provider>(
    provider: &P,
    block_number: u64,
) -> Result<serde_json::Value> {
    let block_hex = format!("0x{:x}", block_number);
    let tracer_cfg = serde_json::json!({
        "tracer": "prestateTracer",
        "tracerConfig": {
            "diffMode": true
        }
    });

    provider
        .raw_request("debug_traceBlockByNumber".into(), (block_hex, tracer_cfg))
        .await
        .with_context(|| {
            format!(
                "debug_traceBlockByNumber(prestateTracer) failed at block {}",
                block_number
            )
        })
}

/// 便捷入口：拉取并直接应用整块 StateDiff
pub async fn sync_block_prestate_diff<P: Provider>(
    provider: &P,
    db: &mut HotMemDb,
    block_number: u64,
    watched_addresses: Option<&HashSet<Address>>,
) -> Result<usize> {
    let trace_val = fetch_block_prestate_diff(provider, block_number).await?;
    let updated = db.apply_prestate_diff(block_number, &trace_val, watched_addresses);
    debug!(
        block = block_number,
        updated,
        total_accounts = db.account_count(),
        total_slots = db.storage_slot_count(),
        "Applied prestateTracer diff into local HotMemDb"
    );
    Ok(updated)
}
