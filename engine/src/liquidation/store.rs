use alloy::primitives::{Address, B256, U256, U512};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Bound;

use crate::liquidation::types::{
    oracle_price_scale, AaveReserveInfo, AaveUserPosition, LendingProtocol, MorphoMarket,
    MorphoPosition, WAD,
};
use crate::math::u512_to_u256;

/// Morpho Blue 官方虚份额偏移常量（防止首存通胀攻击）
const VIRTUAL_SHARES: u128 = 1_000_000;
const VIRTUAL_ASSETS: u128 = 1;

/// Morpho Blue 官方 LIF 参数：CURSOR = 0.3e18，MAX_LIF = 1.15e18
const LIQUIDATION_CURSOR_WAD: u128 = 300_000_000_000_000_000; // 0.3e18
const MAX_LIF_WAD: u128 = 1_150_000_000_000_000_000; // 1.15e18

/// Aave V3 健康因子与 Close Factor 常量
pub const AAVE_HF_ONE: U256 = WAD;
pub const AAVE_CLOSE_FACTOR_HF_THRESHOLD: U256 =
    U256::from_limbs([950_000_000_000_000_000, 0, 0, 0]); // 0.95e18
/// Aave V3 小额债务 100% 清算阈值（$2,000，8 decimals = 2000e8）
pub const AAVE_MIN_BASE_MAX_CLOSE_FACTOR: U256 = U256::from_limbs([200_000_000_000, 0, 0, 0]);

/// 将 Morpho Blue 借款份额向上取整换算为借款资产数量（与 SharesMathLib.toAssetsUp 一致）
pub fn morpho_shares_to_assets_up(
    shares: u128,
    total_borrow_assets: u128,
    total_borrow_shares: u128,
) -> U256 {
    if shares == 0 {
        return U256::ZERO;
    }
    let num = U256::from(shares) * U256::from(total_borrow_assets.saturating_add(VIRTUAL_ASSETS));
    let den = U256::from(total_borrow_shares.saturating_add(VIRTUAL_SHARES));
    (num + den - U256::from(1u64)) / den
}

/// 将 Morpho Blue 借款资产向下取整换算为借款份额（用于 repaidShares）
pub fn morpho_assets_to_shares_down(
    assets: U256,
    total_borrow_assets: u128,
    total_borrow_shares: u128,
) -> U256 {
    if assets.is_zero() {
        return U256::ZERO;
    }
    let num = U512::from(assets) * U512::from(total_borrow_shares.saturating_add(VIRTUAL_SHARES));
    let den = U512::from(total_borrow_assets.saturating_add(VIRTUAL_ASSETS));
    u512_to_u256(num / den).unwrap_or(U256::ZERO)
}

/// 计算 Morpho Blue 官方清算激励系数 LIF（WAD 精度，范围 [1.0e18, 1.15e18]）
/// `LIF = min(1.15e18, WAD^2 / (WAD - 0.3 * (WAD - lltv)))`
pub fn morpho_liquidation_incentive_factor(lltv: U256) -> U256 {
    if lltv >= WAD {
        return WAD;
    }
    let wad_u128: u128 = 1_000_000_000_000_000_000;
    let lltv_u128 = lltv.to::<u128>();
    let cursor_term = (U256::from(LIQUIDATION_CURSOR_WAD) * U256::from(wad_u128 - lltv_u128)) / WAD;
    let denom = WAD.saturating_sub(cursor_term);
    if denom.is_zero() {
        return U256::from(MAX_LIF_WAD);
    }
    let raw_lif = (WAD * WAD) / denom;
    raw_lif.min(U256::from(MAX_LIF_WAD))
}

/// 给定可用抵押品上限 `max_collateral`，计算 Morpho Blue 扣押全部抵押品时实际最多只需偿还的 `repaid_assets`：
/// 在穿仓（坏账）场景下，清算人只需按 `collateral * oraclePrice / LIF` 付款，多余债务由 Morpho 协议核销为坏账。
pub fn morpho_max_repaid_for_collateral(
    max_collateral: U256,
    lltv: U256,
    oracle_price_e36: U256,
) -> U256 {
    if max_collateral.is_zero() || oracle_price_e36.is_zero() {
        return U256::ZERO;
    }
    let lif = morpho_liquidation_incentive_factor(lltv);
    let scale = oracle_price_scale();
    let one = U512::from(1u64);
    let quoted = (U512::from(max_collateral) * U512::from(oracle_price_e36) + U512::from(scale) - one)
        / U512::from(scale);
    let repaid = (quoted * U512::from(WAD) + U512::from(lif) - one) / U512::from(lif);
    u512_to_u256(repaid).unwrap_or(U256::MAX)
}

