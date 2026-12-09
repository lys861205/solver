use std::collections::{HashMap, HashSet, VecDeque};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use alloy::primitives::{keccak256, Address, Bytes, B256};
use alloy::rpc::types::Log;
use anyhow::{Context, Result};
use futures_util::StreamExt;
use tokio::sync::{mpsc, oneshot, RwLock};
use tokio_tungstenite::{connect_async, tungstenite::Message};
use tracing::{debug, info, warn};

use crate::ops::metrics::SolverMetrics;
use crate::rpc::redact_rpc_url;
use crate::rpc::store::{PoolStore, PoolUpdateEvent};

/// 跨数据源（Flashblocks 200ms 流 / 主 WS / 额外竞速 WS）日志去重指纹
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct LogFingerprint {
    block_number: u64,
    tx_hash: B256,
    address: Address,
    topic0: B256,
    data_hash: B256,
}

#[derive(Debug, Default)]
struct DedupInner {
    seen: HashSet<LogFingerprint>,
    order: VecDeque<LogFingerprint>,
    max_entries: usize,
}

/// 线程安全有界日志去重器：
/// 让 Flashblocks 预确认流、主 WS 与 `EXTRA_WS_RPCS` 多路竞速流共享同一去重窗口，
/// 谁先到达就由谁立即更新 `PoolStore` 并触发求解，后到副本零开销丢弃。
#[derive(Debug, Clone)]
pub struct LogDedupCache {
    inner: Arc<Mutex<DedupInner>>,
}

impl LogDedupCache {
    pub fn new(max_entries: usize) -> Self {
        let cap = max_entries.max(512);
        Self {
            inner: Arc::new(Mutex::new(DedupInner {
                seen: HashSet::with_capacity(cap),
                order: VecDeque::with_capacity(cap),
                max_entries: cap,
            })),
        }
    }

    /// 若该日志此前未处理过则记录并返回 `true`；已处理过返回 `false`。
    /// 注意：`log.removed == true`（Reorg 回滚）永不去重拦截，直接放行触发自愈。
    pub fn insert_if_new(&self, log: &Log) -> bool {
        if log.removed {
            return true;
        }
        let (Some(block_number), Some(tx_hash), Some(&topic0)) =
            (log.block_number, log.transaction_hash, log.topic0())
        else {
            return true;
        };
        let fp = LogFingerprint {
            block_number,
            tx_hash,
            address: log.address(),
            topic0,
            data_hash: keccak256(&log.data().data),
        };
        let Ok(mut guard) = self.inner.lock() else {
            return true;
        };
        if !guard.seen.insert(fp) {
            return false;
        }
        guard.order.push_back(fp);
        while guard.order.len() > guard.max_entries {
            if let Some(old) = guard.order.pop_front() {
                guard.seen.remove(&old);
            }
        }
        true
    }
}

/// 单笔交易在 Base 200ms Flashblock 预确认流中的上链回执摘要（用于毫秒级释放池锁与 EOA 槽位）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FlashblockTxInclusion {
    pub tx_hash: B256,
    pub block_number: Option<u64>,
    pub flashblock_index: u64,
    pub status: Option<bool>,
}

#[derive(Debug, Default)]
struct ReceiptNotifierInner {
    recent: HashMap<B256, FlashblockTxInclusion>,
    order: VecDeque<B256>,
    max_recent: usize,
    waiters: HashMap<B256, oneshot::Sender<FlashblockTxInclusion>>,
}

/// 线程安全 Flashblocks 交易上链即时通知器：
/// - `run_flashblocks_ws_loop` 每帧解析 `metadata.receipts` 后零开销登记全部 `tx_hash`；
/// - `TxTracker` 订阅自身刚广播的 `tx_hash` 后可在 200ms 内立刻感知上链并释放 `in_flight_pools` 与 EOA 槽位，
///   不必死等 300ms~2s 的标准 HTTP `eth_getTransactionReceipt` 轮询；
/// - 内置有界 `recent` 缓存，彻底杜绝“回执先于 Tracker 订阅到达”的竞态丢失。
#[derive(Debug, Clone)]
pub struct FlashblockReceiptNotifier {
    inner: Arc<Mutex<ReceiptNotifierInner>>,
}

impl FlashblockReceiptNotifier {
    pub fn new(max_recent: usize) -> Self {
        let cap = max_recent.max(256);
        Self {
            inner: Arc::new(Mutex::new(ReceiptNotifierInner {
                recent: HashMap::with_capacity(cap),
                order: VecDeque::with_capacity(cap),
                max_recent: cap,
                waiters: HashMap::new(),
            })),
        }
    }

