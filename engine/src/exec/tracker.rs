use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use alloy::primitives::{hex, Address, B256, U256};
use alloy::providers::{Provider, RootProvider};
use alloy::rpc::types::{Log, TransactionReceipt};
use alloy::sol;
use alloy::sol_types::{SolError, SolEvent};
use tokio::sync::{mpsc, Mutex, RwLock};
use tracing::{error, info, warn};

use crate::config::base_addresses::WETH;
use crate::exec::executor::ArbExecutorClient;
use crate::exec::risk::RiskGuard;
use crate::intent::solver::estimate_value_in_weth;
use crate::ops::alert::{AlertClient, AlertLevel};
use crate::ops::journal::{JournalRecord, TradeJournal};
use crate::ops::metrics::SolverMetrics;
use crate::rpc::flashblocks::FlashblockReceiptNotifier;
use crate::rpc::store::PoolStore;
use crate::strategy::optimizer::format_eth;

sol! {
    event ArbitrageExecuted(address indexed baseToken, uint256 amountIn, uint256 profit);
    event IntentFilled(address indexed profitToken, uint256 profit);

    error Unauthorized();
    error InvalidSteps();
    error InvalidCallback();
    error InsufficientProfit(uint256 actualProfit, uint256 minProfit);
    error Expired(uint256 currentBlock, uint256 maxBlockNumber);
    error StateStale();
    error TransferFailed();
}

