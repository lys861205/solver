use alloy::primitives::{Address, U256};

use crate::dex::Pool;
use crate::exec::executor::compute_dynamic_priority_fee_wei;
use crate::intent::solver::estimate_value_in_weth;
use crate::liquidation::store::{
    aave_max_debt_to_cover, aave_seized_collateral, morpho_assets_to_shares_down,
    morpho_max_repaid_for_collateral, morpho_seized_for_repaid, morpho_shares_to_assets_up,
    AaveStore,
};
use crate::liquidation::types::{
    AaveUserPosition, LendingProtocol, LiquidationPlan, LiquidationTarget, MorphoMarket,
    MorphoPosition,
};
use crate::rpc::store::PoolStore;
use crate::strategy::graph::SwapHop;

/// 在本地 `PoolStore` 中为 `(collateral_token -> debt_token)` 搜索 1~2 跳最大输出变现路由
pub fn find_best_liquidation_route(
    store: &PoolStore,
    collateral_token: Address,
    debt_token: Address,
    amount_in: U256,
) -> Option<(Vec<SwapHop>, U256)> {
    if amount_in.is_zero() {
        return None;
    }
    if collateral_token == debt_token {
        return Some((Vec::new(), amount_in));
    }

    let pools: Vec<_> = store
        .all_pools()
        .filter(|p| p.has_liquidity() && !store.is_dirty(&p.address()))
        .collect();
    let mut best_route: Option<(Vec<SwapHop>, U256)> = None;

    for p1 in &pools {
        let Some(next1) = p1.other_token(collateral_token) else {
            continue;
        };
        let Ok(out1) = p1.quote_out(collateral_token, amount_in) else {
            continue;
        };
        if out1.is_zero() {
            continue;
        }
        let hop1 = SwapHop {
            pool_address: p1.address(),
            protocol: p1.protocol(),
            fee_pips: p1.fee_pips(),
            tick_spacing: p1.tick_spacing(),
            zero_for_one: collateral_token == p1.token0(),
            token_in: collateral_token,
            token_out: next1,
        };

        if next1 == debt_token {
            if best_route.as_ref().map_or(true, |(_, b)| out1 > *b) {
                best_route = Some((vec![hop1], out1));
            }
            continue;
        }

        // 2 跳中转（例如 wstETH -> WETH -> USDC）
        for p2 in &pools {
            if p2.address() == p1.address() {
                continue;
            }
            let Some(next2) = p2.other_token(next1) else {
                continue;
            };
            if next2 != debt_token {
                continue;
            }
            let Ok(out2) = p2.quote_out(next1, out1) else {
                continue;
            };
            if out2.is_zero() {
                continue;
            }
            if best_route.as_ref().map_or(true, |(_, b)| out2 > *b) {
                let hop2 = SwapHop {
                    pool_address: p2.address(),
                    protocol: p2.protocol(),
                    fee_pips: p2.fee_pips(),
                    tick_spacing: p2.tick_spacing(),
                    zero_for_one: next1 == p2.token0(),
                    token_in: next1,
                    token_out: next2,
                };
                best_route = Some((vec![hop1.clone(), hop2], out2));
            }
        }
    }

    best_route
}

