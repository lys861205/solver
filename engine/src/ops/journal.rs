use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use alloy::primitives::U256;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc;
use tracing::{info, warn};

/// 单条持久化交易/套利复盘日志（JSONL 格式，一行一条，便于事后 SQL/DuckDB/Python 分析）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JournalRecord {
    pub timestamp_utc: u64,
    pub event_type: String,
    pub kind: String,
    pub tx_hash: Option<String>,
    pub nonce: Option<u64>,
    pub block_number: Option<u64>,
    pub realized_profit_wei: String,
    pub l2_gas_wei: String,
    pub l1_fee_wei: String,
    pub total_gas_wei: String,
    pub elapsed_ms: u64,
    pub note: String,
}

impl JournalRecord {
    pub fn now_unix_secs() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    }
}

/// 异步非阻塞 JSONL 持久化账本（独立后台写盘，零阻塞主事件循环）
#[derive(Clone)]
pub struct TradeJournal {
    tx: Option<mpsc::Sender<JournalRecord>>,
}

impl TradeJournal {
    pub fn disabled() -> Self {
        Self { tx: None }
    }

    /// 启动后台 JSONL 落盘协程（自动创建父目录）
    pub fn spawn(path: impl AsRef<Path>) -> Self {
        let path_buf: PathBuf = path.as_ref().to_path_buf();
        let (tx, mut rx) = mpsc::channel::<JournalRecord>(256);

        info!(path = %path_buf.display(), "TradeJournal JSONL persistence enabled");

        tokio::spawn(async move {
            if let Some(parent) = path_buf.parent() {
                if !parent.as_os_str().is_empty() {
                    if let Err(e) = tokio::fs::create_dir_all(parent).await {
                        warn!(error = %e, path = %parent.display(), "Failed to create journal directory");
                        return;
                    }
                }
            }

            let mut file = match tokio::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path_buf)
                .await
            {
                Ok(f) => f,
                Err(e) => {
                    warn!(error = %e, path = %path_buf.display(), "Failed to open trade journal file");
                    return;
                }
            };

            while let Some(rec) = rx.recv().await {
                if let Ok(mut line) = serde_json::to_string(&rec) {
                    line.push('\n');
                    if let Err(e) = file.write_all(line.as_bytes()).await {
                        warn!(error = %e, "Failed writing to trade journal");
                    } else {
                        let _ = file.flush().await;
                    }
                }
            }
        });

        Self { tx: Some(tx) }
    }

    pub fn record(&self, rec: JournalRecord) {
        if let Some(ref tx) = self.tx {
            let _ = tx.try_send(rec);
        }
    }
}

