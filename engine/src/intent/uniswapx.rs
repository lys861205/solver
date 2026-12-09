use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use alloy::primitives::Address;
use anyhow::{Context, Result};
use tokio::sync::{mpsc, RwLock};
use tracing::{debug, info, warn};

use crate::config::base_addresses::WETH;
use crate::intent::types::{DecodedIntentOrder, UniswapXOrdersResponse};

/// 单轮 UniswapX 意图订单轮询结果（含原始返回数与过滤后的白名单订单）
#[derive(Debug, Clone)]
pub struct IntentPollBatch {
    pub raw_count: usize,
    pub orders: Vec<DecodedIntentOrder>,
}

/// Base 链 UniswapX 公开意图订单客户端（免费 API，低频轮询防限流；支持动态同步新发现代币白名单）
pub struct UniswapXClient {
    http: reqwest::Client,
    api_url: String,
    chain_id: u64,
    allowed_tokens: Arc<RwLock<HashSet<Address>>>,
}

impl UniswapXClient {
    pub fn new(api_url: String, chain_id: u64, allowed_tokens: HashSet<Address>) -> Result<Self> {
        Self::with_shared_allowed_tokens(api_url, chain_id, Arc::new(RwLock::new(allowed_tokens)))
    }

    pub fn with_shared_allowed_tokens(
        api_url: String,
        chain_id: u64,
        allowed_tokens: Arc<RwLock<HashSet<Address>>>,
    ) -> Result<Self> {
        let mut builder = reqwest::Client::builder()
            .http1_only()
            // 强制 TLS 1.2，避免 rustls 0.23 默认发送超大后量子 MLKEM768 ClientHello (>1500B 分片) 导致代理 SNI 嗅探超时
            .tls_version_max(reqwest::tls::Version::TLS_1_2)
            // 强制走 IPv4，避开 macOS TUN/Fake-IP 模式下 IPv6 (::ffff:0:c612:xx) 黑洞超时
            .local_address(IpAddr::V4(Ipv4Addr::UNSPECIFIED))
            .timeout(Duration::from_secs(10))
            .user_agent("base-dex-arb-solver/0.1");

        if let Ok(proxy_url) = std::env::var("UNISWAPX_PROXY") {
            let trimmed = proxy_url.trim();
            if !trimmed.is_empty() {
                builder = builder.proxy(
                    reqwest::Proxy::all(trimmed).context("invalid UNISWAPX_PROXY url")?,
                );
            } else {
                builder = builder.no_proxy();
            }
        } else {
            // 默认直连（兼容 Clash/Surge TUN 透明代理，避免被失效的系统 HTTP 代理端口断流）
            builder = builder.no_proxy();
        }

        let http = builder
            .build()
            .context("failed to build reqwest HTTP client")?;
        Ok(Self {
            http,
            api_url,
            chain_id,
            allowed_tokens,
        })
    }

    /// 拉取当前开放的意图订单（返回原始订单数 + 过白名单后的订单列表）
    pub async fn fetch_open_orders_batch(&self) -> Result<IntentPollBatch> {
        let url = format!(
            "{}?chainId={}&orderStatus=open&orderType=Priority",
            self.api_url.trim_end_matches('/'),
            self.chain_id
        );

        let resp = self
            .http
            .get(&url)
            .send()
            .await
            .context("UniswapX API request failed")?;

        if !resp.status().is_success() {
            anyhow::bail!("UniswapX API returned HTTP {}", resp.status());
        }

        let body = resp.bytes().await.context("failed reading UniswapX body")?;
        let now_secs = current_unix_secs();
        let allowed_snapshot = self.allowed_tokens.read().await.clone();
        let (raw_count, orders) =
            parse_and_filter_orders_with_stats(&body, &allowed_snapshot, now_secs)?;
        Ok(IntentPollBatch { raw_count, orders })
    }

    /// 拉取当前开放的白名单用户意图订单
    pub async fn fetch_open_orders(&self) -> Result<Vec<DecodedIntentOrder>> {
        Ok(self.fetch_open_orders_batch().await?.orders)
    }
}

