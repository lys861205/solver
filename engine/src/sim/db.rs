use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::path::Path;
use std::str::FromStr;

use alloy::primitives::{keccak256, Address, Bytes, B256, U256};
use anyhow::{bail, Context, Result};
use revm::database_interface::DatabaseRef;
use revm::primitives::KECCAK_EMPTY;
use revm::state::{AccountInfo, Bytecode};

use crate::config::base_addresses::UNISWAPX_PRIORITY_ORDER_REACTOR;

/// 进程内零网络 I/O 热内存状态库（专供 `revm` 热路径 < 1ms 模拟）
///
/// 设计原则：
/// 1. 热路径模拟通过 `CacheDB::new(&hot_db)` 创建轻量临时写覆盖层（零全库拷贝、零网络调用）；
/// 2. 所有合约字节码在写入时即完成 `Bytecode::new_raw` 封装，避免每次模拟重复分析；
/// 3. 扁平化 `(Address, U256) -> U256` 槽位索引，消除嵌套 HashMap 指针跳转。
#[derive(Debug, Default, Clone)]
pub struct HotMemDb {
    accounts: HashMap<Address, AccountInfo>,
    code_by_hash: HashMap<B256, Bytecode>,
    storage: HashMap<(Address, U256), U256>,
    block_hashes: HashMap<u64, B256>,
    synced_block: u64,
}

impl HotMemDb {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn synced_block(&self) -> u64 {
        self.synced_block
    }

    pub fn set_synced_block(&mut self, block_number: u64) {
        self.synced_block = block_number;
    }

    pub fn account_count(&self) -> usize {
        self.accounts.len()
    }

    pub fn storage_slot_count(&self) -> usize {
        self.storage.len()
    }

    /// 写入或更新账户基础信息与合约字节码（写入时预分析 JumpTable 并建 O(1) code_hash 索引，避免每次模拟重复分析）
    pub fn insert_account(
        &mut self,
        address: Address,
        balance: U256,
        nonce: u64,
        bytecode: Option<Bytes>,
    ) {
        let (code_hash, code) = match bytecode {
            Some(bytes) if !bytes.is_empty() => {
                let bc = Bytecode::new_legacy(bytes);
                let hash = bc.hash_slow();
                self.code_by_hash.insert(hash, bc.clone());
                (hash, Some(bc))
            }
            _ => (KECCAK_EMPTY, None),
        };
        self.accounts.insert(
            address,
            AccountInfo {
                balance,
                nonce,
                code_hash,
                code,
                account_id: None,
            },
        );
    }

    /// 直接写入已构造好的 `AccountInfo`
    pub fn insert_account_info(&mut self, address: Address, info: AccountInfo) {
        if let Some(ref bc) = info.code {
            self.code_by_hash.insert(info.code_hash, bc.clone());
        }
        self.accounts.insert(address, info);
    }

    /// 写入或更新单个 Storage Slot
    #[inline]
    pub fn insert_storage(&mut self, address: Address, slot: U256, value: U256) {
        if value.is_zero() {
            self.storage.remove(&(address, slot));
        } else {
            self.storage.insert((address, slot), value);
        }
    }

    /// 记录指定区块的 blockhash（供依赖 `BLOCKHASH` 的合约使用）
    pub fn insert_block_hash(&mut self, block_number: u64, hash: B256) {
        self.block_hashes.insert(block_number, hash);
    }