/// 启动时回放 JSONL 账本，汇总指定 UTC 自然日（`utc_day_index = unix_secs / 86400`）已落盘的实盘盈亏与 Gas 支出，
/// 返回 `(total_realized_profit_wei, total_gas_spent_wei, matched_records)` 供 `RiskGuard` 恢复日内止损水位。
pub fn load_today_daily_pnl(path: impl AsRef<Path>, utc_day_index: u64) -> (U256, U256, usize) {
    let Ok(file) = File::open(path.as_ref()) else {
        return (U256::ZERO, U256::ZERO, 0);
    };
    let reader = BufReader::new(file);
    let mut realized = U256::ZERO;
    let mut gas_spent = U256::ZERO;
    let mut matched = 0usize;

    for line in reader.lines().map_while(Result::ok) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(rec) = serde_json::from_str::<JournalRecord>(trimmed) else {
            continue;
        };
        if rec.timestamp_utc / 86_400 != utc_day_index {
            continue;
        }
        if rec.event_type != "TX_CONFIRMED"
            && rec.event_type != "TX_REVERTED"
            && rec.event_type != "TX_CANCELLED"
        {
            continue;
        }
        let p = U256::from_str_radix(rec.realized_profit_wei.trim(), 10).unwrap_or(U256::ZERO);
        let g = U256::from_str_radix(rec.total_gas_wei.trim(), 10).unwrap_or(U256::ZERO);
        realized = realized.saturating_add(p);
        gas_spent = gas_spent.saturating_add(g);
        matched += 1;
    }

    (realized, gas_spent, matched)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_trade_journal_writes_valid_jsonl() {
        let tmp = std::env::temp_dir().join(format!(
            "dex_arb_journal_test_{}.jsonl",
            JournalRecord::now_unix_secs()
        ));
        let _ = tokio::fs::remove_file(&tmp).await;

        let journal = TradeJournal::spawn(&tmp);
        journal.record(JournalRecord {
            timestamp_utc: 1_800_000_000,
            event_type: "TX_CONFIRMED".to_string(),
            kind: "DEX_ARB".to_string(),
            tx_hash: Some("0xabc".to_string()),
            nonce: Some(7),
            block_number: Some(12345),
            realized_profit_wei: "1000000000000000".to_string(),
            l2_gas_wei: "50000000000000".to_string(),
            l1_fee_wei: "5000000000000".to_string(),
            total_gas_wei: "55000000000000".to_string(),
            elapsed_ms: 420,
            note: "test".to_string(),
        });
        drop(journal);

        // 等待后台写盘任务完成
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        let content = tokio::fs::read_to_string(&tmp).await.unwrap();
        let line = content.lines().next().expect("expected 1 jsonl line");
        let parsed: serde_json::Value = serde_json::from_str(line).unwrap();
        assert_eq!(parsed["event_type"], "TX_CONFIRMED");
        assert_eq!(parsed["nonce"], 7);
        let _ = tokio::fs::remove_file(&tmp).await;
    }

    #[test]
    fn test_load_today_daily_pnl_recovers_only_matching_utc_day() {
        let tmp = std::env::temp_dir().join(format!(
            "dex_arb_journal_recover_{}.jsonl",
            JournalRecord::now_unix_secs()
        ));
        let day = 20_500u64;
        let ts_today = day * 86_400 + 3600;
        let ts_yesterday = (day - 1) * 86_400 + 3600;

        let recs = [
            // 昨日记录应被忽略
            serde_json::to_string(&JournalRecord {
                timestamp_utc: ts_yesterday,
                event_type: "TX_REVERTED".to_string(),
                kind: "DEX_ARB".to_string(),
                tx_hash: Some("0xold".to_string()),
                nonce: Some(1),
                block_number: Some(100),
                realized_profit_wei: "0".to_string(),
                l2_gas_wei: "9000000000000000".to_string(),
                l1_fee_wei: "0".to_string(),
                total_gas_wei: "9000000000000000".to_string(),
                elapsed_ms: 100,
                note: "old".to_string(),
            })
            .unwrap(),
            // 当日成功单：赚 500，烧 Gas 100
            serde_json::to_string(&JournalRecord {
                timestamp_utc: ts_today,
                event_type: "TX_CONFIRMED".to_string(),
                kind: "DEX_ARB".to_string(),
                tx_hash: Some("0xok".to_string()),
                nonce: Some(2),
                block_number: Some(200),
                realized_profit_wei: "500".to_string(),
                l2_gas_wei: "80".to_string(),
                l1_fee_wei: "20".to_string(),
                total_gas_wei: "100".to_string(),
                elapsed_ms: 200,
                note: "onchain_event".to_string(),
            })
            .unwrap(),
            // 当日 Revert 单：赚 0，烧 Gas 900
            serde_json::to_string(&JournalRecord {
                timestamp_utc: ts_today + 60,
                event_type: "TX_REVERTED".to_string(),
                kind: "DEX_ARB".to_string(),
                tx_hash: Some("0xrev".to_string()),
                nonce: Some(3),
                block_number: Some(201),
                realized_profit_wei: "0".to_string(),
                l2_gas_wei: "800".to_string(),
                l1_fee_wei: "100".to_string(),
                total_gas_wei: "900".to_string(),
                elapsed_ms: 250,
                note: "competitive:InsufficientProfit".to_string(),
            })
            .unwrap(),
            // 损坏行应安全跳过
            "{broken_json".to_string(),
        ];
        std::fs::write(&tmp, recs.join("\n")).unwrap();

        let (profit, gas, count) = load_today_daily_pnl(&tmp, day);
        assert_eq!(count, 2);
        assert_eq!(profit, U256::from(500u64));
        assert_eq!(gas, U256::from(1000u64));

        let _ = std::fs::remove_file(&tmp);
    }
}