/// 给定偿还的 `repaid_assets`（loanToken），计算 Morpho Blue 可扣押的抵押品数量（collateralToken）
/// `seized = repaid_assets * LIF * ORACLE_PRICE_SCALE / (WAD * oracle_price_e36)`
pub fn morpho_seized_for_repaid(
    repaid_assets: U256,
    lltv: U256,
    oracle_price_e36: U256,
    max_collateral: U256,
) -> U256 {
    if repaid_assets.is_zero() || oracle_price_e36.is_zero() || max_collateral.is_zero() {
        return U256::ZERO;
    }
    let lif = morpho_liquidation_incentive_factor(lltv);
    let scale = oracle_price_scale();
    // 使用 U512 防止 36+18 位乘法溢出
    let num = U512::from(repaid_assets) * U512::from(lif);
    let num_scaled = (num / U512::from(WAD)) * U512::from(scale);
    let seized = u512_to_u256(num_scaled / U512::from(oracle_price_e36)).unwrap_or(U256::MAX);
    seized.min(max_collateral)
}

/// 计算 Morpho 仓位的精确破产预言机价格（1e36 精度）：
/// 健康条件：`collateral * oracle_price * lltv / (1e36 * 1e18) >= borrow_assets`
/// 因此破产价：`liq_price = ceil(borrow_assets * 1e36 * 1e18 / (collateral * lltv))`
pub fn morpho_liquidation_price_e36(
    borrow_assets: U256,
    collateral: u128,
    lltv: U256,
) -> U256 {
    if borrow_assets.is_zero() {
        return U256::ZERO;
    }
    if collateral == 0 || lltv.is_zero() {
        return U256::MAX;
    }
    let scale = oracle_price_scale();
    let num = U512::from(borrow_assets) * U512::from(scale) * U512::from(WAD);
    let den = U512::from(collateral) * U512::from(lltv);
    let q = (num + den - U512::from(1u64)) / den;
    u512_to_u256(q).unwrap_or(U256::MAX)
}

/// Morpho Blue 内存仓位账本 + 按破产价排序的 O(log N) 价格梯队索引
#[derive(Debug, Default)]
pub struct MorphoStore {
    pub markets: HashMap<B256, MorphoMarket>,
    pub positions: HashMap<(B256, Address), MorphoPosition>,
    /// market_id -> (liquidation_price_e36 -> borrowers)
    price_ladder: HashMap<B256, BTreeMap<U256, HashSet<Address>>>,
}

impl MorphoStore {
    pub fn upsert_market(&mut self, market: MorphoMarket) {
        let id = market.id;
        self.markets.insert(id, market);
        // 市场 totalBorrowAssets/Shares 变动时同步更新该市场已有仓位的破产价索引
        self.rebuild_ladder_for_market(id);
    }

    pub fn update_oracle_price(&mut self, market_id: B256, new_price_e36: U256) {
        if let Some(m) = self.markets.get_mut(&market_id) {
            m.oracle_price_e36 = new_price_e36;
        }
    }

    pub fn upsert_position(
        &mut self,
        market_id: B256,
        borrower: Address,
        borrow_shares: u128,
        collateral: u128,
    ) {
        // 先从旧破产价槽位移除
        if let Some(old) = self.positions.remove(&(market_id, borrower)) {
            if let Some(ladder) = self.price_ladder.get_mut(&market_id) {
                if let Some(set) = ladder.get_mut(&old.liquidation_price_e36) {
                    set.remove(&borrower);
                    if set.is_empty() {
                        ladder.remove(&old.liquidation_price_e36);
                    }
                }
            }
        }

        // 无借款仓位直接清理，不占内存
        if borrow_shares == 0 {
            return;
        }

        let liq_price = if let Some(m) = self.markets.get(&market_id) {
            let borrow_assets =
                morpho_shares_to_assets_up(borrow_shares, m.total_borrow_assets, m.total_borrow_shares);
            morpho_liquidation_price_e36(borrow_assets, collateral, m.lltv)
        } else {
            U256::ZERO
        };

        let pos = MorphoPosition {
            market_id,
            borrower,
            borrow_shares,
            collateral,
            liquidation_price_e36: liq_price,
        };
        self.positions.insert((market_id, borrower), pos);
        self.price_ladder
            .entry(market_id)
            .or_default()
            .entry(liq_price)
            .or_default()
            .insert(borrower);
    }

    fn rebuild_ladder_for_market(&mut self, market_id: B256) {
        let Some(m) = self.markets.get(&market_id).cloned() else {
            return;
        };
        let mut new_ladder: BTreeMap<U256, HashSet<Address>> = BTreeMap::new();
        for ((mid, borrower), pos) in self.positions.iter_mut() {
            if *mid != market_id {
                continue;
            }
            let borrow_assets = morpho_shares_to_assets_up(
                pos.borrow_shares,
                m.total_borrow_assets,
                m.total_borrow_shares,
            );
            let liq_price = morpho_liquidation_price_e36(borrow_assets, pos.collateral, m.lltv);
            pos.liquidation_price_e36 = liq_price;
            new_ladder.entry(liq_price).or_default().insert(*borrower);
        }
        self.price_ladder.insert(market_id, new_ladder);
    }

