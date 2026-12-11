use alloy::consensus::{SignableTransaction, TxEip1559, TxEnvelope};
use alloy::eips::eip2718::Encodable2718;
use alloy::primitives::{Address, TxKind, U256};
use alloy::providers::Provider;
use alloy::rpc::types::TransactionRequest;
use alloy::signers::local::PrivateKeySigner;
use alloy::signers::SignerSync;
use alloy::sol;
use alloy::sol_types::SolCall;
use std::net::{IpAddr, Ipv4Addr};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::RwLock;
use tracing::{info, warn};

use crate::config::{base_addresses, AppConfig};
use crate::rpc::store::PoolStore;
use crate::strategy::optimizer::format_eth;

sol! {
    #[sol(rpc)]
    interface IERC20Read {
        function balanceOf(address account) external view returns (uint256);
    }

    #[sol(rpc)]
    interface IExecutorRead {
        function owner() external view returns (address);
        function operator() external view returns (address);
        function profitRecipient() external view returns (address);
        function gasRefillTarget() external view returns (uint96);
        function refillOperatorGas() external returns (uint256 refilled);
    }
}

/// 清算引擎 C 实时快照（供 Telegram `/liq` 指令零延迟读取）
#[derive(Debug, Clone, Default)]
pub struct LiqStatusSnapshot {
    pub enabled: bool,
    pub shadow_mode: bool,
    pub head_block: u64,
    pub morpho_markets: usize,
    pub morpho_positions: usize,
    pub morpho_liq: usize,
    pub aave_positions: usize,
    pub aave_critical: usize,
    pub aave_liq: usize,
    pub min_hf_str: String,
}

/// Telegram 双向交互 Bot 上下文（严格校验 chat_id 白名单，仅允许只读查询 + Operator 级安全操作）
pub struct TgBotContext<P> {
    pub provider: P,
    pub config: AppConfig,
    pub pool_store: Arc<RwLock<PoolStore>>,
    pub latest_block: Arc<AtomicU64>,
    pub paused: Arc<AtomicBool>,
    pub liq_snapshot: Arc<RwLock<LiqStatusSnapshot>>,
}

/// 启动 Telegram 双向指令监听协程（若未配置 TOKEN 或 CHAT_ID 则静默退出）
pub fn spawn_tg_command_bot<P>(ctx: TgBotContext<P>)
where
    P: Provider + Clone + Send + Sync + 'static,
{
    let (Some(token), Some(chat_id)) = (
        ctx.config.telegram_bot_token.clone(),
        ctx.config.telegram_chat_id.clone(),
    ) else {
        return;
    };
    if token.is_empty() || chat_id.is_empty() {
        return;
    }

    tokio::spawn(async move {
        let http = reqwest::Client::builder()
            .http1_only()
            .tls_version_max(reqwest::tls::Version::TLS_1_2)
            .local_address(IpAddr::V4(Ipv4Addr::UNSPECIFIED))
            .timeout(Duration::from_secs(35))
            .build()
            .unwrap_or_default();

        // 1. 注册 Telegram 聊天输入框左侧斜杠菜单
        register_bot_commands(&http, &token).await;

        // 2. 启动时丢弃历史堆积消息，防止重启误重放旧的 /pause 或 /refill 指令
        let mut offset: i64 = drain_stale_updates(&http, &token).await;
        info!(
            chat_id = %chat_id,
            initial_offset = offset,
            "Telegram interactive command bot started (/help /status /balance /liq /refill /pause /resume)"
        );

        // 3. 长轮询接收指令
        loop {
            let url = format!(
                "https://api.telegram.org/bot{}/getUpdates?timeout=25&offset={}",
                token, offset
            );
            let resp = match http.get(&url).send().await {
                Ok(r) => r,
                Err(e) => {
                    warn!(error = %e, "Telegram getUpdates failed; retrying in 5s");
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    continue;
                }
            };
            let Ok(text) = resp.text().await else {
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            };
            let Ok(body) = serde_json::from_str::<serde_json::Value>(&text) else {
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            };
            let Some(updates) = body.get("result").and_then(|v| v.as_array()) else {
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            };

            for upd in updates {
                if let Some(uid) = upd.get("update_id").and_then(|v| v.as_i64()) {
                    offset = offset.max(uid + 1);
                }
                let Some(msg) = upd.get("message") else {
                    continue;
                };
                let Some(incoming_chat) = msg.pointer("/chat/id").and_then(|v| v.as_i64()) else {
                    continue;
                };
                // 严格鉴权：仅响应白名单 TELEGRAM_CHAT_ID 发出的指令
                if incoming_chat.to_string() != chat_id {
                    warn!(
                        unauthorized_chat = incoming_chat,
                        "Ignored Telegram command from unauthorized chat"
                    );
                    continue;
                }
                let Some(raw_text) = msg.get("text").and_then(|v| v.as_str()) else {
                    continue;
                };
                let cmd = raw_text
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .split('@')
                    .next()
                    .unwrap_or("")
                    .to_lowercase();

                if !cmd.starts_with('/') {
                    continue;
                }

                let reply_html = handle_command(&ctx, &cmd).await;
                send_tg_html(&http, &token, &chat_id, &reply_html).await;
            }
        }
    });
}

