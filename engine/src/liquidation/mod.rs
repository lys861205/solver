pub mod engine;
pub mod executor;
pub mod planner;
pub mod store;
pub mod types;

pub use engine::run_liquidation_engine;

#[cfg(test)]
mod tests {
    use alloy::primitives::{address, B256, U256};

    use crate::config::base_addresses::{USDC, WETH};
    use crate::dex::v2_pool::UniV2Pool;
    use crate::dex::DexPool;
    use crate::liquidation::planner::{plan_aave_liquidation, plan_morpho_liquidation, PlanParams};
    use crate::liquidation::store::{
        aave_max_debt_to_cover, aave_seized_collateral, morpho_liquidation_incentive_factor,
        morpho_liquidation_price_e36, AaveStore, MorphoStore,
    };
    use crate::liquidation::types::{
        oracle_price_scale, AaveReserveInfo, AaveUserPosition, LendingProtocol, MorphoMarket, WAD,
    };
    use crate::rpc::store::PoolStore;

    fn make_deep_weth_usdc_store() -> PoolStore {
        let mut store = PoolStore::new();
        // 1 WETH (18 dec) = 3000 USDC (6 dec) -> reserve0=1000e18 WETH, reserve1=3_000_000e6 USDC
        let pool = UniV2Pool::new(
            address!("1111111111111111111111111111111111111111"),
            WETH,
            USDC,
            U256::from(1_000_000_000_000_000_000_000u128), // 1000 WETH
            U256::from(3_000_000_000_000u128),             // 3,000,000 USDC (6 dec)
        );
        store.upsert(DexPool::UniswapV2(pool));
        store
    }