    /// 将编译后的 `ArbExecutor` 运行时字节码注入指定地址，并初始化与 `ArbExecutor.sol` 严格对齐的持久化槽位：
    /// - slot 0: `owner`
    /// - slot 1: `pendingOwner = address(0)`
    /// - slot 2: `operator`
    /// - slot 3: `profitRecipient = address(0)`
    /// - slot 4: `mapping(address => bool) allowedReactors`（默认白名单 Base `PriorityOrderReactor`）
    pub fn inject_arb_executor(
        &mut self,
        executor_address: Address,
        owner: Address,
        operator: Address,
        runtime_bytecode: Bytes,
    ) {
        self.insert_account(executor_address, U256::ZERO, 1, Some(runtime_bytecode));
        self.insert_storage(executor_address, U256::from(0u64), address_to_u256(owner));
        self.insert_storage(executor_address, U256::from(1u64), U256::ZERO);
        self.insert_storage(executor_address, U256::from(2u64), address_to_u256(operator));
        self.insert_storage(executor_address, U256::from(3u64), U256::ZERO);
        self.set_allowed_reactor_slot(executor_address, UNISWAPX_PRIORITY_ORDER_REACTOR, true);
    }

    /// 设置注入的 `ArbExecutor` 的 `allowedReactors[reactor]` 槽位（mapping 位于 slot 4）
    pub fn set_allowed_reactor_slot(
        &mut self,
        executor_address: Address,
        reactor: Address,
        allowed: bool,
    ) {
        let slot = mapping_address_slot(reactor, U256::from(4u64));
        self.insert_storage(
            executor_address,
            slot,
            if allowed { U256::from(1u64) } else { U256::ZERO },
        );
    }

    /// 应用 Geth / op-geth / op-reth `debug_traceBlockByNumber(..., prestateTracer { diffMode: true })`
    /// 返回的整块 StateDiff，将所有变更账户与 Storage Slots 增量写入内存库。
    ///
    /// - `watched_addresses`: 若为 `Some(set)`，仅同步关心集合内的地址，将常驻内存压在极小范围内；
    /// - 返回本块共更新的 storage slot + 账户数。
    pub fn apply_prestate_diff(
        &mut self,
        block_number: u64,
        trace_result: &serde_json::Value,
        watched_addresses: Option<&HashSet<Address>>,
    ) -> usize {
        let Some(tx_entries) = trace_result.as_array() else {
            return 0;
        };

        let mut updates = 0usize;

        for entry in tx_entries {
            let post_obj = entry
                .get("result")
                .and_then(|r| r.get("post"))
                .or_else(|| entry.get("post"))
                .and_then(|p| p.as_object());
            let Some(post_map) = post_obj else {
                continue;
            };

            for (addr_str, acct_val) in post_map {
                let Ok(addr) = Address::from_str(addr_str) else {
                    continue;
                };
                if let Some(filter) = watched_addresses {
                    if !filter.contains(&addr) {
                        continue;
                    }
                }

                let existing = self.accounts.get(&addr).cloned().unwrap_or_default();
                let mut balance = existing.balance;
                let mut nonce = existing.nonce;
                let mut code_hash = existing.code_hash;
                let mut code = existing.code;
                let mut acct_changed = false;

                if let Some(bal_hex) = acct_val.get("balance").and_then(|v| v.as_str()) {
                    if let Some(b) = parse_hex_u256(bal_hex) {
                        balance = b;
                        acct_changed = true;
                    }
                }
                if let Some(nonce_val) = acct_val.get("nonce") {
                    if let Some(n) = nonce_val.as_u64() {
                        nonce = n;
                        acct_changed = true;
                    } else if let Some(n_str) = nonce_val.as_str() {
                        if let Some(n_u256) = parse_hex_u256(n_str) {
                            nonce = u64::try_from(n_u256).unwrap_or(nonce);
                            acct_changed = true;
                        }
                    }
                }
                if let Some(code_hex) = acct_val.get("code").and_then(|v| v.as_str()) {
                    if let Ok(raw) = parse_hex_bytes(code_hex) {
                        if !raw.is_empty() {
                            let bc = Bytecode::new_legacy(raw);
                            code_hash = bc.hash_slow();
                            self.code_by_hash.insert(code_hash, bc.clone());
                            code = Some(bc);
                            acct_changed = true;
                        }
                    }
                }

                if acct_changed {
                    self.accounts.insert(
                        addr,
                        AccountInfo {
                            balance,
                            nonce,
                            code_hash,
                            code,
                            account_id: None,
                        },
                    );
                    updates += 1;
                }

                if let Some(storage_map) = acct_val.get("storage").and_then(|v| v.as_object()) {
                    for (slot_hex, val_json) in storage_map {
                        let Some(slot) = parse_hex_u256(slot_hex) else {
                            continue;
                        };
                        let val = val_json
                            .as_str()
                            .and_then(parse_hex_u256)
                            .unwrap_or(U256::ZERO);
                        self.insert_storage(addr, slot, val);
                        updates += 1;
                    }
                }
            }
        }

        if block_number > self.synced_block {
            self.synced_block = block_number;
        }
        updates
    }
}