    pub fn record_inclusions(&self, inclusions: &[FlashblockTxInclusion]) {
        if inclusions.is_empty() {
            return;
        }
        let Ok(mut guard) = self.inner.lock() else {
            return;
        };
        for &inc in inclusions {
            if let Some(tx) = guard.waiters.remove(&inc.tx_hash) {
                let _ = tx.send(inc);
            }
            if guard.recent.insert(inc.tx_hash, inc).is_none() {
                guard.order.push_back(inc.tx_hash);
                while guard.order.len() > guard.max_recent {
                    if let Some(old) = guard.order.pop_front() {
                        guard.recent.remove(&old);
                    }
                }
            }
        }
    }

    pub fn subscribe(&self, tx_hash: B256) -> oneshot::Receiver<FlashblockTxInclusion> {
        let (tx, rx) = oneshot::channel();
        if let Ok(mut guard) = self.inner.lock() {
            if let Some(&existing) = guard.recent.get(&tx_hash) {
                let _ = tx.send(existing);
                return rx;
            }
            if guard.waiters.len() > 256 {
                guard.waiters.retain(|_, sender| !sender.is_closed());
            }
            guard.waiters.insert(tx_hash, tx);
        }
        rx
    }
}

/// 解析后的单帧 Base 200ms Flashblock 原子数据包
#[derive(Debug, Clone)]
pub struct ParsedFlashblock {
    pub index: u64,
    pub block_number: Option<u64>,
    pub base_fee_per_gas: Option<u64>,
    pub logs: Vec<Log>,
    pub tx_inclusions: Vec<FlashblockTxInclusion>,
}

fn parse_u64_json(val: &serde_json::Value) -> Option<u64> {
    if let Some(n) = val.as_u64() {
        return Some(n);
    }
    let s = val.as_str()?.trim();
    if let Some(hex_str) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u64::from_str_radix(hex_str, 16).ok()
    } else {
        s.parse::<u64>().ok()
    }
}

fn parse_bytes_hex(s: &str) -> Option<Bytes> {
    let trimmed = s.trim();
    let body = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .unwrap_or(trimmed);
    if body.is_empty() {
        return Some(Bytes::new());
    }
    alloy::hex::decode(body).ok().map(Bytes::from)
}

fn extract_receipt_logs_array(receipt_val: &serde_json::Value) -> Option<&Vec<serde_json::Value>> {
    // 支持两种结构：
    // 1) OP/Flashblocks 类型包装：{ "Eip1559": { "logs": [...] } } / "Legacy" / "Eip2930" / "Deposit" / "Eip7702"
    // 2) 扁平结构：{ "logs": [...] }
    if let Some(arr) = receipt_val.get("logs").and_then(|v| v.as_array()) {
        return Some(arr);
    }
    let obj = receipt_val.as_object()?;
    for (_, inner) in obj {
        if let Some(arr) = inner.get("logs").and_then(|v| v.as_array()) {
            return Some(arr);
        }
    }
    None
}

fn parse_status_value(val: &serde_json::Value) -> Option<bool> {
    if let Some(b) = val.as_bool() {
        return Some(b);
    }
    parse_u64_json(val).map(|n| n != 0)
}

fn extract_receipt_status(receipt_val: &serde_json::Value) -> Option<bool> {
    if let Some(s) = receipt_val.get("status").and_then(parse_status_value) {
        return Some(s);
    }
    let obj = receipt_val.as_object()?;
    for (_, inner) in obj {
        if let Some(s) = inner.get("status").and_then(parse_status_value) {
            return Some(s);
        }
    }
    None
}