    #[test]
    fn test_morpho_lif_and_price_ladder_query() {
        // LLTV = 86% (0.86e18) -> LIF = 1 / (1 - 0.3 * 0.14) = 1 / 0.958 ≈ 1.04384e18
        let lltv = U256::from(860_000_000_000_000_000u128);
        let lif = morpho_liquidation_incentive_factor(lltv);
        assert!(lif > U256::from(1_043_000_000_000_000_000u128));
        assert!(lif < U256::from(1_045_000_000_000_000_000u128));

        let mut mstore = MorphoStore::default();
        let mid = B256::repeat_byte(0xAA);
        // 1 WETH (1e18) = 3000 USDC (3000e6) => oracle_price_e36 = 3000e6 * 1e36 / 1e18 = 3000e24
        let price_3000 = U256::from(3000u64) * U256::from(10u64).pow(U256::from(24));
        mstore.upsert_market(MorphoMarket {
            id: mid,
            loan_token: USDC,
            collateral_token: WETH,
            oracle: address!("2222222222222222222222222222222222222222"),
            irm: address!("3333333333333333333333333333333333333333"),
            lltv,
            total_borrow_assets: 100_000_000_000, // 100k USDC
            total_borrow_shares: 100_000_000_000,
            last_update: 0,
            oracle_price_e36: price_3000,
        });

        let healthy_user = address!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        let unhealthy_user = address!("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
        // healthy: 1 WETH ($3000), borrow 2000 USDC (LTV 66% < 86%)
        mstore.upsert_position(mid, healthy_user, 2_000_000_000, 1_000_000_000_000_000_000);
        // unhealthy: 1 WETH ($3000), borrow 2700 USDC (LTV 90% > 86%)
        mstore.upsert_position(mid, unhealthy_user, 2_700_000_000, 1_000_000_000_000_000_000);

        let liqs = mstore.find_liquidatable_in_market(mid);
        assert_eq!(liqs.len(), 1);
        assert_eq!(liqs[0].borrower, unhealthy_user);

        // Sanity check liquidation price math
        let lp = morpho_liquidation_price_e36(
            U256::from(2_700_000_000u64),
            1_000_000_000_000_000_000,
            lltv,
        );
        assert!(lp > price_3000);
        assert_eq!(oracle_price_scale(), WAD * WAD);
    }

    #[test]
    fn test_plan_morpho_liquidation_profitable() {
        let pool_store = make_deep_weth_usdc_store();
        let mut mstore = MorphoStore::default();
        let mid = B256::repeat_byte(0xBB);
        let lltv = U256::from(860_000_000_000_000_000u128);
        let price_3000 = U256::from(3000u64) * U256::from(10u64).pow(U256::from(24));

        let market = MorphoMarket {
            id: mid,
            loan_token: USDC,
            collateral_token: WETH,
            oracle: address!("2222222222222222222222222222222222222222"),
            irm: address!("3333333333333333333333333333333333333333"),
            lltv,
            total_borrow_assets: 100_000_000_000,
            total_borrow_shares: 100_000_000_000,
            last_update: 0,
            oracle_price_e36: price_3000,
        };
        mstore.upsert_market(market.clone());

        let borrower = address!("cccccccccccccccccccccccccccccccccccccccc");
        // 1 WETH 抵押，借 2700 USDC（已跌破 86% LLTV，可扣押约 0.939 WETH，DEX 卖出约 2806 USDC -> 毛利 ~106 USDC ≈ 0.035 ETH）
        mstore.upsert_position(mid, borrower, 2_700_000_000, 1_000_000_000_000_000_000);
        let pos = mstore.find_liquidatable_in_market(mid).pop().unwrap();

        let params = PlanParams {
            base_fee_wei: 5_000_000,
            l1_data_fee_wei: 5_000_000_000_000,
            estimated_gas_units: 350_000,
            max_priority_fee_wei: 50_000_000_000,
            liq_bribe_bps: 7500,
            min_profit_wei: U256::from(500_000_000_000_000u64), // 0.0005 ETH
        };

        let plan = plan_morpho_liquidation(&pool_store, &market, &pos, params)
            .expect("should generate profitable Morpho liquidation plan");
        assert_eq!(plan.protocol, LendingProtocol::MorphoBlue);
        assert_eq!(plan.hops.len(), 1);
        assert!(plan.gross_profit_debt > U256::from(80_000_000u64)); // > 80 USDC
        assert!(plan.net_profit_eth_wei > params.min_profit_wei);
    }

    #[test]
    fn test_plan_aave_v3_liquidation_and_close_factor() {
        let pool_store = make_deep_weth_usdc_store();
        let mut aave_store = AaveStore::default();

        let weth_res = AaveReserveInfo {
            asset: WETH,
            decimals: 18,
            liquidation_bonus_bps: 10_500, // 5% bonus
            liquidation_threshold_bps: 8250,
            usage_as_collateral_enabled: true,
            is_active: true,
            is_frozen: false,
            price_base: U256::from(300_000_000_000u64), // $3000 (8 dec)
        };
        let usdc_res = AaveReserveInfo {
            asset: USDC,
            decimals: 6,
            liquidation_bonus_bps: 10_500,
            liquidation_threshold_bps: 7800,
            usage_as_collateral_enabled: true,
            is_active: true,
            is_frozen: false,
            price_base: U256::from(100_000_000u64), // $1 (8 dec)
        };
        aave_store.upsert_reserve(LendingProtocol::AaveV3, weth_res.clone());
        aave_store.upsert_reserve(LendingProtocol::AaveV3, usdc_res.clone());

        // HF = 0.97 (>= 0.95) 且总债务 $5000 (>= $2000) => 50% close factor
        let max_50 = aave_max_debt_to_cover(
            U256::from(5_000_000_000u64),
            U256::from(970_000_000_000_000_000u128),
            U256::from(500_000_000_000u64),
        );
        assert_eq!(max_50, U256::from(2_500_000_000u64));

        // 校验扣押抵押品公式：2500 USDC * 1.05 / 3000 = 0.875 WETH
        let seized = aave_seized_collateral(
            max_50,
            &usdc_res,
            &weth_res,
            U256::from(2_000_000_000_000_000_000u128),
        );
        assert_eq!(seized, U256::from(875_000_000_000_000_000u128));

        let user = AaveUserPosition {
            protocol: LendingProtocol::AaveV3,
            pool: address!("A238Dd80C259a72e81d7e4664a9801593F98d1c5"),
            borrower: address!("dddddddddddddddddddddddddddddddddddddddd"),
            health_factor: U256::from(970_000_000_000_000_000u128),
            total_collateral_base: U256::from(600_000_000_000u64),
            total_debt_base: U256::from(500_000_000_000u64),
            collaterals: vec![(WETH, U256::from(2_000_000_000_000_000_000u128))],
            debts: vec![(USDC, U256::from(5_000_000_000u64))],
        };

        let params = PlanParams {
            base_fee_wei: 5_000_000,
            l1_data_fee_wei: 5_000_000_000_000,
            estimated_gas_units: 380_000,
            max_priority_fee_wei: 50_000_000_000,
            liq_bribe_bps: 7500,
            min_profit_wei: U256::from(500_000_000_000_000u64),
        };

        let plan = plan_aave_liquidation(&pool_store, &aave_store, &user, params)
            .expect("should generate profitable Aave V3 liquidation plan");
        assert_eq!(plan.protocol, LendingProtocol::AaveV3);
        assert_eq!(plan.hops.len(), 1);
        assert!(plan.gross_profit_debt > U256::from(100_000_000u64)); // > 100 USDC
        assert!(plan.net_profit_eth_wei > params.min_profit_wei);
    }
}