/// 链上 Revert 原因归因分类（区分正常 MEV 竞争失败与异常毒池/程序错误）
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RevertReason {
    /// 被同行抢跑或状态移动导致利润不足（正常竞争损耗，不拉黑池子、不计入异常熔断）
    CompetitiveInsufficientProfit { actual: U256, min: U256 },
    /// 交易延迟打包触发 `maxBlockNumber` 过期保护（不拉黑池子）
    CompetitiveExpired { current_block: u64, max_block: u64 },
    /// UniswapX 意图单已被其他 Filler 抢先成交或已过期（不拉黑池子）
    CompetitiveIntentAlreadyFilled(&'static str),
    /// 块内状态漂移（例如前序 tx 抢跑导致块中 Revert、但块末 `eth_call` 恢复盈利；证明合约与池子本身健康，绝不拉黑池子）
    CompetitiveStateDrifted(&'static str),
    /// 异常合约/池子错误（如毒池、数学偏差、权限或转账失败；计入单池隔离与全局熔断）
    Abnormal(String),
    /// 无法从 RPC 错误中还原（按保守策略计入异常）
    Unknown(String),
}

impl RevertReason {
    /// 是否属于正常的 MEV 竞争性失败（不应当触发池子黑名单与全局连续失败熔断）
    pub fn is_competitive(&self) -> bool {
        matches!(
            self,
            Self::CompetitiveInsufficientProfit { .. }
                | Self::CompetitiveExpired { .. }
                | Self::CompetitiveIntentAlreadyFilled(_)
                | Self::CompetitiveStateDrifted(_)
        )
    }

    /// 供 JSONL 复盘账本与日志记录的紧凑标签
    pub fn label(&self) -> String {
        match self {
            Self::CompetitiveInsufficientProfit { actual, min } => {
                format!("competitive:InsufficientProfit(actual={},min={})", actual, min)
            }
            Self::CompetitiveExpired {
                current_block,
                max_block,
            } => format!(
                "competitive:Expired(cur={},max={})",
                current_block, max_block
            ),
            Self::CompetitiveIntentAlreadyFilled(tag) => {
                format!("competitive:Intent({})", tag)
            }
            Self::CompetitiveStateDrifted(tag) => {
                format!("competitive:StateDrifted({})", tag)
            }
            Self::Abnormal(msg) => format!("abnormal:{}", msg),
            Self::Unknown(msg) => format!("unknown:{}", msg),
        }
    }
}

/// 从 RPC Revert 报错文本中提取并解码自定义错误，完成竞争失败 vs 异常失败归因
pub fn classify_revert_error(err_msg: &str) -> RevertReason {
    // 1. 尝试从报错字符串中提取 0x 十六进制 revert data（取首个长度 >= 8 的 hex 片段）
    for token in err_msg.split(|c: char| !c.is_ascii_alphanumeric() && c != 'x' && c != 'X') {
        let Some(hex_body) = token
            .strip_prefix("0x")
            .or_else(|| token.strip_prefix("0X"))
        else {
            continue;
        };
        if hex_body.len() < 8 || hex_body.len() % 2 != 0 {
            continue;
        }
        let Ok(bytes) = hex::decode(hex_body) else {
            continue;
        };
        if bytes.len() < 4 {
            continue;
        }
        let selector: [u8; 4] = [bytes[0], bytes[1], bytes[2], bytes[3]];

        if selector == InsufficientProfit::SELECTOR {
            if let Ok(decoded) = InsufficientProfit::abi_decode(&bytes) {
                return RevertReason::CompetitiveInsufficientProfit {
                    actual: decoded.actualProfit,
                    min: decoded.minProfit,
                };
            }
            return RevertReason::CompetitiveInsufficientProfit {
                actual: U256::ZERO,
                min: U256::ZERO,
            };
        }
        if selector == Expired::SELECTOR {
            if let Ok(decoded) = Expired::abi_decode(&bytes) {
                return RevertReason::CompetitiveExpired {
                    current_block: decoded.currentBlock.try_into().unwrap_or(u64::MAX),
                    max_block: decoded.maxBlockNumber.try_into().unwrap_or(u64::MAX),
                };
            }
            return RevertReason::CompetitiveExpired {
                current_block: 0,
                max_block: 0,
            };
        }
        if selector == StateStale::SELECTOR {
            return RevertReason::CompetitiveStateDrifted("StateStale");
        }
        // Permit2 / UniswapX 常见竞争性错误选择器
        match selector {
            // InvalidNonce() - 订单已被其他 Filler 抢先吃掉
            [0x75, 0x66, 0x88, 0xfe] => {
                return RevertReason::CompetitiveIntentAlreadyFilled("InvalidNonce");
            }
            // DeadlinePassed() / SignatureExpired(uint256)
            [0x5b, 0xf6, 0xf9, 0x16] => {
                return RevertReason::CompetitiveIntentAlreadyFilled("DeadlinePassed");
            }
            [0xcd, 0x21, 0xdb, 0x4f] => {
                return RevertReason::CompetitiveIntentAlreadyFilled("SignatureExpired");
            }
            _ => {}
        }
        if selector == Unauthorized::SELECTOR {
            return RevertReason::Abnormal("Unauthorized".to_string());
        }
        if selector == InvalidSteps::SELECTOR {
            return RevertReason::Abnormal("InvalidSteps".to_string());
        }
        if selector == InvalidCallback::SELECTOR {
            return RevertReason::Abnormal("InvalidCallback".to_string());
        }
        if selector == TransferFailed::SELECTOR {
            return RevertReason::Abnormal("TransferFailed".to_string());
        }
    }

    // 2. 文本回退匹配（部分 RPC 节点会直接返回解好的错误名）
    if err_msg.contains("InsufficientProfit") {
        return RevertReason::CompetitiveInsufficientProfit {
            actual: U256::ZERO,
            min: U256::ZERO,
        };
    }
    if err_msg.contains("Expired") {
        return RevertReason::CompetitiveExpired {
            current_block: 0,
            max_block: 0,
        };
    }
    if err_msg.contains("StateStale") {
        return RevertReason::CompetitiveStateDrifted("StateStale");
    }
    if err_msg.contains("InvalidNonce") {
        return RevertReason::CompetitiveIntentAlreadyFilled("InvalidNonce");
    }
    if err_msg.contains("DeadlinePassed") || err_msg.contains("OrderAlreadyFilled") {
        return RevertReason::CompetitiveIntentAlreadyFilled("DeadlineOrFilled");
    }

    let snippet: String = err_msg.chars().take(160).collect();
    RevertReason::Unknown(snippet)
}

/// 递归从 `debug_traceTransaction(..., callTracer)` 帧中提取最精确的 Revert 数据/错误描述
pub fn extract_trace_revert_info(frame: &serde_json::Value) -> Option<String> {
    // 优先向下深入有错误信息的子调用，拿到最底层具体的自定义错误选择器
    if let Some(calls) = frame.get("calls").and_then(|v| v.as_array()) {
        for sub in calls.iter().rev() {
            if sub.get("error").is_some() || sub.get("revertReason").is_some() {
                if let Some(deep) = extract_trace_revert_info(sub) {
                    return Some(deep);
                }
            }
        }
    }

    if let Some(out) = frame.get("output").and_then(|v| v.as_str()) {
        let stripped = out.strip_prefix("0x").or_else(|| out.strip_prefix("0X")).unwrap_or("");
        if stripped.len() >= 8 {
            return Some(out.to_string());
        }
    }
    if let Some(reason) = frame.get("revertReason").and_then(|v| v.as_str()) {
        if !reason.is_empty() {
            return Some(reason.to_string());
        }
    }
    if let Some(err) = frame.get("error").and_then(|v| v.as_str()) {
        if !err.is_empty() {
            return Some(err.to_string());
        }
    }
    None
}

/// 对已 Revert 的交易精确还原失败原因：
/// 1. 优先尝试 `debug_traceTransaction(callTracer)` 获取交易执行瞬间精确的 Revert Selector；
/// 2. 节点不支持 trace 时自动降级至原打包区块 `eth_call` 回放；若块末 `eth_call` 恢复成功，
///    则归类为 `CompetitiveStateDrifted`（说明合约与池子本身健康，只是块内前序抢跑导致失败，绝不误拉黑主池）。
async fn diagnose_revert_reason(
    provider: &RootProvider,
    tx_hash: B256,
    block_number: Option<u64>,
) -> RevertReason {
    // 1. 优先尝试精确 tx 级 callTracer（1.5s 超时；不支持 debug_* 的公共节点会毫秒级返回错误并降级）
    let trace_cfg = serde_json::json!({ "tracer": "callTracer" });
    if let Ok(Ok(trace_val)) = tokio::time::timeout(
        Duration::from_millis(1_500),
        provider.raw_request::<_, serde_json::Value>(
            "debug_traceTransaction".into(),
            (tx_hash, trace_cfg),
        ),
    )
    .await
    {
        if let Some(info_str) = extract_trace_revert_info(&trace_val) {
            return classify_revert_error(&info_str);
        }
    }

    // 2. 降级：原打包区块块末 eth_call 回放
    let Some(bn) = block_number else {
        return RevertReason::Unknown("missing_block_number".to_string());
    };

    let fetch_fut = async {
        let tx_val: serde_json::Value = provider
            .raw_request("eth_getTransactionByHash".into(), (tx_hash,))
            .await
            .map_err(|e| e.to_string())?;

        let from = tx_val.get("from").and_then(|v| v.as_str()).unwrap_or_default();
        let to = tx_val.get("to").and_then(|v| v.as_str()).unwrap_or_default();
        let input = tx_val
            .get("input")
            .or_else(|| tx_val.get("data"))
            .and_then(|v| v.as_str())
            .unwrap_or("0x");
        if from.is_empty() || to.is_empty() {
            return Err("incomplete_tx_fields".to_string());
        }

        let mut call_obj = serde_json::json!({
            "from": from,
            "to": to,
            "data": input,
        });
        if let Some(gas) = tx_val.get("gas").and_then(|v| v.as_str()) {
            call_obj["gas"] = serde_json::Value::String(gas.to_string());
        }
        if let Some(gp) = tx_val.get("gasPrice").and_then(|v| v.as_str()) {
            call_obj["gasPrice"] = serde_json::Value::String(gp.to_string());
        }

        let block_tag = format!("0x{:x}", bn);
        match provider
            .raw_request::<_, serde_json::Value>("eth_call".into(), (call_obj, block_tag))
            .await
        {
            Ok(_) => Ok(RevertReason::CompetitiveStateDrifted(
                "eth_call_succeeded_at_block_end",
            )),
            Err(e) => Ok(classify_revert_error(&e.to_string())),
        }
    };

    match tokio::time::timeout(Duration::from_secs(3), fetch_fut).await {
        Ok(Ok(reason)) => reason,
        Ok(Err(e)) => RevertReason::Unknown(e),
        Err(_) => RevertReason::Unknown("diagnose_timeout".to_string()),
    }
}

/// 实盘已广播交易的追踪描述符
#[derive(Debug, Clone)]
pub struct TrackedTx {
    pub kind: &'static str,
    pub tx_hash: B256,
    pub nonce: u64,
    /// 签发该笔交易的 EOA 槽位下标（用于多热钱包并发池精确释放负载与定向 Cancel）
    pub signer_idx: usize,
    pub max_block_number: u64,
    pub priority_fee_wei: u128,
    pub max_fee_per_gas: u128,
    pub expected_profit_wei: U256,
    pub pools: Vec<Address>,
    /// 是否由 TxTracker 在链上终态（确认/Revert/Cancel）后负责归还主循环的 `in_flight_pools` 锁
    pub release_pools_on_settle: bool,
    pub broadcast_at: Instant,
}

/// RAII 热钱包槽位负载归还守卫：确保单笔交易无论以何种终态退出，均会递减对应 EOA 槽位在途计数
struct SignerSettleGuard {
    executor: Arc<ArbExecutorClient>,
    signer_idx: usize,
}

impl Drop for SignerSettleGuard {
    fn drop(&mut self) {
        self.executor.mark_signer_tx_settled(self.signer_idx);
    }
}

/// RAII 池子在途锁归还守卫：确保单笔交易无论以何种终态退出追踪，均会归还池子在途锁
struct PoolReleaseGuard {
    tx: mpsc::UnboundedSender<Vec<Address>>,
    pools: Option<Vec<Address>>,
}

impl Drop for PoolReleaseGuard {
    fn drop(&mut self) {
        if let Some(pools) = self.pools.take() {
            if !pools.is_empty() {
                let _ = self.tx.send(pools);
            }
        }
    }
}

/// 实盘链上盈亏与执行质量账本（以 WETH wei 计价，区分真实链上盈余与 L2+L1 全部 Gas）
#[derive(Debug, Default)]
pub struct PnlLedger {
    pub confirmed_count: u64,
    pub reverted_count: u64,
    pub cancelled_count: u64,
    pub total_realized_profit_wei: U256,
    pub total_l2_gas_spent_wei: U256,
    pub total_l1_fee_spent_wei: U256,
    pub total_gas_spent_wei: U256,
    pub total_reverted_gas_wei: U256,
}

impl PnlLedger {
    pub fn record_confirmed(
        &mut self,
        realized_profit_wei: U256,
        l2_gas_cost_wei: U256,
        l1_fee_wei: U256,
    ) {
        let total_gas = l2_gas_cost_wei.saturating_add(l1_fee_wei);
        self.confirmed_count += 1;
        self.total_realized_profit_wei = self
            .total_realized_profit_wei
            .saturating_add(realized_profit_wei);
        self.total_l2_gas_spent_wei = self
            .total_l2_gas_spent_wei
            .saturating_add(l2_gas_cost_wei);
        self.total_l1_fee_spent_wei = self.total_l1_fee_spent_wei.saturating_add(l1_fee_wei);
        self.total_gas_spent_wei = self.total_gas_spent_wei.saturating_add(total_gas);
    }

    pub fn record_reverted(&mut self, l2_gas_cost_wei: U256, l1_fee_wei: U256) {
        let total_gas = l2_gas_cost_wei.saturating_add(l1_fee_wei);
        self.reverted_count += 1;
        self.total_l2_gas_spent_wei = self
            .total_l2_gas_spent_wei
            .saturating_add(l2_gas_cost_wei);
        self.total_l1_fee_spent_wei = self.total_l1_fee_spent_wei.saturating_add(l1_fee_wei);
        self.total_gas_spent_wei = self.total_gas_spent_wei.saturating_add(total_gas);
        self.total_reverted_gas_wei = self.total_reverted_gas_wei.saturating_add(total_gas);
    }

    pub fn record_cancelled(&mut self, l2_gas_cost_wei: U256, l1_fee_wei: U256) {
        let total_gas = l2_gas_cost_wei.saturating_add(l1_fee_wei);
        self.cancelled_count += 1;
        self.total_l2_gas_spent_wei = self
            .total_l2_gas_spent_wei
            .saturating_add(l2_gas_cost_wei);
        self.total_l1_fee_spent_wei = self.total_l1_fee_spent_wei.saturating_add(l1_fee_wei);
        self.total_gas_spent_wei = self.total_gas_spent_wei.saturating_add(total_gas);
        self.total_reverted_gas_wei = self.total_reverted_gas_wei.saturating_add(total_gas);
    }

    /// 真实净收益（若亏损返回 `(false, abs_loss)`，盈利返回 `(true, net_profit)`）
    pub fn net_pnl(&self) -> (bool, U256) {
        if self.total_realized_profit_wei >= self.total_gas_spent_wei {
            (
                true,
                self.total_realized_profit_wei - self.total_gas_spent_wei,
            )
        } else {
            (
                false,
                self.total_gas_spent_wei - self.total_realized_profit_wei,
            )
        }
    }
}

/// 从 Receipt 日志中解析 `ArbExecutor` 实际落袋的 `ArbitrageExecuted` / `IntentFilled` 盈利（折算为 WETH wei）
pub fn extract_realized_profit_wei(
    executor_address: Address,
    logs: &[Log],
    store: &PoolStore,
) -> Option<U256> {
    let mut matched = false;
    let mut total_weth = U256::ZERO;

    for log in logs {
        if log.address() != executor_address {
            continue;
        }
        let Some(topic0) = log.topic0() else {
            continue;
        };

        if *topic0 == ArbitrageExecuted::SIGNATURE_HASH {
            if let Ok(decoded) = ArbitrageExecuted::decode_log(&log.inner) {
                matched = true;
                let weth_val = if decoded.baseToken == WETH {
                    decoded.profit
                } else {
                    estimate_value_in_weth(store, decoded.baseToken, decoded.profit)
                };
                total_weth = total_weth.saturating_add(weth_val);
            }
        } else if *topic0 == IntentFilled::SIGNATURE_HASH {
            if let Ok(decoded) = IntentFilled::decode_log(&log.inner) {
                matched = true;
                let weth_val = if decoded.profitToken == WETH {
                    decoded.profit
                } else {
                    estimate_value_in_weth(store, decoded.profitToken, decoded.profit)
                };
                total_weth = total_weth.saturating_add(weth_val);
            }
        }
    }

    matched.then_some(total_weth)
}

/// 解析 JSON-RPC 十六进制数量（如 OP Stack Receipt 的 `l1Fee` 字段）
pub fn parse_hex_u256(hex_str: &str) -> Option<U256> {
    let trimmed = hex_str.trim();
    let stripped = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .unwrap_or(trimmed);
    if stripped.is_empty() {
        return Some(U256::ZERO);
    }
    U256::from_str_radix(stripped, 16).ok()
}

/// 读取 Base（OP Stack）交易回执中的 `l1Fee` 字段（非 OP 链或字段缺失时返回 0）
async fn fetch_op_l1_fee_wei(provider: &RootProvider, tx_hash: B256) -> U256 {
    match provider
        .raw_request::<_, serde_json::Value>("eth_getTransactionReceipt".into(), (tx_hash,))
        .await
    {
        Ok(val) => val
            .get("l1Fee")
            .and_then(|v| v.as_str())
            .and_then(parse_hex_u256)
            .unwrap_or(U256::ZERO),
        Err(_) => U256::ZERO,
    }
}

/// 启动后台实盘交易生命周期追踪器：
/// 1. 轮询链上 Receipt，解析真实盈利事件并计入 OP Stack `l1Fee`；
/// 2. 联动单池隔离黑名单、全局熔断与日内最大亏损止损；
/// 3. 写入 JSONL 持久化复盘账本、更新 Prometheus 指标并推送告警；
/// 4. 卡单超期自动同 Nonce 提价 Cancel（并追踪 Cancel 真实 Gas 计入日内亏损），终态归还 `in_flight_pools` 锁。
#[allow(clippy::too_many_arguments)]
pub fn spawn_tx_tracker(
    executor: Arc<ArbExecutorClient>,
    store: Arc<RwLock<PoolStore>>,
    risk_guard: Arc<Mutex<RiskGuard>>,
    latest_block_number: Arc<AtomicU64>,
    latest_base_fee_wei: Arc<AtomicU64>,
    in_flight_txs: Arc<AtomicUsize>,
    pool_release_tx: mpsc::UnboundedSender<Vec<Address>>,
    fb_receipt_notifier: Option<FlashblockReceiptNotifier>,
    journal: TradeJournal,
    alerts: AlertClient,
    metrics: Arc<SolverMetrics>,
) -> mpsc::Sender<TrackedTx> {
    let (tx, mut rx) = mpsc::channel::<TrackedTx>(64);
    let ledger = Arc::new(Mutex::new(PnlLedger::default()));

    tokio::spawn(async move {
        while let Some(item) = rx.recv().await {
            let exec = Arc::clone(&executor);
            let st = Arc::clone(&store);
            let rg = Arc::clone(&risk_guard);
            let blk_atomic = Arc::clone(&latest_block_number);
            let bf_atomic = Arc::clone(&latest_base_fee_wei);
            let ledger_ref = Arc::clone(&ledger);
            let inflight = Arc::clone(&in_flight_txs);
            let rel_tx = pool_release_tx.clone();
            let fb_notifier = fb_receipt_notifier.clone();
            let jn = journal.clone();
            let al = alerts.clone();
            let mt = Arc::clone(&metrics);

            inflight.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                track_single_tx(
                    exec,
                    st,
                    rg,
                    blk_atomic,
                    bf_atomic,
                    ledger_ref,
                    rel_tx,
                    fb_notifier,
                    jn,
                    al,
                    mt,
                    item,
                )
                .await;
                inflight.fetch_sub(1, Ordering::SeqCst);
            });
        }
    });

    tx
}