async fn handle_command<P: Provider + Clone>(ctx: &TgBotContext<P>, cmd: &str) -> String {
    match cmd {
        "/help" | "/start" => [
            "🤖 <b>Base Solver 控制台指令</b>",
            "━━━━━━━━━━━━━━━━━━",
            "▸ <code>/status</code> — 引擎状态与合约权限配置",
            "▸ <code>/balance</code> — 合约沉淀利润与热钱包 Gas 余额",
            "▸ <code>/liq</code> — 清算引擎 C 实时监控概览",
            "▸ <code>/refill</code> — 触发热钱包 Gas 自补充（Operator）",
            "▸ <code>/pause</code> — 紧急暂停所有实盘发单",
            "▸ <code>/resume</code> — 恢复实盘发单",
            "",
            "🔒 <i>高危 onlyOwner 操作（提币/换 Owner）仍保留在本地 owner-panel.html 由冷钱包签名。</i>",
        ]
        .join("\n"),

        "/pause" => {
            ctx.paused.store(true, Ordering::Relaxed);
            [
                "⏸ <b>已开启远程急停（PAUSED）</b>",
                "━━━━━━━━━━━━━━━━━━",
                "▸ 所有引擎新实盘发单已暂停（影子监控继续运行）",
                "▸ 发送 <code>/resume</code> 可随时恢复",
            ]
            .join("\n")
        }

        "/resume" => {
            ctx.paused.store(false, Ordering::Relaxed);
            [
                "▶️ <b>已恢复运行（RESUMED）</b>",
                "━━━━━━━━━━━━━━━━━━",
                "▸ 引擎已解除暂停，恢复正常发单逻辑",
            ]
            .join("\n")
        }

        "/status" => build_status_reply(ctx).await,
        "/balance" => build_balance_reply(ctx).await,
        "/liq" => build_liq_reply(ctx).await,
        "/refill" => handle_refill_command(ctx).await,

        _ => format!(
            "❓ 未知指令 <code>{}</code>\n发送 <code>/help</code> 查看可用命令。",
            escape_html(cmd)
        ),
    }
}

