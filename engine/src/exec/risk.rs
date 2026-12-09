use alloy::primitives::{Address, U256};
use std::collections::HashMap;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone)]
pub struct RiskConfig {
    /// 全局连续失败达到此次数后触发熔断
    pub max_consecutive_failures: u32,
    /// 全局熔断冷却时长（秒）
    pub cooldown: Duration,
    /// 单个池子连续失败达到此次数后自动隔离拉黑（避免单个毒池拖垮全局）
    pub max_pool_consecutive_failures: u32,
    /// 单池临时拉黑时长（默认 600s = 10 分钟）
    pub pool_blacklist_duration: Duration,
    /// 日内最大允许净亏损（UTC 自然日，0 表示不限制；默认 0.01 ETH）
    pub max_daily_loss_wei: U256,
    /// 允许执行的最大 Base Gas Price（默认 5 gwei，防止异常 Gas 飙升）
    pub max_gas_price_wei: U256,
    /// 热钱包最低 ETH 余额水位（默认 0.002 ETH）
    pub min_wallet_eth_wei: U256,
    /// 同池子防抖冷却（默认 400ms ≈ Base 200ms 出块下的 2 个区块，避免同块/邻块重复发单）
    pub pool_debounce: Duration,
}

impl Default for RiskConfig {
    fn default() -> Self {
        Self {
            max_consecutive_failures: 5,
            cooldown: Duration::from_secs(60),
            max_pool_consecutive_failures: 3,
            pool_blacklist_duration: Duration::from_secs(600),
            max_daily_loss_wei: U256::from(10_000_000_000_000_000u128), // 0.01 ETH
            max_gas_price_wei: U256::from(5_000_000_000u64),            // 5 gwei
            min_wallet_eth_wei: U256::from(2_000_000_000_000_000u128),  // 0.002 ETH
            pool_debounce: Duration::from_millis(400),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RiskRejection {
    DailyLossLimitReached { current_loss_wei: U256, max_loss_wei: U256 },
    CircuitBreakerOpen { remaining_secs: u64 },
    PoolBlacklisted { pool: Address, remaining_secs: u64 },
    GasPriceTooHigh { current: U256, max: U256 },
    LowWalletBalance { current: U256, min: U256 },
    PoolDebounced,
}

pub fn current_utc_day() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() / 86_400)
        .unwrap_or(0)
}

/// 实盘风控守卫（日内净亏损止损 + 全局连续失败熔断 + 单池隔离黑名单 + Gas 保护 + 余额水位 + 同池防抖）
pub struct RiskGuard {
    cfg: RiskConfig,
    consecutive_failures: u32,
    circuit_open_until: Option<Instant>,
    pool_failures: HashMap<Address, u32>,
    pool_blacklisted_until: HashMap<Address, Instant>,
    last_pool_attempt: HashMap<Address, Instant>,
    daily_day_index: u64,
    daily_realized_profit_wei: U256,
    daily_gas_spent_wei: U256,
}

impl RiskGuard {
    pub fn new(cfg: RiskConfig) -> Self {
        Self {
            cfg,
            consecutive_failures: 0,
            circuit_open_until: None,
            pool_failures: HashMap::new(),
            pool_blacklisted_until: HashMap::new(),
            last_pool_attempt: HashMap::new(),
            daily_day_index: current_utc_day(),
            daily_realized_profit_wei: U256::ZERO,
            daily_gas_spent_wei: U256::ZERO,
        }
    }

    fn maybe_rollover_day(&mut self) {
        let today = current_utc_day();
        if today != self.daily_day_index {
            self.daily_day_index = today;
            self.daily_realized_profit_wei = U256::ZERO;
            self.daily_gas_spent_wei = U256::ZERO;
        }
    }

    /// 返回当日累计净亏损（若当日盈利则返回 0）
    pub fn daily_net_loss_wei(&mut self) -> U256 {
        self.maybe_rollover_day();
        self.daily_gas_spent_wei
            .saturating_sub(self.daily_realized_profit_wei)
    }

    /// 记录实盘单笔已结算盈亏，若触发日内止损线返回 `true`
    pub fn record_daily_pnl(&mut self, realized_profit_wei: U256, total_gas_cost_wei: U256) -> bool {
        self.maybe_rollover_day();
        self.daily_realized_profit_wei = self
            .daily_realized_profit_wei
            .saturating_add(realized_profit_wei);
        self.daily_gas_spent_wei = self
            .daily_gas_spent_wei
            .saturating_add(total_gas_cost_wei);

        !self.cfg.max_daily_loss_wei.is_zero()
            && self.daily_net_loss_wei() >= self.cfg.max_daily_loss_wei
    }