#[allow(clippy::too_many_arguments)]
async fn track_single_tx(
    executor: Arc<ArbExecutorClient>,
    store: Arc<RwLock<PoolStore>>,
    risk_guard: Arc<Mutex<RiskGuard>>,
    latest_block_number: Arc<AtomicU64>,
    latest_base_fee_wei: Arc<AtomicU64>,
    ledger: Arc<Mutex<PnlLedger>>,
    pool_release_tx: mpsc::UnboundedSender<Vec<Address>>,
    fb_receipt_notifier: Option<FlashblockReceiptNotifier>,
    journal: TradeJournal,
    alerts: AlertClient,
    metrics: Arc<SolverMetrics>,
    item: TrackedTx,
) {
    let mut pool_release_guard = item.release_pools_on_settle.then(|| PoolReleaseGuard {
        tx: pool_release_tx,
        pools: Some(item.pools.clone()),
    });
    let mut signer_settle_guard = Some(SignerSettleGuard {
        executor: Arc::clone(&executor),
        signer_idx: item.signer_idx,
    });
    let mut fb_rx = fb_receipt_notifier.map(|n| n.subscribe(item.tx_hash));
    let mut fb_included = false;
    let is_dex_arb = item.kind == "DEX_ARB" || item.kind == "DEX_BATCH_ARB";
    let provider = executor.provider();
    let deadline = Duration::from_secs(12);
    let mut first_poll = true;

    loop {
        let poll_delay = if first_poll {
            first_poll = false;
            Duration::from_millis(150)
        } else {
            Duration::from_millis(250)
        };

        // 优先监听 200ms Flashblocks 预确认回执：一旦在子块流中看到自身 tx_hash，
        // 立刻释放热门池在途锁与 EOA 槽位（~100-200ms），不必死等 2s 封块后的 HTTP eth_getTransactionReceipt。
        if let Some(rx) = fb_rx.as_mut() {
            tokio::select! {
                res = rx => {
                    fb_rx = None;
                    if let Ok(inc) = res {
                        fb_included = true;
                        pool_release_guard.take();
                        signer_settle_guard.take();
                        info!(
                            kind = item.kind,
                            tx = %item.tx_hash,
                            nonce = item.nonce,
                            block = ?inc.block_number,
                            flashblock_index = inc.flashblock_index,
                            status = ?inc.status,
                            elapsed_ms = item.broadcast_at.elapsed().as_millis() as u64,
                            "[TX FLASHBLOCK INCLUDED] Unlocked hot pools & EOA slot immediately; awaiting sealed receipt for final PnL"
                        );
                    }
                }
                _ = tokio::time::sleep(poll_delay) => {}
            }
        } else {
            tokio::time::sleep(poll_delay).await;
        }

        // #2 修复：用一次 raw_request 同时取回执与 OP Stack `l1Fee`，省掉第二次 eth_getTransactionReceipt；
        // alloy 的强类型 TransactionReceipt 反序列化会丢弃 l1Fee，故先取原始 JSON 字段再转回执。
        let fetched: Result<Option<(TransactionReceipt, U256)>, String> = match provider
            .raw_request::<_, Option<serde_json::Value>>(
                "eth_getTransactionReceipt".into(),
                (item.tx_hash,),
            )
            .await
        {
            Ok(None) => Ok(None),
            Ok(Some(val)) => {
                let l1_fee = val
                    .get("l1Fee")
                    .and_then(|v| v.as_str())
                    .and_then(parse_hex_u256)
                    .unwrap_or(U256::ZERO);
                match serde_json::from_value::<TransactionReceipt>(val) {
                    Ok(receipt) => Ok(Some((receipt, l1_fee))),
                    Err(e) => Err(e.to_string()),
                }
            }
            Err(e) => Err(e.to_string()),
        };

        match fetched {
            Ok(Some((receipt, l1_fee_wei))) => {
                // 回执已到手，池子状态与签名 nonce 都已是链上终态，立即释放负载锁，
                // 不再让 Revert 归因诊断（1.5s+3s 超时）占住热门池子在途锁。
                pool_release_guard.take();
                signer_settle_guard.take();

                let gas_used = U256::from(receipt.gas_used);
                let eff_gas_price = U256::from(receipt.effective_gas_price);
                let l2_gas_cost_wei = gas_used.saturating_mul(eff_gas_price);
                let total_gas_cost_wei = l2_gas_cost_wei.saturating_add(l1_fee_wei);
                let elapsed_ms = item.broadcast_at.elapsed().as_millis() as u64;

                SolverMetrics::add_u256_saturating(&metrics.l2_gas_spent_wei, l2_gas_cost_wei);
                SolverMetrics::add_u256_saturating(&metrics.l1_fee_spent_wei, l1_fee_wei);

                if receipt.status() {
                    let realized_profit_opt = {
                        let guard = store.read().await;
                        extract_realized_profit_wei(
                            executor.executor_address(),
                            receipt.inner.logs(),
                            &guard,
                        )
                    };
                    let (realized_profit_wei, profit_source) = match realized_profit_opt {
                        Some(p) => (p, "onchain_event"),
                        None => (item.expected_profit_wei, "fallback_est"),
                    };

                    let daily_tripped = {
                        let mut rg = risk_guard.lock().await;
                        rg.record_pools_success(&item.pools);
                        rg.record_daily_pnl(realized_profit_wei, total_gas_cost_wei)
                    };
                    if is_dex_arb {
                        executor.record_bid_win(&item.pools);
                    }
                    metrics.tx_confirmed.fetch_add(1, Ordering::Relaxed);
                    SolverMetrics::add_u256_saturating(
                        &metrics.realized_profit_wei,
                        realized_profit_wei,
                    );
                    if daily_tripped {
                        metrics.daily_loss_trips.fetch_add(1, Ordering::Relaxed);
                        alerts.notify(
                            "daily_loss_limit",
                            AlertLevel::Critical,
                            "Daily Loss Limit Reached",
                            format!(
                                "Trading halted for current UTC day after tx {:#x}",
                                item.tx_hash
                            ),
                        );
                    }

                    let mut lg = ledger.lock().await;
                    lg.record_confirmed(realized_profit_wei, l2_gas_cost_wei, l1_fee_wei);
                    let (is_pos, net) = lg.net_pnl();
                    info!(
                        kind = item.kind,
                        tx = %item.tx_hash,
                        nonce = item.nonce,
                        block = ?receipt.block_number,
                        gas_used = receipt.gas_used,
                        l2_gas_cost = %format_eth(l2_gas_cost_wei),
                        l1_fee = %format_eth(l1_fee_wei),
                        total_gas_cost = %format_eth(total_gas_cost_wei),
                        realized_profit = %format_eth(realized_profit_wei),
                        profit_source,
                        est_profit = %format_eth(item.expected_profit_wei),
                        elapsed_ms,
                        confirmed = lg.confirmed_count,
                        reverted = lg.reverted_count,
                        net_pnl = %format!("{}{}", if is_pos { "+" } else { "-" }, format_eth(net)),
                        "[TX CONFIRMED] Live transaction succeeded on-chain!"
                    );

                    alerts.notify(
                        format!("tx_confirmed_{:#x}", item.tx_hash),
                        AlertLevel::Info,
                        format!("💰 实盘成交确认 · {}", item.kind),
                        format!(
                            "实际利润: {}\n总 Gas 成本: {}\n累计净 PnL: {}{}\n成交/回退: {} / {}\n交易详情: https://basescan.org/tx/{:#x}",
                            format_eth(realized_profit_wei),
                            format_eth(total_gas_cost_wei),
                            if is_pos { "+" } else { "-" },
                            format_eth(net),
                            lg.confirmed_count,
                            lg.reverted_count,
                            item.tx_hash,
                        ),
                    );

                    journal.record(JournalRecord {
                        timestamp_utc: JournalRecord::now_unix_secs(),
                        event_type: "TX_CONFIRMED".to_string(),
                        kind: item.kind.to_string(),
                        tx_hash: Some(format!("{:#x}", item.tx_hash)),
                        nonce: Some(item.nonce),
                        block_number: receipt.block_number,
                        realized_profit_wei: realized_profit_wei.to_string(),
                        l2_gas_wei: l2_gas_cost_wei.to_string(),
                        l1_fee_wei: l1_fee_wei.to_string(),
                        total_gas_wei: total_gas_cost_wei.to_string(),
                        elapsed_ms,
                        note: profit_source.to_string(),
                    });
                } else {
                    let revert_reason =
                        diagnose_revert_reason(provider, item.tx_hash, receipt.block_number).await;
                    let is_competitive = revert_reason.is_competitive();
                    let reason_label = revert_reason.label();

                    // 无论竞争失败还是异常失败，烧掉的 Gas 必须严格计入日内止损账本；
                    // 仅当属于异常 Revert（非抢跑/非过期）时才拉黑池子与计入全局连续失败熔断。
                    let (newly_blacklisted, tripped, daily_tripped) = {
                        let mut rg = risk_guard.lock().await;
                        let (bl, cb) = if is_competitive {
                            (Vec::new(), false)
                        } else {
                            rg.record_pools_failure(&item.pools)
                        };
                        let dl = rg.record_daily_pnl(U256::ZERO, total_gas_cost_wei);
                        (bl, cb, dl)
                    };
                    metrics.tx_reverted.fetch_add(1, Ordering::Relaxed);
                    if is_competitive {
                        metrics
                            .tx_reverted_competitive
                            .fetch_add(1, Ordering::Relaxed);
                        if is_dex_arb {
                            executor.record_bid_outbid(&item.pools);
                        }
                    }
                    if !newly_blacklisted.is_empty() {
                        metrics
                            .pool_blacklists
                            .fetch_add(newly_blacklisted.len() as u64, Ordering::Relaxed);
                        alerts.notify(
                            format!("pool_blacklist_{:?}", newly_blacklisted[0]),
                            AlertLevel::Warn,
                            "Pool Quarantined (Auto-Blacklisted)",
                            format!(
                                "Pools {:?} quarantined after consecutive abnormal reverts ({}, tx {:#x})",
                                newly_blacklisted, reason_label, item.tx_hash
                            ),
                        );
                    }
                    if tripped {
                        metrics
                            .circuit_breaker_trips
                            .fetch_add(1, Ordering::Relaxed);
                        alerts.notify(
                            "circuit_breaker",
                            AlertLevel::Critical,
                            "Global Circuit Breaker TRIPPED",
                            format!(
                                "Paused trading after consecutive abnormal reverts ({}, tx {:#x})",
                                reason_label, item.tx_hash
                            ),
                        );
                    }
                    if daily_tripped {
                        metrics.daily_loss_trips.fetch_add(1, Ordering::Relaxed);
                        alerts.notify(
                            "daily_loss_limit",
                            AlertLevel::Critical,
                            "Daily Loss Limit Reached",
                            format!(
                                "Trading halted for current UTC day after revert {:#x} ({})",
                                item.tx_hash, reason_label
                            ),
                        );
                    }

                    let mut lg = ledger.lock().await;
                    lg.record_reverted(l2_gas_cost_wei, l1_fee_wei);
                    let (is_pos, net) = lg.net_pnl();
                    warn!(
                        kind = item.kind,
                        tx = %item.tx_hash,
                        nonce = item.nonce,
                        block = ?receipt.block_number,
                        gas_used = receipt.gas_used,
                        l2_gas_burned = %format_eth(l2_gas_cost_wei),
                        l1_fee_burned = %format_eth(l1_fee_wei),
                        total_gas_burned = %format_eth(total_gas_cost_wei),
                        elapsed_ms,
                        confirmed = lg.confirmed_count,
                        reverted = lg.reverted_count,
                        net_pnl = %format!("{}{}", if is_pos { "+" } else { "-" }, format_eth(net)),
                        competitive = is_competitive,
                        revert_reason = %reason_label,
                        circuit_tripped = tripped,
                        daily_loss_tripped = daily_tripped,
                        blacklisted_pools = ?newly_blacklisted,
                        "{}",
                        if is_competitive {
                            "[TX REVERTED - COMPETITIVE] Outbid or state moved (pools NOT blacklisted)"
                        } else {
                            "[TX REVERTED - ABNORMAL] Execution reverted (counted toward pool quarantine & circuit breaker)"
                        }
                    );

                    journal.record(JournalRecord {
                        timestamp_utc: JournalRecord::now_unix_secs(),
                        event_type: "TX_REVERTED".to_string(),
                        kind: item.kind.to_string(),
                        tx_hash: Some(format!("{:#x}", item.tx_hash)),
                        nonce: Some(item.nonce),
                        block_number: receipt.block_number,
                        realized_profit_wei: "0".to_string(),
                        l2_gas_wei: l2_gas_cost_wei.to_string(),
                        l1_fee_wei: l1_fee_wei.to_string(),
                        total_gas_wei: total_gas_cost_wei.to_string(),
                        elapsed_ms,
                        note: reason_label,
                    });
                }
                return;
            }
            Ok(None) => {
                let cur_block = latest_block_number.load(Ordering::Relaxed);
                // 若 Flashblocks 已确认打包但普通 HTTP 节点尚未同步封块回执，绝不误发 Cancel 交易；超时后直接退出等待即可
                if fb_included {
                    if item.broadcast_at.elapsed() >= deadline {
                        warn!(
                            kind = item.kind,
                            tx = %item.tx_hash,
                            nonce = item.nonce,
                            "Flashblock-included tx did not return sealed HTTP receipt within 12s; skipping cancel"
                        );
                        return;
                    }
                    continue;
                }
                let expired_by_block = item.max_block_number > 0
                    && cur_block > item.max_block_number.saturating_add(2);
                let expired_by_time = item.broadcast_at.elapsed() >= deadline;

                if expired_by_block || expired_by_time {
                    warn!(
                        kind = item.kind,
                        tx = %item.tx_hash,
                        nonce = item.nonce,
                        cur_block,
                        max_block = item.max_block_number,
                        "[TX STUCK] Unconfirmed past deadline; attempting nonce cancellation"
                    );
                    let base_fee = latest_base_fee_wei.load(Ordering::Relaxed) as u128;
                    let mut cancel_l2_gas = U256::ZERO;
                    let mut cancel_l1_fee = U256::ZERO;
                    let mut cancel_note = "stuck_nonce_cancel_failed".to_string();
                    let mut cancel_block = Some(cur_block);

                    match executor
                        .cancel_stuck_nonce(
                            item.signer_idx,
                            item.nonce,
                            item.priority_fee_wei,
                            item.max_fee_per_gas,
                            base_fee,
                        )
                        .await
                    {
                        Ok((cancel_hash, cancel_pf, _cancel_max_fee)) => {
                            // 轮询 Cancel 交易回执（最长 6s，适配 200ms 出块每 300ms 查一次），精算真实消耗的 L2+L1 Gas；若超时则按 21k gas 保守估算
                            let mut settled_cancel = false;
                            for _ in 0..20 {
                                tokio::time::sleep(Duration::from_millis(300)).await;
                                if let Ok(Some(c_receipt)) =
                                    provider.get_transaction_receipt(cancel_hash).await
                                {
                                    cancel_l2_gas = U256::from(c_receipt.gas_used)
                                        .saturating_mul(U256::from(c_receipt.effective_gas_price));
                                    cancel_l1_fee = fetch_op_l1_fee_wei(provider, cancel_hash).await;
                                    cancel_block = c_receipt.block_number.or(cancel_block);
                                    cancel_note = format!("stuck_nonce_cancelled:{:#x}", cancel_hash);
                                    settled_cancel = true;
                                    break;
                                }
                                // 极少数竞态下原交易刚被打包，避免误算
                                if let Ok(Some(_orig)) =
                                    provider.get_transaction_receipt(item.tx_hash).await
                                {
                                    cancel_note = "original_tx_mined_during_cancel".to_string();
                                    settled_cancel = true;
                                    break;
                                }
                            }
                            if !settled_cancel {
                                cancel_l2_gas = U256::from(21_000u64).saturating_mul(U256::from(
                                    base_fee.saturating_add(cancel_pf),
                                ));
                                cancel_note =
                                    format!("stuck_nonce_cancelled_est:{:#x}", cancel_hash);
                            }

                            let cancel_total_gas = cancel_l2_gas.saturating_add(cancel_l1_fee);
                            ledger
                                .lock()
                                .await
                                .record_cancelled(cancel_l2_gas, cancel_l1_fee);
                            metrics.tx_cancelled.fetch_add(1, Ordering::Relaxed);
                            SolverMetrics::add_u256_saturating(
                                &metrics.l2_gas_spent_wei,
                                cancel_l2_gas,
                            );
                            SolverMetrics::add_u256_saturating(
                                &metrics.l1_fee_spent_wei,
                                cancel_l1_fee,
                            );

                            let daily_tripped = risk_guard
                                .lock()
                                .await
                                .record_daily_pnl(U256::ZERO, cancel_total_gas);
                            if daily_tripped {
                                metrics.daily_loss_trips.fetch_add(1, Ordering::Relaxed);
                                alerts.notify(
                                    "daily_loss_limit",
                                    AlertLevel::Critical,
                                    "Daily Loss Limit Reached",
                                    format!(
                                        "Trading halted after stuck nonce cancel gas at nonce {}",
                                        item.nonce
                                    ),
                                );
                            }
                        }
                        Err(e) => {
                            error!(
                                signer_idx = item.signer_idx,
                                nonce = item.nonce,
                                error = %e,
                                "Failed to cancel stuck nonce; resetting cached nonce for resync"
                            );
                            executor.reset_nonce(item.signer_idx).await;
                        }
                    }

                    let cancel_total_gas = cancel_l2_gas.saturating_add(cancel_l1_fee);
                    journal.record(JournalRecord {
                        timestamp_utc: JournalRecord::now_unix_secs(),
                        event_type: "TX_CANCELLED".to_string(),
                        kind: item.kind.to_string(),
                        tx_hash: Some(format!("{:#x}", item.tx_hash)),
                        nonce: Some(item.nonce),
                        block_number: cancel_block,
                        realized_profit_wei: "0".to_string(),
                        l2_gas_wei: cancel_l2_gas.to_string(),
                        l1_fee_wei: cancel_l1_fee.to_string(),
                        total_gas_wei: cancel_total_gas.to_string(),
                        elapsed_ms: item.broadcast_at.elapsed().as_millis() as u64,
                        note: cancel_note,
                    });

                    if risk_guard.lock().await.record_failure() {
                        metrics
                            .circuit_breaker_trips
                            .fetch_add(1, Ordering::Relaxed);
                        warn!("RiskGuard circuit breaker TRIPPED after stuck/cancelled tx!");
                        alerts.notify(
                            "circuit_breaker",
                            AlertLevel::Critical,
                            "Global Circuit Breaker TRIPPED",
                            format!("Stuck tx cancelled at nonce {}", item.nonce),
                        );
                    }
                    return;
                }
            }
            Err(e) => {
                warn!(
                    tx = %item.tx_hash,
                    error = %e,
                    "Failed to fetch tx receipt (will retry)"
                );
                if item.broadcast_at.elapsed() >= deadline {
                    executor.reset_nonce(item.signer_idx).await;
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::base_addresses::USDC;
    use crate::dex::{DexPool, UniV2Pool};
    use alloy::primitives::address;

    #[test]
    fn test_pnl_ledger_tracks_confirmed_and_reverted_with_l1_fee() {
        let mut ledger = PnlLedger::default();
        ledger.record_confirmed(
            U256::from(1_000_000_000_000_000u128), // +0.001 ETH realized
            U256::from(100_000_000_000_000u128),   // -0.0001 ETH L2 gas
            U256::from(20_000_000_000_000u128),    // -0.00002 ETH L1 fee
        );
        ledger.record_reverted(
            U256::from(200_000_000_000_000u128), // -0.0002 ETH L2 gas burned
            U256::from(10_000_000_000_000u128),  // -0.00001 ETH L1 fee burned
        );

        assert_eq!(ledger.confirmed_count, 1);
        assert_eq!(ledger.reverted_count, 1);
        assert_eq!(
            ledger.total_l1_fee_spent_wei,
            U256::from(30_000_000_000_000u128)
        );
        let (is_pos, net) = ledger.net_pnl();
        assert!(is_pos);
        assert_eq!(net, U256::from(670_000_000_000_000u128));
    }

    #[test]
    fn test_extract_realized_profit_from_arb_and_intent_events() {
        let exec_addr = address!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        let other_addr = address!("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
        let mut store = PoolStore::new();
        // 1 WETH = 3,000 USDC
        store.upsert(DexPool::UniswapV2(UniV2Pool::new(
            address!("0000000000000000000000000000000000000099"),
            WETH,
            USDC,
            U256::from(100_000_000_000_000_000_000u128),
            U256::from(300_000_000_000u128),
        )));

        let arb_ev = ArbitrageExecuted {
            baseToken: WETH,
            amountIn: U256::from(1_000_000_000_000_000_000u128),
            profit: U256::from(2_000_000_000_000_000u128),
        };
        let arb_log = Log {
            inner: alloy::primitives::Log::new_unchecked(
                exec_addr,
                vec![ArbitrageExecuted::SIGNATURE_HASH, WETH.into_word()],
                arb_ev.encode_data().into(),
            ),
            block_hash: None,
            block_number: Some(1),
            block_timestamp: None,
            transaction_hash: None,
            transaction_index: None,
            log_index: None,
            removed: false,
        };

        let fake_log = Log {
            inner: alloy::primitives::Log::new_unchecked(
                other_addr,
                vec![ArbitrageExecuted::SIGNATURE_HASH, WETH.into_word()],
                arb_ev.encode_data().into(),
            ),
            block_hash: None,
            block_number: Some(1),
            block_timestamp: None,
            transaction_hash: None,
            transaction_index: None,
            log_index: None,
            removed: false,
        };

        let intent_ev = IntentFilled {
            profitToken: USDC,
            profit: U256::from(30_000_000u64),
        };
        let intent_log = Log {
            inner: alloy::primitives::Log::new_unchecked(
                exec_addr,
                vec![IntentFilled::SIGNATURE_HASH, USDC.into_word()],
                intent_ev.encode_data().into(),
            ),
            block_hash: None,
            block_number: Some(1),
            block_timestamp: None,
            transaction_hash: None,
            transaction_index: None,
            log_index: None,
            removed: false,
        };

        let realized =
            extract_realized_profit_wei(exec_addr, &[arb_log, fake_log, intent_log], &store)
                .expect("should decode both events");
        assert!(realized > U256::from(11_000_000_000_000_000u128));
        assert!(realized < U256::from(13_000_000_000_000_000u128));
    }

    #[test]
    fn test_parse_hex_u256_l1_fee() {
        assert_eq!(parse_hex_u256("0x0"), Some(U256::ZERO));
        assert_eq!(parse_hex_u256("0x4a817c800"), Some(U256::from(20_000_000_000u64)));
        assert_eq!(parse_hex_u256("0x"), Some(U256::ZERO));
    }

    #[test]
    fn test_classify_revert_error_splits_competitive_vs_abnormal() {
        // 1. ArbExecutor InsufficientProfit(actual=50, min=100) -> 竞争性失败
        let insuff_hex = format!(
            "execution reverted: 0x{}",
            hex::encode(
                InsufficientProfit {
                    actualProfit: U256::from(50u64),
                    minProfit: U256::from(100u64),
                }
                .abi_encode()
            )
        );
        let r1 = classify_revert_error(&insuff_hex);
        assert!(r1.is_competitive());
        assert_eq!(
            r1,
            RevertReason::CompetitiveInsufficientProfit {
                actual: U256::from(50u64),
                min: U256::from(100u64),
            }
        );

        // 2. ArbExecutor Expired(105, 102) -> 竞争性过期
        let exp_hex = format!(
            "server returned error data: \"0x{}\"",
            hex::encode(
                Expired {
                    currentBlock: U256::from(105u64),
                    maxBlockNumber: U256::from(102u64),
                }
                .abi_encode()
            )
        );
        let r2 = classify_revert_error(&exp_hex);
        assert!(r2.is_competitive());
        assert_eq!(
            r2,
            RevertReason::CompetitiveExpired {
                current_block: 105,
                max_block: 102,
            }
        );

        // 3. Permit2 InvalidNonce() (0x756688fe) -> UniswapX 竞争性失败
        let r3 = classify_revert_error("execution reverted: custom error 0x756688fe");
        assert!(r3.is_competitive());
        assert_eq!(
            r3,
            RevertReason::CompetitiveIntentAlreadyFilled("InvalidNonce")
        );

        // 4. ArbExecutor TransferFailed() -> 异常失败（应计入池子隔离/熔断）
        let tf_hex = format!(
            "execution reverted: 0x{}",
            hex::encode(TransferFailed {}.abi_encode())
        );
        let r4 = classify_revert_error(&tf_hex);
        assert!(!r4.is_competitive());
        assert_eq!(r4, RevertReason::Abnormal("TransferFailed".to_string()));

        // 5. 未知错误 -> 默认非竞争性（保守触发风控）
        let r5 = classify_revert_error("execution reverted: V2: K");
        assert!(!r5.is_competitive());

        // 6. 块内状态漂移（块末 eth_call 恢复成功）与入口早退 StateStale() -> 竞争性，绝不拉黑健康池
        let r6 = RevertReason::CompetitiveStateDrifted("eth_call_succeeded_at_block_end");
        assert!(r6.is_competitive());
        assert!(r6.label().starts_with("competitive:StateDrifted("));

        let stale_hex = format!(
            "execution reverted: 0x{}",
            hex::encode(StateStale {}.abi_encode())
        );
        let r7 = classify_revert_error(&stale_hex);
        assert!(r7.is_competitive());
        assert_eq!(r7, RevertReason::CompetitiveStateDrifted("StateStale"));
    }

    #[test]
    fn test_extract_trace_revert_info_decodes_deepest_call_frame() {
        let insuff_hex = format!(
            "0x{}",
            hex::encode(
                InsufficientProfit {
                    actualProfit: U256::from(10u64),
                    minProfit: U256::from(50u64),
                }
                .abi_encode()
            )
        );
        let trace_json = serde_json::json!({
            "type": "CALL",
            "error": "execution reverted",
            "calls": [
                {
                    "type": "CALL",
                    "output": "0x"
                },
                {
                    "type": "CALL",
                    "error": "execution reverted",
                    "output": insuff_hex
                }
            ]
        });

        let extracted = extract_trace_revert_info(&trace_json).expect("should extract nested output");
        let reason = classify_revert_error(&extracted);
        assert!(reason.is_competitive());
        assert_eq!(
            reason,
            RevertReason::CompetitiveInsufficientProfit {
                actual: U256::from(10u64),
                min: U256::from(50u64),
            }
        );
    }
}
