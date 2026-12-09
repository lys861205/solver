use alloy::primitives::U256;
use tracing::{debug, info};

use crate::strategy::optimizer::{format_eth, format_token_amount, ArbOpportunity};

/// Shadow Mode（影子模式）统计追踪器：只记录和统计真实机会，0 Gas 花费
#[derive(Debug, Default)]
pub struct ShadowTracker {
    pub events_processed: u64,
    pub cycles_evaluated: u64,
    pub gross_profitable_hits: u64,
    pub net_profitable_hits: u64,
    pub verified_net_hits: u64,
    pub next_block_checked: u64,
    pub next_block_survived: u64,
    pub cumulative_est_net_profit_wei: U256,
    pub cumulative_verified_net_profit_wei: U256,
    pub cumulative_survived_net_profit_wei: U256,
    pub best_gross_profit_wei: U256,
    pub best_net_profit_wei: U256,
    pub last_est_gas_wei: U256,
    pub best_verified_net_profit_wei: U256,
    pub best_survived_net_profit_wei: U256,
    pub quoter_checks: u64,
    pub total_quoter_ms: u64,
    pub total_e2e_ms: u64,
    pub stale_events_dropped: u64,
    pub inflight_skipped: u64,
    pub tick_refreshes: u64,
}

impl ShadowTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_event(&mut self, evaluated_cycles: usize) {
        self.events_processed += 1;
        self.cycles_evaluated += evaluated_cycles as u64;

        if self.events_processed % 50 == 0 {
            let avg_quoter_ms = self
                .total_quoter_ms
                .checked_div(self.quoter_checks)
                .unwrap_or(0);
            let avg_e2e_ms = self
                .total_e2e_ms
                .checked_div(self.quoter_checks)
                .unwrap_or(0);
            let survival_rate = if self.next_block_checked > 0 {
                format!(
                    "{}/{} ({:.1}%)",
                    self.next_block_survived,
                    self.next_block_checked,
                    (self.next_block_survived as f64 / self.next_block_checked as f64) * 100.0
                )
            } else {
                "0/0".to_string()
            };

            info!(
                events = self.events_processed,
                stale_dropped = self.stale_events_dropped,
                inflight_skipped = self.inflight_skipped,
                tick_refreshes = self.tick_refreshes,
                cycles = self.cycles_evaluated,
                gross_hits = self.gross_profitable_hits,
                net_hits = self.net_profitable_hits,
                verified_hits = self.verified_net_hits,
                next_blk_survived = %survival_rate,
                best_gross = %format_eth(self.best_gross_profit_wei),
                est_gas = %format_eth(self.last_est_gas_wei),
                best_est_net = %format_eth(self.best_net_profit_wei),
                best_verified_net = %format_eth(self.best_verified_net_profit_wei),
                cumulative_verified_net = %format_eth(self.cumulative_verified_net_profit_wei),
                best_survived_net = %format_eth(self.best_survived_net_profit_wei),
                cumulative_survived_net = %format_eth(self.cumulative_survived_net_profit_wei),
                avg_quoter_ms,
                avg_e2e_ms,
                "[SHADOW SUMMARY] Periodic arbitrage telemetry"
            );
        }
    }

    pub fn record_stale_drop(&mut self) {
        self.stale_events_dropped += 1;
    }

    pub fn record_inflight_skip(&mut self) {
        self.inflight_skipped += 1;
    }

    pub fn record_tick_refresh(&mut self) {
        self.tick_refreshes += 1;
    }

    pub fn record_quoter_latency(&mut self, quoter_ms: u64, e2e_ms: u64) {
        self.quoter_checks += 1;
        self.total_quoter_ms = self.total_quoter_ms.saturating_add(quoter_ms);
        self.total_e2e_ms = self.total_e2e_ms.saturating_add(e2e_ms);
    }

    pub fn record_verified_hit(&mut self, verified_net_profit_wei: U256) {
        self.verified_net_hits += 1;
        self.cumulative_verified_net_profit_wei = self
            .cumulative_verified_net_profit_wei
            .saturating_add(verified_net_profit_wei);
        if verified_net_profit_wei > self.best_verified_net_profit_wei {
            self.best_verified_net_profit_wei = verified_net_profit_wei;
        }
    }

    pub fn record_next_block_check(&mut self, survived: bool, next_block_net_profit_wei: U256) {
        self.next_block_checked += 1;
        if survived {
            self.next_block_survived += 1;
            self.cumulative_survived_net_profit_wei = self
                .cumulative_survived_net_profit_wei
                .saturating_add(next_block_net_profit_wei);
            if next_block_net_profit_wei > self.best_survived_net_profit_wei {
                self.best_survived_net_profit_wei = next_block_net_profit_wei;
            }
        }
    }

    pub fn record_opportunity(
        &mut self,
        opp: &ArbOpportunity,
        min_profit_wei: U256,
        block_number: Option<u64>,
    ) {
        self.gross_profitable_hits += 1;
        self.last_est_gas_wei = opp.estimated_gas_cost_wei;
        if opp.gross_profit_wei > self.best_gross_profit_wei {
            self.best_gross_profit_wei = opp.gross_profit_wei;
        }
        if opp.net_profit_wei > self.best_net_profit_wei {
            self.best_net_profit_wei = opp.net_profit_wei;
        }

        let route_desc = opp
            .hops
            .iter()
            .map(|h| {
                format!(
                    "{:?}({:.2}bps@{:#x})",
                    h.protocol,
                    h.fee_pips as f64 / 100.0,
                    h.pool_address
                )
            })
            .collect::<Vec<_>>()
            .join(" -> ");

        if opp.net_profit_wei >= min_profit_wei {
            self.net_profitable_hits += 1;
            self.cumulative_est_net_profit_wei = self
                .cumulative_est_net_profit_wei
                .saturating_add(opp.net_profit_wei);

            info!(
                block = ?block_number,
                amount_in = %format_token_amount(opp.base_token, opp.amount_in),
                gross_profit = %format_eth(opp.gross_profit_wei),
                est_gas = %format_eth(opp.estimated_gas_cost_wei),
                net_profit = %format_eth(opp.net_profit_wei),
                route = %route_desc,
                "[SHADOW HIT] Net-profitable arbitrage opportunity detected!"
            );
        } else {
            debug!(
                block = ?block_number,
                gross_profit = %format_eth(opp.gross_profit_wei),
                est_gas = %format_eth(opp.estimated_gas_cost_wei),
                net_profit = %format_eth(opp.net_profit_wei),
                route = %route_desc,
                "[SHADOW] Gross-profitable but below min_profit threshold"
            );
        }
    }
}