/// 解析 Base 200ms Flashblocks JSON 载荷，按交易执行顺序提取全部事件日志与区块头元数据
pub fn parse_flashblock_payload(raw_bytes: &[u8]) -> Result<ParsedFlashblock> {
    let root: serde_json::Value =
        serde_json::from_slice(raw_bytes).context("invalid Flashblock JSON payload")?;

    let index = root.get("index").and_then(parse_u64_json).unwrap_or(0);
    let base_obj = root.get("base");
    let meta_obj = root.get("metadata");

    let block_number = meta_obj
        .and_then(|m| m.get("block_number"))
        .and_then(parse_u64_json)
        .or_else(|| {
            base_obj
                .and_then(|b| b.get("block_number"))
                .and_then(parse_u64_json)
        });

    let base_fee_per_gas = base_obj
        .and_then(|b| b.get("base_fee_per_gas"))
        .and_then(parse_u64_json)
        .or_else(|| {
            root.get("diff")
                .and_then(|d| d.get("base_fee_per_gas"))
                .and_then(parse_u64_json)
        });

    // 若 diff.transactions 携带原始编码交易列表，按其 keccak256(raw_tx) 恢复严格区块内交易执行顺序
    let mut tx_order: Vec<B256> = Vec::new();
    if let Some(txs) = root
        .get("diff")
        .and_then(|d| d.get("transactions"))
        .and_then(|v| v.as_array())
    {
        for tx_val in txs {
            if let Some(s) = tx_val.as_str() {
                if let Some(raw) = parse_bytes_hex(s) {
                    if !raw.is_empty() {
                        tx_order.push(keccak256(&raw));
                    }
                }
            }
        }
    }

    let mut logs = Vec::new();
    let mut tx_inclusions = Vec::new();
    if let Some(receipts_map) = meta_obj
        .and_then(|m| m.get("receipts"))
        .and_then(|r| r.as_object())
    {
        // 建立 tx_hash -> receipt 引用映射以便按交易执行顺序遍历
        let mut by_hash: HashMap<B256, &serde_json::Value> =
            HashMap::with_capacity(receipts_map.len());
        let mut fallback_order: Vec<B256> = Vec::with_capacity(receipts_map.len());
        for (k, v) in receipts_map {
            if let Ok(h) = B256::from_str(k) {
                by_hash.insert(h, v);
                fallback_order.push(h);
            }
        }

        let ordered_hashes: Vec<B256> = if !tx_order.is_empty() {
            let mut out = Vec::with_capacity(by_hash.len());
            let mut visited = HashSet::with_capacity(by_hash.len());
            for h in tx_order {
                if by_hash.contains_key(&h) && visited.insert(h) {
                    out.push(h);
                }
            }
            for h in fallback_order {
                if visited.insert(h) {
                    out.push(h);
                }
            }
            out
        } else {
            fallback_order
        };

        let mut running_log_idx = 0u64;
        for tx_hash in ordered_hashes {
            let Some(receipt_val) = by_hash.get(&tx_hash) else {
                continue;
            };
            tx_inclusions.push(FlashblockTxInclusion {
                tx_hash,
                block_number,
                flashblock_index: index,
                status: extract_receipt_status(receipt_val),
            });
            let Some(raw_logs) = extract_receipt_logs_array(receipt_val) else {
                continue;
            };
            for raw_log in raw_logs {
                let Some(addr_str) = raw_log.get("address").and_then(|v| v.as_str()) else {
                    continue;
                };
                let Ok(address) = Address::from_str(addr_str) else {
                    continue;
                };
                let mut topics = Vec::new();
                if let Some(ts) = raw_log.get("topics").and_then(|v| v.as_array()) {
                    for t in ts {
                        if let Some(t_str) = t.as_str() {
                            if let Ok(h) = B256::from_str(t_str) {
                                topics.push(h);
                            }
                        }
                    }
                }
                let data = raw_log
                    .get("data")
                    .and_then(|v| v.as_str())
                    .and_then(parse_bytes_hex)
                    .unwrap_or_default();

                let prim = alloy::primitives::Log::new_unchecked(address, topics, data);
                logs.push(Log {
                    inner: prim,
                    block_hash: None,
                    block_number,
                    block_timestamp: None,
                    transaction_hash: Some(tx_hash),
                    transaction_index: None,
                    log_index: Some(running_log_idx),
                    removed: false,
                });
                running_log_idx += 1;
            }
        }
    }

    Ok(ParsedFlashblock {
        index,
        block_number,
        base_fee_per_gas,
        logs,
        tx_inclusions,
    })
}