/// 部分清算最优规模三分搜索：
/// 在 `q ∈ [lo, hi]` 范围内寻找最大化 `DEX_out(seized(q)) - q` 的最优偿还量，
/// 避免浅流动性抵押品按 100% 全额清算时滑点吞噬清算奖励。
fn optimize_partial_liquidation<F>(
    store: &PoolStore,
    collateral_token: Address,
    debt_token: Address,
    max_debt: U256,
    seized_fn: F,
) -> Option<(U256, U256, Vec<SwapHop>, U256, U256)>
where
    F: Fn(U256) -> U256,
{
    if max_debt.is_zero() {
        return None;
    }

    let eval = |q: U256| -> Option<(U256, U256, Vec<SwapHop>, U256, U256)> {
        if q.is_zero() {
            return None;
        }
        let seized = seized_fn(q);
        if seized.is_zero() {
            return None;
        }
        let (hops, dex_out) =
            find_best_liquidation_route(store, collateral_token, debt_token, seized)?;
        if dex_out <= q {
            return None;
        }
        Some((q, seized, hops, dex_out, dex_out - q))
    };

    // 先采样 100%、50%、25%、10% 快速锁定单峰区间（兼顾全额盈利和浅池部分清算）
    let mut best = eval(max_debt);
    for div in [2u64, 4, 10, 25] {
        let q = max_debt / U256::from(div);
        if let Some(cand) = eval(q) {
            if best.as_ref().map_or(true, |b| cand.4 > b.4) {
                best = Some(cand);
            }
        }
    }

    // 围绕最优区间执行 14 轮离散三分搜索精细收敛
    let mut lo = (max_debt / U256::from(100u64)).max(U256::from(1u64));
    let mut hi = max_debt;
    for _ in 0..14 {
        if hi <= lo + U256::from(2u64) {
            break;
        }
        let third = (hi - lo) / U256::from(3u64);
        let m1 = lo + third;
        let m2 = hi - third;

        let p1 = eval(m1);
        let p2 = eval(m2);
        let v1 = p1.as_ref().map(|x| x.4).unwrap_or(U256::ZERO);
        let v2 = p2.as_ref().map(|x| x.4).unwrap_or(U256::ZERO);

        if let Some(c) = p1 {
            if best.as_ref().map_or(true, |b| c.4 > b.4) {
                best = Some(c);
            }
        }
        if let Some(c) = p2 {
            if best.as_ref().map_or(true, |b| c.4 > b.4) {
                best = Some(c);
            }
        }

        if v1 < v2 {
            lo = m1;
        } else {
            hi = m2;
        }
    }

    best
}

/// 规划参数（解耦配置依赖，方便单元测试）
#[derive(Debug, Clone, Copy)]
pub struct PlanParams {
    pub base_fee_wei: u128,
    pub l1_data_fee_wei: u128,
    pub estimated_gas_units: u64,
    pub max_priority_fee_wei: u128,
    pub liq_bribe_bps: u64,
    pub min_profit_wei: U256,
}