    /// 针对整条路径的所有池子执行发单前风控检查；通过则记录防抖时间戳
    pub fn check_and_mark_pools(
        &mut self,
        pools: &[Address],
        current_gas_price_wei: U256,
        wallet_balance_wei: Option<U256>,
    ) -> Result<(), RiskRejection> {
        let now = Instant::now();

        // 0. 日内最大净亏损止损检查
        if !self.cfg.max_daily_loss_wei.is_zero() {
            let loss = self.daily_net_loss_wei();
            if loss >= self.cfg.max_daily_loss_wei {
                return Err(RiskRejection::DailyLossLimitReached {
                    current_loss_wei: loss,
                    max_loss_wei: self.cfg.max_daily_loss_wei,
                });
            }
        }

        // 1. 全局熔断器状态检查
        if let Some(until) = self.circuit_open_until {
            if now < until {
                return Err(RiskRejection::CircuitBreakerOpen {
                    remaining_secs: (until - now).as_secs(),
                });
            }
            self.circuit_open_until = None;
            self.consecutive_failures = 0;
        }

        // 2. 单池隔离黑名单检查（路径中任一池子在黑名单内即拦截）
        for &pool in pools {
            if let Some(&until) = self.pool_blacklisted_until.get(&pool) {
                if now < until {
                    return Err(RiskRejection::PoolBlacklisted {
                        pool,
                        remaining_secs: (until - now).as_secs(),
                    });
                }
                self.pool_blacklisted_until.remove(&pool);
                self.pool_failures.remove(&pool);
            }
        }

        // 3. Gas Price 上限保护
        if current_gas_price_wei > self.cfg.max_gas_price_wei {
            return Err(RiskRejection::GasPriceTooHigh {
                current: current_gas_price_wei,
                max: self.cfg.max_gas_price_wei,
            });
        }

        // 4. 热钱包 Gas 余额水位保护（仅在已知余额时校验）
        if let Some(bal) = wallet_balance_wei {
            if bal < self.cfg.min_wallet_eth_wei {
                return Err(RiskRejection::LowWalletBalance {
                    current: bal,
                    min: self.cfg.min_wallet_eth_wei,
                });
            }
        }

        // 5. 全路径池子防抖（路径中任意池子处于冷却期内即拦截，避免反向/异首池同块自相残杀）
        for &pool in pools {
            if let Some(&last) = self.last_pool_attempt.get(&pool) {
                if now.duration_since(last) < self.cfg.pool_debounce {
                    return Err(RiskRejection::PoolDebounced);
                }
            }
        }
        for &pool in pools {
            self.last_pool_attempt.insert(pool, now);
        }

        Ok(())
    }

    /// 向后兼容单池入口
    pub fn check_and_mark(
        &mut self,
        trigger_pool: Address,
        current_gas_price_wei: U256,
        wallet_balance_wei: Option<U256>,
    ) -> Result<(), RiskRejection> {
        self.check_and_mark_pools(&[trigger_pool], current_gas_price_wei, wallet_balance_wei)
    }

    pub fn record_success(&mut self) {
        self.consecutive_failures = 0;
        self.circuit_open_until = None;
    }

    pub fn record_pools_success(&mut self, pools: &[Address]) {
        self.record_success();
        for pool in pools {
            self.pool_failures.remove(pool);
            self.pool_blacklisted_until.remove(pool);
        }
    }

    pub fn record_failure(&mut self) -> bool {
        self.consecutive_failures += 1;
        if self.consecutive_failures >= self.cfg.max_consecutive_failures {
            self.circuit_open_until = Some(Instant::now() + self.cfg.cooldown);
            return true; // 刚触发全局熔断
        }
        false
    }

