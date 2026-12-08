use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use alloy::primitives::U256;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tracing::{info, warn};

/// 精确 256-bit wei 指标容器（避免 `AtomicU64` 在 18.44 ETH 处溢出截断）
#[derive(Debug, Default)]
pub struct U256Metric(Mutex<U256>);

impl U256Metric {
    pub fn new(initial: U256) -> Self {
        Self(Mutex::new(initial))
    }

    pub fn add_saturating(&self, delta: U256) {
        if let Ok(mut guard) = self.0.lock() {
            *guard = guard.saturating_add(delta);
        }
    }

    pub fn store(&self, val: U256) {
        if let Ok(mut guard) = self.0.lock() {
            *guard = val;
        }
    }

    pub fn load(&self) -> U256 {
        self.0.lock().map(|g| *g).unwrap_or(U256::ZERO)
    }
}

/// 零外部依赖的内置 Prometheus 指标注册表（低频 wei 账本采用 U256 防溢出，高频计数采用无锁 Atomic）
pub struct SolverMetrics {
    started_at: Instant,
    pub events_processed: AtomicU64,
    pub tx_confirmed: AtomicU64,
    pub tx_reverted: AtomicU64,
    pub tx_reverted_competitive: AtomicU64,
    pub tx_cancelled: AtomicU64,
    pub realized_profit_wei: U256Metric,
    pub l2_gas_spent_wei: U256Metric,
    pub l1_fee_spent_wei: U256Metric,
    pub wallet_eth_wei: U256Metric,
    pub latest_block: AtomicU64,
    pub base_fee_wei: AtomicU64,
    pub l1_data_fee_wei: AtomicU64,
    pub circuit_breaker_trips: AtomicU64,
    pub pool_blacklists: AtomicU64,
    pub daily_loss_trips: AtomicU64,
    pub reorgs_detected: AtomicU64,
}

impl Default for SolverMetrics {
    fn default() -> Self {
        Self::new()
    }
}

impl SolverMetrics {
    pub fn new() -> Self {
        Self {
            started_at: Instant::now(),
            events_processed: AtomicU64::new(0),
            tx_confirmed: AtomicU64::new(0),
            tx_reverted: AtomicU64::new(0),
            tx_reverted_competitive: AtomicU64::new(0),
            tx_cancelled: AtomicU64::new(0),
            realized_profit_wei: U256Metric::new(U256::ZERO),
            l2_gas_spent_wei: U256Metric::new(U256::ZERO),
            l1_fee_spent_wei: U256Metric::new(U256::ZERO),
            wallet_eth_wei: U256Metric::new(U256::ZERO),
            latest_block: AtomicU64::new(0),
            base_fee_wei: AtomicU64::new(0),
            l1_data_fee_wei: AtomicU64::new(0),
            circuit_breaker_trips: AtomicU64::new(0),
            pool_blacklists: AtomicU64::new(0),
            daily_loss_trips: AtomicU64::new(0),
            reorgs_detected: AtomicU64::new(0),
        }
    }

    pub fn add_u256_saturating(target: &U256Metric, delta: U256) {
        target.add_saturating(delta);
    }

    pub fn set_wallet_eth(&self, bal: U256) {
        self.wallet_eth_wei.store(bal);
    }