async fn build_status_reply<P: Provider + Clone>(ctx: &TgBotContext<P>) -> String {
    let is_paused = ctx.paused.load(Ordering::Relaxed);
    let blk = ctx.latest_block.load(Ordering::Relaxed);
    let pool_count = ctx.pool_store.read().await.len();

    let mut lines = vec![
        "📊 <b>Base Solver 运行状态</b>".to_string(),
        "━━━━━━━━━━━━━━━━━━".to_string(),
        format!(
            "▸ <b>发单开关</b>: <code>{}</code>",
            if is_paused { "⏸ 已暂停" } else { "▶️ 运行中" }
        ),
        format!(
            "▸ <b>主引擎模式</b>: <code>{}</code>",
            if ctx.config.shadow_mode { "SHADOW" } else { "LIVE" }
        ),
        format!(
            "▸ <b>清算引擎</b>: <code>{}</code>",
            if !ctx.config.enable_liquidations {
                "DISABLED"
            } else if ctx.config.liq_shadow_mode {
                "SHADOW"
            } else {
                "LIVE"
            }
        ),
        format!("▸ <b>最新区块</b>: <code>{}</code>", blk),
        format!("▸ <b>本地 DEX 池数</b>: <code>{}</code>", pool_count),
    ];

    if let Some(arb_addr) = ctx.config.executor_address {
        let exec = IExecutorRead::new(arb_addr, ctx.provider.clone());
        let owner = exec
            .owner()
            .call()
            .await
            .map(|a| short_addr(a))
            .unwrap_or_else(|_| "读取失败".into());
        let op = exec
            .operator()
            .call()
            .await
            .map(|a| short_addr(a))
            .unwrap_or_else(|_| "读取失败".into());
        let recip = exec
            .profitRecipient()
            .call()
            .await
            .map(|a| {
                if a == Address::ZERO {
                    "留存合约".into()
                } else {
                    short_addr(a)
                }
            })
            .unwrap_or_else(|_| "读取失败".into());
        lines.push("".to_string());
        lines.push(format!("<b>ArbExecutor</b> (<code>{}</code>)", short_addr(arb_addr)));
        lines.push(format!("▸ <b>Owner</b>: <code>{}</code>", owner));
        lines.push(format!("▸ <b>Operator</b>: <code>{}</code>", op));
        lines.push(format!("▸ <b>利润归集</b>: <code>{}</code>", recip));
    }

    if let Some(liq_addr) = ctx.config.liq_executor_address {
        let exec = IExecutorRead::new(liq_addr, ctx.provider.clone());
        let owner = exec
            .owner()
            .call()
            .await
            .map(|a| short_addr(a))
            .unwrap_or_else(|_| "读取失败".into());
        let op = exec
            .operator()
            .call()
            .await
            .map(|a| short_addr(a))
            .unwrap_or_else(|_| "读取失败".into());
        lines.push("".to_string());
        lines.push(format!("<b>LiqExecutor</b> (<code>{}</code>)", short_addr(liq_addr)));
        lines.push(format!("▸ <b>Owner</b>: <code>{}</code>", owner));
        lines.push(format!("▸ <b>Operator</b>: <code>{}</code>", op));
    }

    lines.join("\n")
}

async fn build_balance_reply<P: Provider + Clone>(ctx: &TgBotContext<P>) -> String {
    let mut lines = vec![
        "💰 <b>实时链上余额</b>".to_string(),
        "━━━━━━━━━━━━━━━━━━".to_string(),
    ];

    // 热钱包 Gas 余额
    if let Some(ref pk) = ctx.config.private_key {
        let cleaned = pk.trim().trim_start_matches("0x");
        if let Ok(signer) = PrivateKeySigner::from_str(cleaned) {
            let addr = signer.address();
            let eth_bal = ctx.provider.get_balance(addr).await.unwrap_or(U256::ZERO);
            lines.push(format!(
                "▸ <b>热钱包 Gas</b> (<code>{}</code>): <code>{}</code>",
                short_addr(addr),
                format_eth(eth_bal)
            ));
        }
    }

    let weth = IERC20Read::new(base_addresses::WETH, ctx.provider.clone());
    let usdc = IERC20Read::new(base_addresses::USDC, ctx.provider.clone());

    if let Some(arb_addr) = ctx.config.executor_address {
        let eth_b = ctx.provider.get_balance(arb_addr).await.unwrap_or(U256::ZERO);
        let weth_b = weth.balanceOf(arb_addr).call().await.unwrap_or(U256::ZERO);
        let usdc_b = usdc.balanceOf(arb_addr).call().await.unwrap_or(U256::ZERO);
        lines.push("".to_string());
        lines.push(format!("<b>ArbExecutor</b> (<code>{}</code>)", short_addr(arb_addr)));
        lines.push(format!("▸ <b>WETH</b>: <code>{}</code>", format_eth(weth_b)));
        lines.push(format!("▸ <b>USDC</b>: <code>{}</code>", format_usdc(usdc_b)));
        lines.push(format!("▸ <b>ETH</b>: <code>{}</code>", format_eth(eth_b)));
    } else {
        lines.push("▸ <b>ArbExecutor</b>: <code>未配置地址</code>".to_string());
    }

    if let Some(liq_addr) = ctx.config.liq_executor_address {
        let eth_b = ctx.provider.get_balance(liq_addr).await.unwrap_or(U256::ZERO);
        let weth_b = weth.balanceOf(liq_addr).call().await.unwrap_or(U256::ZERO);
        let usdc_b = usdc.balanceOf(liq_addr).call().await.unwrap_or(U256::ZERO);
        lines.push("".to_string());
        lines.push(format!("<b>LiqExecutor</b> (<code>{}</code>)", short_addr(liq_addr)));
        lines.push(format!("▸ <b>WETH</b>: <code>{}</code>", format_eth(weth_b)));
        lines.push(format!("▸ <b>USDC</b>: <code>{}</code>", format_usdc(usdc_b)));
        lines.push(format!("▸ <b>ETH</b>: <code>{}</code>", format_eth(eth_b)));
    } else {
        lines.push("▸ <b>LiqExecutor</b>: <code>未部署/未配置</code>".to_string());
    }

    lines.join("\n")
}