/// 纯函数解析并按白名单 + 未过期条件过滤订单，同时返回 API 原始订单总数
pub fn parse_and_filter_orders_with_stats(
    json_bytes: &[u8],
    allowed_tokens: &HashSet<Address>,
    now_secs: u64,
) -> Result<(usize, Vec<DecodedIntentOrder>)> {
    let parsed: UniswapXOrdersResponse =
        serde_json::from_slice(json_bytes).context("failed to parse UniswapX JSON response")?;
    let raw_count = parsed.orders.len();

    let mut valid = Vec::new();
    for raw in &parsed.orders {
        match DecodedIntentOrder::from_api_order(raw) {
            Ok(order) => {
                if order.deadline <= now_secs {
                    continue;
                }
                // 允许原生 ETH 输出（Address::ZERO，由合约末跳换 WETH 后自动 withdraw 解包交付）
                let effective_out = if order.output_token.is_zero() {
                    WETH
                } else {
                    order.output_token
                };
                if !allowed_tokens.contains(&order.input_token)
                    || !allowed_tokens.contains(&effective_out)
                {
                    continue;
                }
                valid.push(order);
            }
            Err(e) => {
                debug!(order_hash = %raw.order_hash, error = %e, "Skipped non-standard UniswapX order");
            }
        }
    }

    Ok((raw_count, valid))
}

/// 纯函数解析并按白名单 + 未过期条件过滤订单（便于离线单元测试）
pub fn parse_and_filter_orders(
    json_bytes: &[u8],
    allowed_tokens: &HashSet<Address>,
    now_secs: u64,
) -> Result<Vec<DecodedIntentOrder>> {
    let (_, valid) = parse_and_filter_orders_with_stats(json_bytes, allowed_tokens, now_secs)?;
    Ok(valid)
}

/// 后台定时轮询 UniswapX 意图订单流并推送给主事件循环
pub async fn run_intent_poll_loop(
    client: UniswapXClient,
    poll_interval_ms: u64,
    intent_tx: mpsc::Sender<IntentPollBatch>,
) {
    info!(
        interval_ms = poll_interval_ms,
        "Starting UniswapX PriorityOrder intent polling loop on Base..."
    );

    let mut ticker = tokio::time::interval(Duration::from_millis(poll_interval_ms.max(200)));
    let mut connected_logged = false;
    loop {
        ticker.tick().await;
        match client.fetch_open_orders_batch().await {
            Ok(batch) => {
                if !connected_logged {
                    info!(
                        raw_open_orders = batch.raw_count,
                        open_whitelisted_orders = batch.orders.len(),
                        "UniswapX API connected successfully"
                    );
                    connected_logged = true;
                }
                if intent_tx.send(batch).await.is_err() {
                    info!("Intent receiver dropped, stopping UniswapX poll loop");
                    return;
                }
            }
            Err(e) => {
                warn!(error = %format!("{e:#}"), "UniswapX open orders poll failed (will retry)");
            }
        }
    }
}

pub fn current_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[derive(Debug, Clone)]
enum IntentOrderState {
    Evaluated {
        last_checked: Instant,
        evaluated_at_block: u64,
        deadline: u64,
    },
    Submitted {
        deadline: u64,
    },
}

/// UniswapX 意图单生命周期调度缓存：
/// - 提前 1 个区块（`current_block + 1 >= auction_start_block`）即触发评估与抢单，确保直接打入 `auction_start_block` 当块而非晚一拍；
/// - 若在起拍前一块预评未成交，一旦真实跨入 `auction_start_block` 立即绕过冷却时间重评；
/// - 已提交链上的订单锁定防重复吃单；定期按 `deadline` 精准清理过期条目。
#[derive(Debug)]
pub struct IntentOrderCache {
    entries: HashMap<String, IntentOrderState>,
    reeval_cooldown: Duration,
}

impl IntentOrderCache {
    pub fn new(reeval_cooldown: Duration) -> Self {
        Self {
            entries: HashMap::new(),
            reeval_cooldown,
        }
    }