/// 为单个可清算的 Morpho Blue 仓位生成可执行清算计划（带详细过滤原因诊断）
pub fn plan_morpho_liquidation_diagnosed(
    store: &PoolStore,
    market: &MorphoMarket,
    pos: &MorphoPosition,
    params: PlanParams,
) -> Result<LiquidationPlan, String> {
    if market.oracle_price_e36.is_zero() || pos.borrow_shares == 0 || pos.collateral == 0 {
        return Err("zero_oracle_or_position".to_string());
    }

    let max_debt_assets = morpho_shares_to_assets_up(
        pos.borrow_shares,
        market.total_borrow_assets,
        market.total_borrow_shares,
    );
    if max_debt_assets.is_zero() {
        return Err("zero_debt_assets".to_string());
    }
    let max_col = U256::from(pos.collateral);
    // Morpho Blue 穿仓仓位只需按实际抵押品折算还款（剩余债务由协议记为 badDebt），取两者较小值作为寻优上限
    let max_repaid_by_col =
        morpho_max_repaid_for_collateral(max_col, market.lltv, market.oracle_price_e36);
    let effective_max_debt = max_debt_assets.min(max_repaid_by_col);
    if effective_max_debt.is_zero() {
        return Err("zero_effective_debt".to_string());
    }

    // 快速区分“缺 DEX 路由”与“滑点/坏账导致无盈利”
    let sample_seized = morpho_seized_for_repaid(
        effective_max_debt,
        market.lltv,
        market.oracle_price_e36,
        max_col,
    );
    let Some((_, sample_dex_out)) = find_best_liquidation_route(
        store,
        market.collateral_token,
        market.loan_token,
        sample_seized,
    ) else {
        return Err(format!(
            "no_dex_route({:#x}->{:#x})",
            market.collateral_token, market.loan_token
        ));
    };

    let Some((opt_debt, opt_seized, hops, dex_out, gross_debt)) = optimize_partial_liquidation(
        store,
        market.collateral_token,
        market.loan_token,
        effective_max_debt,
        |q| morpho_seized_for_repaid(q, market.lltv, market.oracle_price_e36, max_col),
    ) else {
        return Err(format!(
            "unprofitable_after_dex_slippage_or_bad_debt(debt={},seized={},dex_out={})",
            effective_max_debt, sample_seized, sample_dex_out
        ));
    };

    // 将毛利折算为 WETH wei 并评估 Gas + 动态 Priority Fee 后的真实净利润
    let gross_eth = estimate_value_in_weth(store, market.loan_token, gross_debt);
    if gross_eth.is_zero() {
        return Err(format!("no_weth_valuation({:#x})", market.loan_token));
    }
    let priority_fee = compute_dynamic_priority_fee_wei(
        gross_eth,
        params.estimated_gas_units,
        1_000_000,
        params.max_priority_fee_wei,
        params.liq_bribe_bps,
    );
    let total_gas_wei = U256::from(params.base_fee_wei.saturating_add(priority_fee))
        * U256::from(params.estimated_gas_units)
        + U256::from(params.l1_data_fee_wei);

    if gross_eth <= total_gas_wei {
        return Err(format!(
            "gross_below_gas(gross={}wei,gas={}wei)",
            gross_eth, total_gas_wei
        ));
    }
    let net_eth = gross_eth - total_gas_wei;
    if net_eth < params.min_profit_wei {
        return Err(format!(
            "below_min_profit(net={}wei,min={}wei)",
            net_eth, params.min_profit_wei
        ));
    }

    // 合约级 minProfit 兜底：至少覆盖总 Gas 成本对应的 debtToken 数量（取毛利的 50% 作为保守底线）
    let min_profit_debt = (gross_debt / U256::from(2u64)).max(U256::from(1u64));

    let _repaid_shares_est = morpho_assets_to_shares_down(
        opt_debt,
        market.total_borrow_assets,
        market.total_borrow_shares,
    );

    Ok(LiquidationPlan {
        protocol: LendingProtocol::MorphoBlue,
        target: LiquidationTarget::Morpho {
            market: market.clone(),
            borrower: pos.borrower,
            seized_assets: opt_seized,
            repaid_shares: U256::ZERO,
        },
        borrower: pos.borrower,
        collateral_token: market.collateral_token,
        debt_token: market.loan_token,
        debt_to_cover: opt_debt,
        expected_seized: opt_seized,
        hops,
        expected_dex_out: dex_out,
        gross_profit_debt: gross_debt,
        estimated_gross_eth_wei: gross_eth,
        estimated_gas_cost_wei: total_gas_wei,
        priority_fee_wei: priority_fee,
        net_profit_eth_wei: net_eth,
        min_profit_debt,
    })
}

/// 为单个可清算的 Morpho Blue 仓位生成可执行清算计划
pub fn plan_morpho_liquidation(
    store: &PoolStore,
    market: &MorphoMarket,
    pos: &MorphoPosition,
    params: PlanParams,
) -> Option<LiquidationPlan> {
    plan_morpho_liquidation_diagnosed(store, market, pos, params).ok()
}