    /// 记录路径执行失败：同时更新单池失败计数与全局熔断计数，返回 `(刚被拉黑的池子列表, 是否刚触发全局熔断)`
    pub fn record_pools_failure(&mut self, pools: &[Address]) -> (Vec<Address>, bool) {
        let now = Instant::now();
        let mut newly_blacklisted = Vec::new();
        if self.cfg.max_pool_consecutive_failures > 0 {
            for &pool in pools {
                let cnt = self.pool_failures.entry(pool).or_insert(0);
                *cnt += 1;
                if *cnt >= self.cfg.max_pool_consecutive_failures {
                    self.pool_blacklisted_until
                        .insert(pool, now + self.cfg.pool_blacklist_duration);
                    newly_blacklisted.push(pool);
                }
            }
        }
        let global_tripped = self.record_failure();
        (newly_blacklisted, global_tripped)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::address;

    #[test]
    fn test_circuit_breaker_and_recovery() {
        let cfg = RiskConfig {
            max_consecutive_failures: 2,
            cooldown: Duration::from_secs(30),
            pool_debounce: Duration::from_millis(0),
            ..Default::default()
        };
        let mut guard = RiskGuard::new(cfg);
        let pool = address!("0000000000000000000000000000000000000001");
        let gas = U256::from(10_000_000u64);
        let bal = Some(U256::from(10_000_000_000_000_000u128));

        assert!(guard.check_and_mark(pool, gas, bal).is_ok());
        assert!(!guard.record_failure());
        assert!(guard.record_failure()); // 第 2 次失败触发熔断

        assert!(matches!(
            guard.check_and_mark(pool, gas, bal),
            Err(RiskRejection::CircuitBreakerOpen { .. })
        ));

        guard.record_success();
        assert!(guard.check_and_mark(pool, gas, bal).is_ok());
    }

    #[test]
    fn test_pool_quarantine_isolates_toxic_pool_without_blocking_healthy_pool() {
        let cfg = RiskConfig {
            max_consecutive_failures: 10, // 全局阈值更高，验证单池先隔离
            max_pool_consecutive_failures: 2,
            pool_blacklist_duration: Duration::from_secs(300),
            pool_debounce: Duration::from_millis(0),
            ..Default::default()
        };
        let mut guard = RiskGuard::new(cfg);
        let bad_pool = address!("0000000000000000000000000000000000000bad");
        let good_pool = address!("000000000000000000000000000000000000000a");
        let gas = U256::from(10_000_000u64);
        let bal = Some(U256::from(10_000_000_000_000_000u128));

        let (bl1, g1) = guard.record_pools_failure(&[bad_pool]);
        assert!(bl1.is_empty() && !g1);

        let (bl2, g2) = guard.record_pools_failure(&[bad_pool]);
        assert_eq!(bl2, vec![bad_pool]);
        assert!(!g2);

        // 毒池被精准拦截，健康池不受影响
        assert!(matches!(
            guard.check_and_mark_pools(&[good_pool, bad_pool], gas, bal),
            Err(RiskRejection::PoolBlacklisted { pool, .. }) if pool == bad_pool
        ));
        assert!(guard.check_and_mark_pools(&[good_pool], gas, bal).is_ok());
    }

    #[test]
    fn test_daily_loss_limit_trips_and_blocks_new_orders() {
        let cfg = RiskConfig {
            max_daily_loss_wei: U256::from(1_000_000_000_000_000u128), // 0.001 ETH
            pool_debounce: Duration::from_millis(0),
            ..Default::default()
        };
        let mut guard = RiskGuard::new(cfg);
        let pool = address!("0000000000000000000000000000000000000005");
        let gas = U256::from(10_000_000u64);
        let bal = Some(U256::from(10_000_000_000_000_000u128));

        // 亏损 0.0006 ETH：尚未触达止损线
        assert!(!guard.record_daily_pnl(U256::ZERO, U256::from(600_000_000_000_000u128)));
        assert!(guard.check_and_mark(pool, gas, bal).is_ok());

        // 再亏 0.0005 ETH（累计 0.0011 ETH >= 0.001 ETH）：触发日内止损
        assert!(guard.record_daily_pnl(U256::ZERO, U256::from(500_000_000_000_000u128)));
        assert!(matches!(
            guard.check_and_mark(pool, gas, bal),
            Err(RiskRejection::DailyLossLimitReached { .. })
        ));
    }

    #[test]
    fn test_gas_balance_and_debounce_guards() {
        let mut guard = RiskGuard::new(RiskConfig::default());
        let pool = address!("0000000000000000000000000000000000000002");

        // Gas 过高被拦截
        let high_gas = U256::from(10_000_000_000u64); // 10 gwei > 5 gwei
        assert!(matches!(
            guard.check_and_mark(pool, high_gas, None),
            Err(RiskRejection::GasPriceTooHigh { .. })
        ));

        // 余额不足被拦截
        let ok_gas = U256::from(10_000_000u64);
        let low_bal = Some(U256::from(500_000_000_000_000u128)); // 0.0005 ETH
        assert!(matches!(
            guard.check_and_mark(pool, ok_gas, low_bal),
            Err(RiskRejection::LowWalletBalance { .. })
        ));

        // 正常通过一次后，紧接着同池再次触发会被防抖拦截
        let ok_bal = Some(U256::from(5_000_000_000_000_000u128)); // 0.005 ETH
        assert!(guard.check_and_mark(pool, ok_gas, ok_bal).is_ok());
        assert_eq!(
            guard.check_and_mark(pool, ok_gas, ok_bal),
            Err(RiskRejection::PoolDebounced)
        );

        // 全路径池子防抖：[p_a, p_b] 通过后，以 p_b 为首池的 [p_b, p_c] 也必须被拦截
        let p_a = address!("000000000000000000000000000000000000001a");
        let p_b = address!("000000000000000000000000000000000000001b");
        let p_c = address!("000000000000000000000000000000000000001c");
        assert!(guard.check_and_mark_pools(&[p_a, p_b], ok_gas, ok_bal).is_ok());
        assert_eq!(
            guard.check_and_mark_pools(&[p_b, p_c], ok_gas, ok_bal),
            Err(RiskRejection::PoolDebounced)
        );
    }
}
