use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};
use std::time::{Duration, Instant};

use tokio::sync::mpsc;
use tracing::{debug, info, warn};

/// 告警级别
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlertLevel {
    Info,
    Warn,
    Critical,
}

impl AlertLevel {
    fn tag(&self) -> &'static str {
        match self {
            AlertLevel::Info => "[INFO]",
            AlertLevel::Warn => "[WARN]",
            AlertLevel::Critical => "[CRITICAL]",
        }
    }
}

#[derive(Debug, Clone)]
struct AlertEvent {
    dedup_key: String,
    level: AlertLevel,
    title: String,
    body: String,
}

/// 异步非阻塞外部告警客户端（支持 Telegram Bot 与通用 Webhook，内置按 Key 去重限流）
#[derive(Clone)]
pub struct AlertClient {
    tx: Option<mpsc::Sender<AlertEvent>>,
}

impl AlertClient {
    /// 创建一个空操作（未启用）的告警客户端
    pub fn disabled() -> Self {
        Self { tx: None }
    }

    /// 根据环境变量配置初始化后台告警发送协程（若均未配置则静默禁用）
    pub fn spawn(
        telegram_bot_token: Option<String>,
        telegram_chat_id: Option<String>,
        webhook_url: Option<String>,
        dedup_cooldown: Duration,
    ) -> Self {
        let tg = match (telegram_bot_token, telegram_chat_id) {
            (Some(tok), Some(chat)) if !tok.is_empty() && !chat.is_empty() => Some((tok, chat)),
            _ => None,
        };
        let webhook = webhook_url.filter(|u| !u.is_empty());

        if tg.is_none() && webhook.is_none() {
            return Self::disabled();
        }

        let http = reqwest::Client::builder()
            .http1_only()
            .tls_version_max(reqwest::tls::Version::TLS_1_2)
            .local_address(IpAddr::V4(Ipv4Addr::UNSPECIFIED))
            .timeout(Duration::from_secs(8))
            .no_proxy()
            .build()
            .unwrap_or_default();

        let (tx, mut rx) = mpsc::channel::<AlertEvent>(64);
        info!(
            telegram = tg.is_some(),
            webhook = webhook.is_some(),
            cooldown_secs = dedup_cooldown.as_secs(),
            "External AlertClient enabled"
        );

        tokio::spawn(async move {
            let mut last_sent: HashMap<String, Instant> = HashMap::new();
            while let Some(ev) = rx.recv().await {
                let now = Instant::now();
                if let Some(&prev) = last_sent.get(&ev.dedup_key) {
                    if now.duration_since(prev) < dedup_cooldown && ev.level != AlertLevel::Critical
                    {
                        debug!(key = %ev.dedup_key, "Alert suppressed by dedup cooldown");
                        continue;
                    }
                }
                last_sent.insert(ev.dedup_key.clone(), now);

                let text = format!("{} {}\n{}", ev.level.tag(), ev.title, ev.body);

                if let Some((ref tok, ref chat_id)) = tg {
                    let url = format!("https://api.telegram.org/bot{}/sendMessage", tok);
                    let payload = serde_json::json!({
                        "chat_id": chat_id,
                        "text": text,
                    });
                    if let Err(e) = http.post(&url).json(&payload).send().await {
                        warn!(error = %e, "Failed to send Telegram alert");
                    }
                }

                if let Some(ref url) = webhook {
                    let payload = serde_json::json!({
                        "level": ev.level.tag(),
                        "title": ev.title,
                        "text": text,
                    });
                    if let Err(e) = http.post(url).json(&payload).send().await {
                        warn!(error = %e, "Failed to send Webhook alert");
                    }
                }
            }
        });

        Self { tx: Some(tx) }
    }

    /// 非阻塞入队发送告警（永不阻塞热路径）
    pub fn notify(
        &self,
        dedup_key: impl Into<String>,
        level: AlertLevel,
        title: impl Into<String>,
        body: impl Into<String>,
    ) {
        if let Some(ref tx) = self.tx {
            let _ = tx.try_send(AlertEvent {
                dedup_key: dedup_key.into(),
                level,
                title: title.into(),
                body: body.into(),
            });
        }
    }
}