async fn build_liq_reply<P: Provider + Clone>(ctx: &TgBotContext<P>) -> String {
    let snap = ctx.liq_snapshot.read().await.clone();
    if !snap.enabled {
        return "⚪ <b>清算引擎 C 未启用</b>（<code>ENABLE_LIQUIDATIONS=false</code>）".to_string();
    }
    [
        "⚡ <b>清算引擎 C 实时监控</b>".to_string(),
        "━━━━━━━━━━━━━━━━━━".to_string(),
        format!(
            "▸ <b>模式</b>: <code>{}</code>",
            if snap.shadow_mode { "SHADOW" } else { "LIVE" }
        ),
        format!("▸ <b>扫描区块</b>: <code>{}</code>", snap.head_block),
        format!(
            "▸ <b>Morpho Blue</b>: <code>{} 市场 / {} 仓位 (可清算 {})</code>",
            snap.morpho_markets, snap.morpho_positions, snap.morpho_liq
        ),
        format!(
            "▸ <b>Aave + Seamless</b>: <code>{} 活跃 / {} 高危 (可清算 {})</code>",
            snap.aave_positions, snap.aave_critical, snap.aave_liq
        ),
        format!(
            "▸ <b>全库最低健康因子</b>: <code>{}</code>",
            if snap.min_hf_str.is_empty() {
                "初始化中...".to_string()
            } else {
                snap.min_hf_str
            }
        ),
    ]
    .join("\n")
}