impl DatabaseRef for HotMemDb {
    type Error = Infallible;

    fn basic_ref(&self, address: Address) -> Result<Option<AccountInfo>, Self::Error> {
        Ok(self.accounts.get(&address).cloned())
    }

    fn code_by_hash_ref(&self, code_hash: B256) -> Result<Bytecode, Self::Error> {
        Ok(self
            .code_by_hash
            .get(&code_hash)
            .cloned()
            .unwrap_or_default())
    }

    fn storage_ref(&self, address: Address, index: U256) -> Result<U256, Self::Error> {
        Ok(self.storage.get(&(address, index)).copied().unwrap_or(U256::ZERO))
    }

    fn block_hash_ref(&self, number: u64) -> Result<B256, Self::Error> {
        Ok(self.block_hashes.get(&number).copied().unwrap_or_else(|| {
            keccak256(number.to_be_bytes())
        }))
    }
}

/// 读取 Foundry 编译产物 JSON 中的 `deployedBytecode.object`（运行时字节码）或 `bytecode.object`（部署字节码）
pub fn load_foundry_bytecode(artifact_path: impl AsRef<Path>, deployed: bool) -> Result<Bytes> {
    let raw = std::fs::read_to_string(artifact_path.as_ref())
        .with_context(|| format!("failed to read foundry artifact {}", artifact_path.as_ref().display()))?;
    let json: serde_json::Value =
        serde_json::from_str(&raw).context("failed to parse foundry artifact JSON")?;
    let field = if deployed { "deployedBytecode" } else { "bytecode" };
    let hex_str = json
        .get(field)
        .and_then(|v| v.get("object"))
        .and_then(|v| v.as_str())
        .with_context(|| format!("missing {}.object in artifact", field))?;
    let bytes = parse_hex_bytes(hex_str)?;
    if bytes.is_empty() {
        bail!("empty {} in artifact", field);
    }
    Ok(bytes)
}

#[inline]
pub fn address_to_u256(addr: Address) -> U256 {
    U256::from_be_slice(addr.as_slice())
}

/// 计算 Solidity `mapping(address => T)` 在 `slot` 处的真实存储槽位：`keccak256(abi.encode(key, slot))`
pub fn mapping_address_slot(key: Address, mapping_slot: U256) -> U256 {
    let mut buf = [0u8; 64];
    buf[12..32].copy_from_slice(key.as_slice());
    buf[32..64].copy_from_slice(&mapping_slot.to_be_bytes::<32>());
    U256::from_be_bytes(keccak256(buf).0)
}

fn parse_hex_u256(s: &str) -> Option<U256> {
    let trimmed = s.trim();
    let body = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .unwrap_or(trimmed);
    if body.is_empty() {
        return Some(U256::ZERO);
    }
    U256::from_str_radix(body, 16).ok()
}

fn parse_hex_bytes(s: &str) -> Result<Bytes> {
    let trimmed = s.trim();
    let body = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .unwrap_or(trimmed);
    let raw = alloy::hex::decode(body).context("hex decode failed")?;
    Ok(Bytes::from(raw))
}