/// 分支 B（UniswapX 意图单）Shadow 统计追踪器
#[derive(Debug, Default)]
pub struct IntentShadowTracker {
    pub polls: u64,
    pub raw_orders_seen: u64,
    pub whitelisted_orders: u64,
    pub unique_orders_evaluated: u64,
    pub local_profitable_hits: u64,
    pub verified_hits: u64,
    pub rejected_hits: u64,
    pub best_verified_net_wei: U256,
    pub cumulative_verified_net_wei: U256,
}

impl IntentShadowTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_poll(&mut self, raw_count: usize, whitelisted_count: usize) {
        self.polls += 1;
        self.raw_orders_seen += raw_count as u64;
        self.whitelisted_orders += whitelisted_count as u64;

        // 按 1.5s 轮询频率，每 40 次（约 1 分钟）打印一次汇总
        if self.polls % 40 == 0 {
            info!(
                polls = self.polls,
                raw_orders = self.raw_orders_seen,
                whitelisted_orders = self.whitelisted_orders,
                unique_evaluated = self.unique_orders_evaluated,
                local_hits = self.local_profitable_hits,
                verified_hits = self.verified_hits,
                rejected_hits = self.rejected_hits,
                best_verified_net = %format_eth(self.best_verified_net_wei),
                cumulative_verified_net = %format_eth(self.cumulative_verified_net_wei),
                "[INTENT SUMMARY] Periodic UniswapX intent telemetry"
            );
        }
    }

    pub fn record_unique_order(&mut self) {
        self.unique_orders_evaluated += 1;
    }

    pub fn record_local_hit(&mut self) {
        self.local_profitable_hits += 1;
    }

    pub fn record_verified_hit(&mut self, verified_net_wei: U256) {
        self.verified_hits += 1;
        self.cumulative_verified_net_wei = self
            .cumulative_verified_net_wei
            .saturating_add(verified_net_wei);
        if verified_net_wei > self.best_verified_net_wei {
            self.best_verified_net_wei = verified_net_wei;
        }
    }

    pub fn record_rejected_hit(&mut self) {
        self.rejected_hits += 1;
    }
}