/// 启动 Base 200ms Flashblocks WebSocket 实时订阅协程：
/// - 单帧内整批原子应用到 `PoolStore`（单次写锁，避免半块中间态）；
/// - 通过共享 `LogDedupCache` 与规范 WS 零重复协作；
/// - 同步向 `FlashblockReceiptNotifier` 推送本帧所有已打包交易，供 `TxTracker` 200ms 内释放热门池锁；
/// - 末条事件标记 `flush_immediately = true` 且全部标记 `is_flashblock = true`。
#[allow(clippy::too_many_arguments)]
pub async fn run_flashblocks_ws_loop(
    ws_url: String,
    store: Arc<RwLock<PoolStore>>,
    event_tx: mpsc::Sender<PoolUpdateEvent>,
    dedup: LogDedupCache,
    receipt_notifier: FlashblockReceiptNotifier,
    latest_base_fee_wei: Arc<AtomicU64>,
    latest_block_number: Arc<AtomicU64>,
    metrics: Arc<SolverMetrics>,
) {
    let mut backoff_secs = 2u64;
    loop {
        info!(
            url = %redact_rpc_url(&ws_url),
            "Connecting to Base 200ms Flashblocks WebSocket stream..."
        );
        match connect_async(&ws_url).await {
            Ok((mut ws_stream, _resp)) => {
                info!(
                    url = %redact_rpc_url(&ws_url),
                    "Connected to Base 200ms Flashblocks WebSocket stream"
                );
                backoff_secs = 2;

                while let Some(msg_res) = ws_stream.next().await {
                    let payload_bytes: Vec<u8> = match msg_res {
                        Ok(Message::Text(txt)) => txt.as_bytes().to_vec(),
                        Ok(Message::Binary(bin)) => bin.to_vec(),
                        Ok(Message::Ping(_)) | Ok(Message::Pong(_)) => continue,
                        Ok(Message::Close(_)) => {
                            warn!("Flashblocks WebSocket closed by remote");
                            break;
                        }
                        Ok(_) => continue,
                        Err(e) => {
                            warn!(error = %e, "Flashblocks WebSocket read error");
                            break;
                        }
                    };

                    let parsed = match parse_flashblock_payload(&payload_bytes) {
                        Ok(p) => p,
                        Err(e) => {
                            debug!(error = %e, "Ignored non-JSON or malformed Flashblock frame");
                            continue;
                        }
                    };

                    if let Some(bn) = parsed.block_number {
                        latest_block_number.fetch_max(bn, Ordering::Relaxed);
                        metrics.latest_block.fetch_max(bn, Ordering::Relaxed);
                    }
                    if let Some(bf) = parsed.base_fee_per_gas {
                        latest_base_fee_wei.store(bf, Ordering::Relaxed);
                        metrics.base_fee_wei.store(bf, Ordering::Relaxed);
                    }

                    if parsed.logs.is_empty() && parsed.tx_inclusions.is_empty() {
                        continue;
                    }

                    // 整帧单次写锁原子应用：保证同个 200ms Flashblock 内所有 Swap/Sync/V4 事件完全一致
                    let mut emitted: Vec<PoolUpdateEvent> = Vec::new();
                    if !parsed.logs.is_empty() {
                        let mut guard = store.write().await;
                        for log in &parsed.logs {
                            if !dedup.insert_if_new(log) {
                                continue;
                            }
                            if let Some(mut ev) = guard.apply_log(log) {
                                if !ev.is_reorg {
                                    ev.is_flashblock = true;
                                    emitted.push(ev);
                                }
                            }
                        }
                    }

                    // 池状态已更新到本子块后，立刻通知 TxTracker 本子块所有已打包交易，200ms 内释放热门池锁
                    receipt_notifier.record_inclusions(&parsed.tx_inclusions);

                    if let Some(last) = emitted.last_mut() {
                        last.flush_immediately = true;
                    }
                    for ev in emitted {
                        if event_tx.send(ev).await.is_err() {
                            info!("Event receiver dropped, stopping Flashblocks loop");
                            return;
                        }
                    }
                }
            }
            Err(e) => {
                warn!(
                    url = %redact_rpc_url(&ws_url),
                    error = %e,
                    retry_secs = backoff_secs,
                    "Flashblocks WebSocket connection failed (will retry)"
                );
            }
        }
        tokio::time::sleep(Duration::from_secs(backoff_secs)).await;
        backoff_secs = (backoff_secs * 2).min(30);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::base_addresses::{UNISWAP_V4_POOL_MANAGER, USDC, WETH};
    use crate::dex::{DexPool, DexProtocol, UniV2Pool, UniV3Pool, V4PoolKey};
    use crate::math::v3::get_sqrt_ratio_at_tick;
    use crate::rpc::abi::{IUniswapV2Pair, IUniswapV4PoolManager};
    use alloy::primitives::{address, aliases::I24, aliases::U112, aliases::U160, aliases::U24, U256};
    use alloy::sol_types::SolEvent;

    #[test]
    fn test_parse_flashblock_payload_extracts_v2_and_v4_logs_and_dedups() {
        let v2_pool = address!("1111111111111111111111111111111111111111");
        let v4_key = V4PoolKey::hookless(Address::ZERO, USDC, 500, 10).unwrap();
        let v4_id = v4_key.pool_id();
        let v4_addr = v4_key.synthetic_address();

        let mut store = PoolStore::new();
        store.upsert(DexPool::UniswapV2(UniV2Pool::new(
            v2_pool,
            WETH,
            USDC,
            U256::from(100u64),
            U256::from(200u64),
        )));
        store.upsert(DexPool::UniswapV3(UniV3Pool::new_uniswap_v4(
            v4_key,
            500,
            get_sqrt_ratio_at_tick(0).unwrap(),
            0,
            10_000u128,
        )));

        let sync_ev = IUniswapV2Pair::Sync {
            reserve0: U112::from(555u64),
            reserve1: U112::from(999u64),
        };
        let sync_data = format!("0x{}", alloy::hex::encode(sync_ev.encode_data()));
        let sync_topic0 = format!("{:#x}", IUniswapV2Pair::Sync::SIGNATURE_HASH);

        let new_sqrt = get_sqrt_ratio_at_tick(20).unwrap();
        let v4_swap = IUniswapV4PoolManager::Swap {
            id: v4_id,
            sender: address!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
            amount0: -100i128,
            amount1: 100i128,
            sqrtPriceX96: U160::from(new_sqrt),
            liquidity: 42_000u128,
            tick: I24::try_from(20).unwrap(),
            fee: U24::from(500u32),
        };
        let v4_data = format!("0x{}", alloy::hex::encode(v4_swap.encode_data()));
        let v4_topic0 = format!("{:#x}", IUniswapV4PoolManager::Swap::SIGNATURE_HASH);
        let v4_topic1 = format!("{:#x}", v4_id);
        let v4_topic2 = format!("{:#x}", v4_swap.sender.into_word());

        let payload = serde_json::json!({
            "index": 3,
            "base": {
                "block_number": "0x100",
                "base_fee_per_gas": "0x989680"
            },
            "diff": {
                "transactions": []
            },
            "metadata": {
                "block_number": 256,
                "receipts": {
                    "0x1111111111111111111111111111111111111111111111111111111111111111": {
                        "Eip1559": {
                            "status": "0x1",
                            "logs": [
                                {
                                    "address": format!("{:#x}", v2_pool),
                                    "topics": [sync_topic0],
                                    "data": sync_data
                                },
                                {
                                    "address": format!("{:#x}", UNISWAP_V4_POOL_MANAGER),
                                    "topics": [v4_topic0, v4_topic1, v4_topic2],
                                    "data": v4_data
                                }
                            ]
                        }
                    }
                }
            }
        });

        let parsed = parse_flashblock_payload(payload.to_string().as_bytes()).unwrap();
        assert_eq!(parsed.index, 3);
        assert_eq!(parsed.block_number, Some(256));
        assert_eq!(parsed.base_fee_per_gas, Some(10_000_000));
        assert_eq!(parsed.logs.len(), 2);

        let dedup = LogDedupCache::new(1024);
        let mut applied = Vec::new();
        for log in &parsed.logs {
            assert!(dedup.insert_if_new(log));
            if let Some(ev) = store.apply_log(log) {
                applied.push(ev);
            }
        }
        assert_eq!(applied.len(), 2);
        assert_eq!(applied[0].protocol, DexProtocol::UniswapV2);
        assert_eq!(applied[1].protocol, DexProtocol::UniswapV4);

        // 模拟规范 WS 再次投递相同日志：必须被 LogDedupCache 精确去重
        for log in &parsed.logs {
            assert!(!dedup.insert_if_new(log));
        }

        if let Some(DexPool::UniswapV2(v2)) = store.get(&v2_pool) {
            assert_eq!(v2.reserve0, U256::from(555u64));
            assert_eq!(v2.reserve1, U256::from(999u64));
        } else {
            panic!("expected updated V2");
        }
        if let Some(DexPool::UniswapV3(v4)) = store.get(&v4_addr) {
            assert_eq!(v4.tick, 20);
            assert_eq!(v4.liquidity, 42_000u128);
        } else {
            panic!("expected updated V4");
        }

        // 验证 FlashblockReceiptNotifier 正确解析 tx_inclusions 并即时唤醒前置/后置订阅者
        assert_eq!(parsed.tx_inclusions.len(), 1);
        assert_eq!(parsed.tx_inclusions[0].status, Some(true));
        assert_eq!(parsed.tx_inclusions[0].flashblock_index, 3);

        let tx_h = parsed.tx_inclusions[0].tx_hash;
        let notifier = FlashblockReceiptNotifier::new(512);
        let mut pre_rx = notifier.subscribe(tx_h);
        notifier.record_inclusions(&parsed.tx_inclusions);
        let pre_inc = pre_rx.try_recv().expect("pre-registered waiter must wake immediately");
        assert_eq!(pre_inc.tx_hash, tx_h);
        assert_eq!(pre_inc.status, Some(true));

        let mut late_rx = notifier.subscribe(tx_h);
        let late_inc = late_rx.try_recv().expect("late subscriber must hit recent cache");
        assert_eq!(late_inc.tx_hash, tx_h);
    }
}