    /// 渲染标准 Prometheus 文本暴露格式
    pub fn render_prometheus(&self) -> String {
        let uptime = self.started_at.elapsed().as_secs();
        let realized = self.realized_profit_wei.load();
        let l2_gas = self.l2_gas_spent_wei.load();
        let l1_fee = self.l1_fee_spent_wei.load();
        let total_gas = l2_gas.saturating_add(l1_fee);
        let net_pnl_str = if realized >= total_gas {
            (realized - total_gas).to_string()
        } else {
            format!("-{}", total_gas - realized)
        };

        format!(
            concat!(
                "# TYPE solver_uptime_seconds gauge\n",
                "solver_uptime_seconds {}\n",
                "# TYPE solver_events_processed_total counter\n",
                "solver_events_processed_total {}\n",
                "# TYPE solver_tx_confirmed_total counter\n",
                "solver_tx_confirmed_total {}\n",
                "# TYPE solver_tx_reverted_total counter\n",
                "solver_tx_reverted_total {}\n",
                "# TYPE solver_tx_reverted_competitive_total counter\n",
                "solver_tx_reverted_competitive_total {}\n",
                "# TYPE solver_tx_cancelled_total counter\n",
                "solver_tx_cancelled_total {}\n",
                "# TYPE solver_realized_profit_wei counter\n",
                "solver_realized_profit_wei {}\n",
                "# TYPE solver_l2_gas_spent_wei counter\n",
                "solver_l2_gas_spent_wei {}\n",
                "# TYPE solver_l1_fee_spent_wei counter\n",
                "solver_l1_fee_spent_wei {}\n",
                "# TYPE solver_net_pnl_wei gauge\n",
                "solver_net_pnl_wei {}\n",
                "# TYPE solver_wallet_eth_wei gauge\n",
                "solver_wallet_eth_wei {}\n",
                "# TYPE solver_latest_block gauge\n",
                "solver_latest_block {}\n",
                "# TYPE solver_base_fee_wei gauge\n",
                "solver_base_fee_wei {}\n",
                "# TYPE solver_l1_data_fee_wei gauge\n",
                "solver_l1_data_fee_wei {}\n",
                "# TYPE solver_circuit_breaker_trips_total counter\n",
                "solver_circuit_breaker_trips_total {}\n",
                "# TYPE solver_pool_blacklists_total counter\n",
                "solver_pool_blacklists_total {}\n",
                "# TYPE solver_daily_loss_trips_total counter\n",
                "solver_daily_loss_trips_total {}\n",
                "# TYPE solver_reorgs_detected_total counter\n",
                "solver_reorgs_detected_total {}\n",
            ),
            uptime,
            self.events_processed.load(Ordering::Relaxed),
            self.tx_confirmed.load(Ordering::Relaxed),
            self.tx_reverted.load(Ordering::Relaxed),
            self.tx_reverted_competitive.load(Ordering::Relaxed),
            self.tx_cancelled.load(Ordering::Relaxed),
            realized,
            l2_gas,
            l1_fee,
            net_pnl_str,
            self.wallet_eth_wei.load(),
            self.latest_block.load(Ordering::Relaxed),
            self.base_fee_wei.load(Ordering::Relaxed),
            self.l1_data_fee_wei.load(Ordering::Relaxed),
            self.circuit_breaker_trips.load(Ordering::Relaxed),
            self.pool_blacklists.load(Ordering::Relaxed),
            self.daily_loss_trips.load(Ordering::Relaxed),
            self.reorgs_detected.load(Ordering::Relaxed),
        )
    }
}

/// 启动极简 HTTP 监控服务：支持 `/metrics`（Prometheus）与 `/healthz`（探活）
pub fn spawn_metrics_server(bind_addr: String, metrics: Arc<SolverMetrics>) {
    tokio::spawn(async move {
        let listener = match TcpListener::bind(&bind_addr).await {
            Ok(l) => l,
            Err(e) => {
                warn!(addr = %bind_addr, error = %e, "Failed to bind Prometheus metrics server");
                return;
            }
        };
        info!(addr = %bind_addr, "Prometheus /metrics & /healthz server listening");

        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                continue;
            };
            let m = Arc::clone(&metrics);
            tokio::spawn(async move {
                let mut buf = [0u8; 512];
                let Ok(Ok(n)) =
                    tokio::time::timeout(Duration::from_secs(2), stream.read(&mut buf)).await
                else {
                    return;
                };
                let req = String::from_utf8_lossy(&buf[..n]);
                let (status, content_type, body) = if req.starts_with("GET /healthz") {
                    ("200 OK", "text/plain; charset=utf-8", "ok\n".to_string())
                } else if req.starts_with("GET /metrics") {
                    (
                        "200 OK",
                        "text/plain; version=0.0.4; charset=utf-8",
                        m.render_prometheus(),
                    )
                } else {
                    ("404 Not Found", "text/plain", "not found\n".to_string())
                };

                let resp = format!(
                    "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    status,
                    content_type,
                    body.len(),
                    body
                );
                let _ =
                    tokio::time::timeout(Duration::from_secs(2), stream.write_all(resp.as_bytes()))
                        .await;
            });
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_prometheus_metrics_rendering() {
        let m = SolverMetrics::new();
        m.tx_confirmed.fetch_add(3, Ordering::Relaxed);
        SolverMetrics::add_u256_saturating(&m.realized_profit_wei, U256::from(5_000_000u64));
        SolverMetrics::add_u256_saturating(&m.l2_gas_spent_wei, U256::from(1_000_000u64));
        SolverMetrics::add_u256_saturating(&m.l1_fee_spent_wei, U256::from(200_000u64));

        let text = m.render_prometheus();
        assert!(text.contains("solver_tx_confirmed_total 3\n"));
        assert!(text.contains("solver_net_pnl_wei 3800000\n"));
    }

    #[test]
    fn test_u256_metrics_do_not_overflow_above_u64_max() {
        let m = SolverMetrics::new();
        // 25 ETH > u64::MAX (~18.44 ETH)
        let twenty_five_eth = U256::from(25_000_000_000_000_000_000u128);
        let one_eth = U256::from(1_000_000_000_000_000_000u128);
        SolverMetrics::add_u256_saturating(&m.realized_profit_wei, twenty_five_eth);
        SolverMetrics::add_u256_saturating(&m.l2_gas_spent_wei, one_eth);
        m.set_wallet_eth(twenty_five_eth);

        let text = m.render_prometheus();
        assert!(text.contains("solver_realized_profit_wei 25000000000000000000\n"));
        assert!(text.contains("solver_net_pnl_wei 24000000000000000000\n"));
        assert!(text.contains("solver_wallet_eth_wei 25000000000000000000\n"));
    }
}