    /// 判断订单此刻是否应该被评估（返回 `(should_eval, is_first_time)`）
    pub fn should_evaluate(
        &self,
        order_hash: &str,
        auction_start_block: u64,
        current_block: u64,
        deadline: u64,
        now_secs: u64,
        now: Instant,
    ) -> (bool, bool) {
        if deadline <= now_secs {
            return (false, false);
        }
        // current_block 为已出块的最新块高，Sequencer 正在打包的是 current_block + 1；
        // 仅当起拍块还差 >= 2 个块时才等待，差 1 个块时立即提前评估以抢占 auction_start_block 当块打包
        if current_block > 0 && auction_start_block > current_block.saturating_add(1) {
            return (false, false);
        }

        match self.entries.get(order_hash) {
            None => (true, true),
            Some(IntentOrderState::Submitted { .. }) => (false, false),
            Some(IntentOrderState::Evaluated {
                last_checked,
                evaluated_at_block,
                ..
            }) => {
                // 若此前在 startBlock-1 提前预评未成交，跨入 startBlock 当块时立即重评（不受 reeval_cooldown 阻塞）
                let crossed_into_start_block = current_block > 0
                    && *evaluated_at_block < auction_start_block
                    && current_block >= auction_start_block;
                (
                    crossed_into_start_block || now.duration_since(*last_checked) >= self.reeval_cooldown,
                    false,
                )
            }
        }
    }

    pub fn mark_evaluated(
        &mut self,
        order_hash: String,
        deadline: u64,
        current_block: u64,
        now: Instant,
    ) {
        if matches!(
            self.entries.get(&order_hash),
            Some(IntentOrderState::Submitted { .. })
        ) {
            return;
        }
        self.entries.insert(
            order_hash,
            IntentOrderState::Evaluated {
                last_checked: now,
                evaluated_at_block: current_block,
                deadline,
            },
        );
    }

    pub fn mark_submitted(&mut self, order_hash: String, deadline: u64) {
        self.entries
            .insert(order_hash, IntentOrderState::Submitted { deadline });
    }