    /// O(log N + K) 极速查询某市场当前所有可清算仓位（`liquidation_price_e36 > oracle_price_e36`）
    pub fn find_liquidatable_in_market(&self, market_id: B256) -> Vec<MorphoPosition> {
        let Some(market) = self.markets.get(&market_id) else {
            return Vec::new();
        };
        if market.oracle_price_e36.is_zero() {
            return Vec::new();
        }
        let Some(ladder) = self.price_ladder.get(&market_id) else {
            return Vec::new();
        };

        let mut out = Vec::new();
        for (_liq_price, borrowers) in
            ladder.range((Bound::Excluded(market.oracle_price_e36), Bound::Unbounded))
        {
            for &b in borrowers {
                if let Some(pos) = self.positions.get(&(market_id, b)) {
                    if pos.collateral > 0 && pos.borrow_shares > 0 {
                        out.push(pos.clone());
                    }
                }
            }
        }
        out
    }

    /// 返回当前全市场所有可清算仓位
    pub fn find_all_liquidatable(&self) -> Vec<(MorphoMarket, MorphoPosition)> {
        let mut results = Vec::new();
        for (&mid, market) in &self.markets {
            for pos in self.find_liquidatable_in_market(mid) {
                results.push((market.clone(), pos));
            }
        }
        results
    }
}

/// Aave V3 / Seamless 内存仓位账本（支持高危/观察/安全分层）
#[derive(Debug, Default)]
pub struct AaveStore {
    /// `(protocol, asset) -> ReserveInfo`
    pub reserves: HashMap<(LendingProtocol, Address), AaveReserveInfo>,
    /// `(protocol, borrower) -> AaveUserPosition`
    pub positions: HashMap<(LendingProtocol, Address), AaveUserPosition>,
    /// 已知活跃借款人集合（用于定时批量 Multicall 刷新 HF）
    pub tracked_borrowers: HashMap<LendingProtocol, HashSet<Address>>,
}

impl AaveStore {
    pub fn register_borrower(&mut self, protocol: LendingProtocol, borrower: Address) {
        self.tracked_borrowers
            .entry(protocol)
            .or_default()
            .insert(borrower);
    }

    pub fn upsert_reserve(&mut self, protocol: LendingProtocol, info: AaveReserveInfo) {
        self.reserves.insert((protocol, info.asset), info);
    }

    pub fn upsert_position(&mut self, pos: AaveUserPosition) {
        let key = (pos.protocol, pos.borrower);
        if pos.total_debt_base.is_zero() {
            self.positions.remove(&key);
            return;
        }
        self.tracked_borrowers
            .entry(pos.protocol)
            .or_default()
            .insert(pos.borrower);
        self.positions.insert(key, pos);
    }

    /// 返回 HF < 1.0e18 的可清算用户列表
    pub fn find_liquidatable(&self) -> Vec<AaveUserPosition> {
        self.positions
            .values()
            .filter(|p| {
                !p.total_debt_base.is_zero()
                    && !p.total_collateral_base.is_zero()
                    && p.health_factor < AAVE_HF_ONE
            })
            .cloned()
            .collect()
    }

    /// 返回需要高频复算利息/HF 的高危用户（HF < 1.08e18）
    pub fn critical_borrowers(&self, protocol: LendingProtocol) -> Vec<Address> {
        let threshold = U256::from(1_080_000_000_000_000_000u128);
        self.positions
            .values()
            .filter(|p| p.protocol == protocol && p.health_factor < threshold)
            .map(|p| p.borrower)
            .collect()
    }
}

/// 根据 Aave V3 规则计算最大允许清算债务量（50% 或 100% Close Factor）
pub fn aave_max_debt_to_cover(
    user_debt_amount: U256,
    health_factor: U256,
    total_debt_base: U256,
) -> U256 {
    if health_factor >= AAVE_HF_ONE || user_debt_amount.is_zero() {
        return U256::ZERO;
    }
    if health_factor < AAVE_CLOSE_FACTOR_HF_THRESHOLD
        || total_debt_base < AAVE_MIN_BASE_MAX_CLOSE_FACTOR
    {
        user_debt_amount
    } else {
        user_debt_amount / U256::from(2u64)
    }
}

/// 根据 Aave V3 清算公式计算扣押抵押品数量（受限于用户实际抵押余额）
pub fn aave_seized_collateral(
    debt_to_cover: U256,
    debt_reserve: &AaveReserveInfo,
    col_reserve: &AaveReserveInfo,
    user_collateral_balance: U256,
) -> U256 {
    if debt_to_cover.is_zero()
        || debt_reserve.price_base.is_zero()
        || col_reserve.price_base.is_zero()
        || user_collateral_balance.is_zero()
    {
        return U256::ZERO;
    }
    let col_unit = U512::from(10u64).pow(U512::from(col_reserve.decimals));
    let debt_unit = U512::from(10u64).pow(U512::from(debt_reserve.decimals));
    let num = U512::from(debt_to_cover)
        * U512::from(debt_reserve.price_base)
        * U512::from(col_reserve.liquidation_bonus_bps)
        * col_unit;
    let den = U512::from(col_reserve.price_base) * U512::from(10_000u64) * debt_unit;
    let seized = u512_to_u256(num / den).unwrap_or(U256::MAX);
    seized.min(user_collateral_balance)
}