/// 为单个可清算的 Aave V3 / Seamless 用户枚举所有 `(collateral, debt)` 组合，选出净利润最高的清算方案（带诊断原因）
pub fn plan_aave_liquidation_diagnosed(
    pool_store: &PoolStore,
    aave_store: &AaveStore,
    user: &AaveUserPosition,
    params: PlanParams,
) -> Result<LiquidationPlan, String> {
    if user.collaterals.is_empty() || user.debts.is_empty() {
        return Err("missing_user_reserve_details".to_string());
    }
    let mut best_plan: Option<LiquidationPlan> = None;
    let mut last_err = "no_eligible_pair".to_string();

    for &(debt_asset, user_debt) in &user.debts {
        let Some(debt_res) = aave_store.reserves.get(&(user.protocol, debt_asset)) else {
            last_err = format!("unknown_debt_reserve({:#x})", debt_asset);
            continue;
        };
        if !debt_res.is_active {
            continue;
        }
        let max_debt = aave_max_debt_to_cover(user_debt, user.health_factor, user.total_debt_base);
        if max_debt.is_zero() {
            continue;
        }

        for &(col_asset, user_col) in &user.collaterals {
            let Some(col_res) = aave_store.reserves.get(&(user.protocol, col_asset)) else {
                last_err = format!("unknown_col_reserve({:#x})", col_asset);
                continue;
            };
            if !col_res.is_active || !col_res.usage_as_collateral_enabled {
                continue;
            }

            let sample_seized = aave_seized_collateral(max_debt, debt_res, col_res, user_col);
            let Some((_, sample_dex_out)) =
                find_best_liquidation_route(pool_store, col_asset, debt_asset, sample_seized)
            else {
                last_err = format!("no_dex_route({:#x}->{:#x})", col_asset, debt_asset);
                continue;
            };

            let Some((opt_debt, opt_seized, hops, dex_out, gross_debt)) =
                optimize_partial_liquidation(pool_store, col_asset, debt_asset, max_debt, |q| {
                    aave_seized_collateral(q, debt_res, col_res, user_col)
                })
            else {
                last_err = format!(
                    "unprofitable_after_dex_slippage_or_bad_debt(debt={},seized={},dex_out={})",
                    max_debt, sample_seized, sample_dex_out
                );
                continue;
            };

            let gross_eth = estimate_value_in_weth(pool_store, debt_asset, gross_debt);
            if gross_eth.is_zero() {
                last_err = format!("no_weth_valuation({:#x})", debt_asset);
                continue;
            }
            let priority_fee = compute_dynamic_priority_fee_wei(
                gross_eth,
                params.estimated_gas_units,
                1_000_000,
                params.max_priority_fee_wei,
                params.liq_bribe_bps,
            );
            let total_gas_wei = U256::from(params.base_fee_wei.saturating_add(priority_fee))
                * U256::from(params.estimated_gas_units)
                + U256::from(params.l1_data_fee_wei);

            if gross_eth <= total_gas_wei {
                last_err = format!(
                    "gross_below_gas(gross={}wei,gas={}wei)",
                    gross_eth, total_gas_wei
                );
                continue;
            }
            let net_eth = gross_eth - total_gas_wei;
            if net_eth < params.min_profit_wei {
                last_err = format!(
                    "below_min_profit(net={}wei,min={}wei)",
                    net_eth, params.min_profit_wei
                );
                continue;
            }

            let min_profit_debt = (gross_debt / U256::from(2u64)).max(U256::from(1u64));
            let plan = LiquidationPlan {
                protocol: user.protocol,
                target: LiquidationTarget::AaveV3 {
                    protocol: user.protocol,
                    lending_pool: user.pool,
                    borrower: user.borrower,
                    collateral_asset: col_asset,
                    debt_asset,
                    debt_to_cover: opt_debt,
                },
                borrower: user.borrower,
                collateral_token: col_asset,
                debt_token: debt_asset,
                debt_to_cover: opt_debt,
                expected_seized: opt_seized,
                hops,
                expected_dex_out: dex_out,
                gross_profit_debt: gross_debt,
                estimated_gross_eth_wei: gross_eth,
                estimated_gas_cost_wei: total_gas_wei,
                priority_fee_wei: priority_fee,
                net_profit_eth_wei: net_eth,
                min_profit_debt,
            };

            if best_plan
                .as_ref()
                .map_or(true, |b| plan.net_profit_eth_wei > b.net_profit_eth_wei)
            {
                best_plan = Some(plan);
            }
        }
    }

    best_plan.ok_or(last_err)
}

/// 为单个可清算的 Aave V3 / Seamless 用户枚举所有 `(collateral, debt)` 组合，选出净利润最高的清算方案
pub fn plan_aave_liquidation(
    pool_store: &PoolStore,
    aave_store: &AaveStore,
    user: &AaveUserPosition,
    params: PlanParams,
) -> Option<LiquidationPlan> {
    plan_aave_liquidation_diagnosed(pool_store, aave_store, user, params).ok()
}