async fn handle_refill_command<P: Provider + Clone>(ctx: &TgBotContext<P>) -> String {
    let Some(arb_addr) = ctx.config.executor_address else {
        return "⚠️ 未配置 <code>ARB_EXECUTOR_ADDRESS</code>，无法执行补气。".to_string();
    };
    let Some(ref pk) = ctx.config.private_key else {
        return "⚠️ 未配置热钱包 <code>PRIVATE_KEY</code>，无法签名补气交易。".to_string();
    };
    let cleaned = pk.trim().trim_start_matches("0x");
    let Ok(signer) = PrivateKeySigner::from_str(cleaned) else {
        return "⚠️ <code>PRIVATE_KEY</code> 格式无效。".to_string();
    };

    let calldata = IExecutorRead::refillOperatorGasCall {}.abi_encode();
    let call_req = TransactionRequest::default()
        .from(signer.address())
        .to(arb_addr)
        .input(calldata.clone().into());

    // 先 eth_call 预检，未达补气水位或在冷却期内直接优雅返回，0 Gas 浪费
    let sim_res = match ctx.provider.call(call_req).await {
        Ok(b) => b,
        Err(e) => {
            return format!(
                "ℹ️ <b>当前无需补气或条件未满足</b>\n━━━━━━━━━━━━━━━━━━\n▸ <b>链上预检返回</b>: <code>{}</code>",
                escape_html(&e.to_string())
            );
        }
    };
    let refilled_est = if sim_res.len() >= 32 {
        U256::from_be_slice(&sim_res[sim_res.len() - 32..])
    } else {
        U256::ZERO
    };

    let Ok(nonce) = ctx.provider.get_transaction_count(signer.address()).await else {
        return "⚠️ 获取热钱包 Nonce 失败。".to_string();
    };
    let base_fee = ctx.provider.get_gas_price().await.unwrap_or(5_000_000);
    let prio = 2_000_000u128; // 0.002 gwei
    let tx = TxEip1559 {
        chain_id: ctx.config.chain_id,
        nonce,
        gas_limit: 120_000,
        max_fee_per_gas: base_fee.saturating_mul(2).saturating_add(prio),
        max_priority_fee_per_gas: prio,
        to: TxKind::Call(arb_addr),
        value: U256::ZERO,
        access_list: Default::default(),
        input: calldata.into(),
    };
    let Ok(sig) = signer.sign_hash_sync(&tx.signature_hash()) else {
        return "⚠️ 补气交易签名失败。".to_string();
    };
    let envelope = TxEnvelope::Eip1559(tx.into_signed(sig));
    let mut raw = Vec::new();
    envelope.encode_2718(&mut raw);

    match ctx.provider.send_raw_transaction(&raw).await {
        Ok(pending) => {
            let h = *pending.tx_hash();
            format!(
                "⛽ <b>热钱包 Gas 补气交易已广播</b>\n━━━━━━━━━━━━━━━━━━\n▸ <b>预计补充</b>: <code>{}</code>\n▸ <b>交易详情</b>: <a href=\"https://basescan.org/tx/{:#x}\">点击查看 ↗</a>",
                format_eth(refilled_est),
                h
            )
        }
        Err(e) => format!(
            "⚠️ <b>补气交易广播失败</b>\n▸ <code>{}</code>",
            escape_html(&e.to_string())
        ),
    }
}

async fn register_bot_commands(http: &reqwest::Client, token: &str) {
    let url = format!("https://api.telegram.org/bot{}/setMyCommands", token);
    let payload = serde_json::json!({
        "commands": [
            { "command": "status", "description": "查看引擎与合约状态" },
            { "command": "balance", "description": "查看合约利润与热钱包 Gas 余额" },
            { "command": "liq", "description": "查看清算引擎监控与最低健康因子" },
            { "command": "refill", "description": "触发热钱包 Gas 自补充" },
            { "command": "pause", "description": "紧急暂停所有实盘发单" },
            { "command": "resume", "description": "恢复实盘发单" },
            { "command": "help", "description": "查看指令说明" }
        ]
    });
    let _ = http.post(&url).json(&payload).send().await;
}

async fn drain_stale_updates(http: &reqwest::Client, token: &str) -> i64 {
    let url = format!(
        "https://api.telegram.org/bot{}/getUpdates?timeout=0&offset=-1",
        token
    );
    let Ok(resp) = http.get(&url).send().await else {
        return 0;
    };
    let Ok(text) = resp.text().await else {
        return 0;
    };
    let Ok(body) = serde_json::from_str::<serde_json::Value>(&text) else {
        return 0;
    };
    body.get("result")
        .and_then(|v| v.as_array())
        .and_then(|arr| arr.last())
        .and_then(|u| u.get("update_id"))
        .and_then(|v| v.as_i64())
        .map(|id| id + 1)
        .unwrap_or(0)
}

async fn send_tg_html(http: &reqwest::Client, token: &str, chat_id: &str, html: &str) {
    let url = format!("https://api.telegram.org/bot{}/sendMessage", token);
    let payload = serde_json::json!({
        "chat_id": chat_id,
        "text": html,
        "parse_mode": "HTML",
        "disable_web_page_preview": true,
    });
    if let Err(e) = http.post(&url).json(&payload).send().await {
        warn!(error = %e, "Failed to send Telegram command reply");
    }
}

fn short_addr(a: Address) -> String {
    let s = format!("{a:#x}");
    if s.len() >= 12 {
        format!("{}…{}", &s[..6], &s[s.len() - 4..])
    } else {
        s
    }
}

fn format_usdc(raw: U256) -> String {
    let val: u128 = raw.try_into().unwrap_or(u128::MAX);
    format!("{:.2} USDC", val as f64 / 1e6)
}

fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}