    pub fn prune_expired(&mut self, now_secs: u64) {
        self.entries.retain(|_, state| match state {
            IntentOrderState::Evaluated { deadline, .. }
            | IntentOrderState::Submitted { deadline } => *deadline > now_secs,
        });
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::base_addresses::{UNISWAPX_PRIORITY_ORDER_REACTOR, USDC, WETH};
    use crate::intent::types::{OrderInfo, PriorityInput, PriorityOrder, PriorityOutput};
    use alloy::primitives::{address, Bytes, U256};
    use alloy::sol_types::SolValue;

    fn make_encoded_order(token_in: Address, token_out: Address, deadline: u64) -> String {
        let swapper = address!("2222222222222222222222222222222222222222");
        let order = PriorityOrder {
            info: OrderInfo {
                reactor: UNISWAPX_PRIORITY_ORDER_REACTOR,
                swapper,
                nonce: U256::from(1u64),
                deadline: U256::from(deadline),
                additionalValidationContract: Address::ZERO,
                additionalValidationData: Bytes::new(),
            },
            cosigner: Address::ZERO,
            auctionStartBlock: U256::from(100u64),
            baselinePriorityFeeWei: U256::ZERO,
            input: PriorityInput {
                token: token_in,
                amount: U256::from(1_000_000_000_000_000_000u128),
                mpsPerPriorityFeeWei: U256::ZERO,
            },
            outputs: vec![PriorityOutput {
                token: token_out,
                amount: U256::from(3_000_000_000u128),
                mpsPerPriorityFeeWei: U256::ZERO,
                recipient: swapper,
            }],
            cosignerData: Bytes::new(),
            cosignature: Bytes::new(),
        };
        format!("0x{}", alloy::hex::encode(order.abi_encode()))
    }

    #[test]
    fn test_parse_and_filter_orders_respects_whitelist_and_deadline() {
        let unknown_token = address!("9999999999999999999999999999999999999999");
        let now = 1_800_000_000u64;

        let valid_enc = make_encoded_order(WETH, USDC, now + 600);
        let expired_enc = make_encoded_order(WETH, USDC, now - 10);
        let untrusted_enc = make_encoded_order(WETH, unknown_token, now + 600);

        let payload = serde_json::json!({
            "orders": [
                {
                    "orderHash": "0x01",
                    "orderStatus": "open",
                    "chainId": 8453,
                    "encodedOrder": valid_enc,
                    "signature": "0x11",
                    "orderType": "Priority"
                },
                {
                    "orderHash": "0x02",
                    "orderStatus": "open",
                    "chainId": 8453,
                    "encodedOrder": expired_enc,
                    "signature": "0x22",
                    "orderType": "Priority"
                },
                {
                    "orderHash": "0x03",
                    "orderStatus": "open",
                    "chainId": 8453,
                    "encodedOrder": untrusted_enc,
                    "signature": "0x33",
                    "orderType": "Priority"
                }
            ]
        });

        let mut allowed = HashSet::new();
        allowed.insert(WETH);
        allowed.insert(USDC);

        let filtered =
            parse_and_filter_orders(payload.to_string().as_bytes(), &allowed, now).unwrap();
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].order_hash, "0x01");
    }

    #[test]
    fn test_intent_order_cache_respects_start_block_cooldown_and_submission() {
        let mut cache = IntentOrderCache::new(Duration::from_secs(2));
        let t0 = Instant::now();
        let now_secs = 1_800_000_000u64;
        let deadline = now_secs + 60;

        // 1. 距离起拍块高还有 >= 2 个块（current=98 < start-1=99）：暂不评估且不污染缓存
        assert_eq!(
            cache.should_evaluate("0xord1", 100, 98, deadline, now_secs, t0),
            (false, false)
        );
        assert!(cache.is_empty());

        // 2. 起拍前一块（current=99, Sequencer 正在打包 block 100）：提前允许首次评估抢占起拍块
        assert_eq!(
            cache.should_evaluate("0xord1", 100, 99, deadline, now_secs, t0),
            (true, true)
        );
        cache.mark_evaluated("0xord1".to_string(), deadline, 99, t0);

        // 3. 同一块 99 冷却期内不重复评估
        assert_eq!(
            cache.should_evaluate(
                "0xord1",
                100,
                99,
                deadline,
                now_secs,
                t0 + Duration::from_millis(500)
            ),
            (false, false)
        );

        // 4. 跨入起拍块 100：即使仍在 2s 冷却期内，也立即允许重评（防止预评受限后被冷却卡死）
        assert_eq!(
            cache.should_evaluate(
                "0xord1",
                100,
                100,
                deadline,
                now_secs + 1,
                t0 + Duration::from_millis(600)
            ),
            (true, false)
        );
        cache.mark_evaluated(
            "0xord1".to_string(),
            deadline,
            100,
            t0 + Duration::from_millis(600),
        );

        // 5. 起拍后正常冷却期内不重复评估
        assert_eq!(
            cache.should_evaluate(
                "0xord1",
                100,
                101,
                deadline,
                now_secs + 1,
                t0 + Duration::from_secs(1)
            ),
            (false, false)
        );

        // 6. 超过冷却期（2s）：允许随新池价重评（is_first_time = false）
        assert_eq!(
            cache.should_evaluate(
                "0xord1",
                100,
                102,
                deadline,
                now_secs + 3,
                t0 + Duration::from_secs(3)
            ),
            (true, false)
        );

        // 7. 提交后锁定防重复吃单
        cache.mark_submitted("0xord1".to_string(), deadline);
        assert_eq!(
            cache.should_evaluate(
                "0xord1",
                100,
                105,
                deadline,
                now_secs + 10,
                t0 + Duration::from_secs(10)
            ),
            (false, false)
        );

        // 8. 过期后自动清理
        cache.prune_expired(deadline + 1);
        assert!(cache.is_empty());
    }

    #[tokio::test]
    #[ignore]
    async fn test_live_uniswapx_api_smoke() {
        let mut allowed = HashSet::new();
        allowed.insert(WETH);
        allowed.insert(USDC);
        let client = UniswapXClient::new(
            "https://api.uniswap.org/v2/orders".to_string(),
            8453,
            allowed,
        )
        .unwrap();
        let orders = client.fetch_open_orders().await.unwrap();
        println!("Live UniswapX Base orders fetched: {}", orders.len());
    }
}
