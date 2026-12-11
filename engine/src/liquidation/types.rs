use alloy::primitives::{Address, B256, U256};
use alloy::sol;
use std::fmt;

use crate::strategy::graph::SwapHop;

/// Morpho Blue 官方定点数常量
pub const WAD: U256 = U256::from_limbs([1_000_000_000_000_000_000, 0, 0, 0]);
/// Morpho Blue 预言机价格缩放精度（1e36）
pub const ORACLE_PRICE_SCALE: U256 = U256::from_limbs([
    0xC097CE7BC90715B3, // low64 of 1e36 = 10^36
    0x0000000000000000,
    0,
    0,
]);

/// 运行期精确计算 10^36（避免手算十六进制字面量风险）
#[inline]
pub fn oracle_price_scale() -> U256 {
    WAD * WAD
}

sol! {
    #[sol(rpc)]
    interface IMorphoBlue {
        struct MarketParams {
            address loanToken;
            address collateralToken;
            address oracle;
            address irm;
            uint256 lltv;
        }

        function idToMarketParams(bytes32 id) external view returns (
            address loanToken,
            address collateralToken,
            address oracle,
            address irm,
            uint256 lltv
        );

        function market(bytes32 id) external view returns (
            uint128 totalSupplyAssets,
            uint128 totalSupplyShares,
            uint128 totalBorrowAssets,
            uint128 totalBorrowShares,
            uint128 lastUpdate,
            uint128 fee
        );

        function position(bytes32 id, address user) external view returns (
            uint256 supplyShares,
            uint128 borrowShares,
            uint128 collateral
        );

        event CreateMarket(bytes32 indexed id, MarketParams marketParams);
        event Borrow(
            bytes32 indexed id,
            address caller,
            address indexed onBehalf,
            address indexed receiver,
            uint256 assets,
            uint256 shares
        );
        event Repay(
            bytes32 indexed id,
            address indexed caller,
            address indexed onBehalf,
            uint256 assets,
            uint256 shares
        );
        event SupplyCollateral(
            bytes32 indexed id,
            address indexed caller,
            address indexed onBehalf,
            uint256 assets
        );
        event WithdrawCollateral(
            bytes32 indexed id,
            address caller,
            address indexed onBehalf,
            address indexed receiver,
            uint256 assets
        );
        event Liquidate(
            bytes32 indexed id,
            address indexed caller,
            address indexed borrower,
            uint256 repaidAssets,
            uint256 repaidShares,
            uint256 seizedAssets,
            uint256 badDebtAssets,
            uint256 badDebtShares
        );
    }

    #[sol(rpc)]
    interface IMorphoOracle {
        function price() external view returns (uint256);
    }

    #[sol(rpc)]
    interface IAaveV3Pool {
        function getReservesList() external view returns (address[] memory);

        function getUserAccountData(address user) external view returns (
            uint256 totalCollateralBase,
            uint256 totalDebtBase,
            uint256 availableBorrowsBase,
            uint256 currentLiquidationThreshold,
            uint256 ltv,
            uint256 healthFactor
        );

        event Borrow(
            address indexed reserve,
            address user,
            address indexed onBehalfOf,
            uint256 amount,
            uint8 interestRateMode,
            uint256 borrowRate,
            uint16 indexed referralCode
        );

        event Repay(
            address indexed reserve,
            address indexed user,
            address indexed repayer,
            uint256 amount,
            bool useATokens
        );

        event LiquidationCall(
            address indexed collateralAsset,
            address indexed debtAsset,
            address indexed user,
            uint256 debtToCover,
            uint256 liquidatedCollateralAmount,
            address liquidator,
            bool receiveAToken
        );
    }

    #[sol(rpc)]
    interface IAaveV3Oracle {
        function getAssetPrice(address asset) external view returns (uint256);
        function getAssetsPrices(address[] calldata assets) external view returns (uint256[] memory);
    }

    #[sol(rpc)]
    interface IAaveV3DataProvider {
        function getReserveConfigurationData(address asset) external view returns (
            uint256 decimals,
            uint256 ltv,
            uint256 liquidationThreshold,
            uint256 liquidationBonus,
            uint256 reserveFactor,
            bool usageAsCollateralEnabled,
            bool borrowingEnabled,
            bool stableBorrowRateEnabled,
            bool isActive,
            bool isFrozen
        );

        function getUserReserveData(address asset, address user) external view returns (
            uint256 currentATokenBalance,
            uint256 currentStableDebt,
            uint256 currentVariableDebt,
            uint256 principalStableDebt,
            uint256 scaledVariableDebt,
            uint256 stableBorrowRate,
            uint256 liquidityRate,
            uint40 stableRateLastUpdated,
            bool usageAsCollateralEnabled
        );
    }

    #[sol(rpc)]
    interface ILiqExecutor {
        struct MorphoMarketParams {
            address loanToken;
            address collateralToken;
            address oracle;
            address irm;
            uint256 lltv;
        }

        function executeMorphoLiquidation(
            MorphoMarketParams calldata marketParams,
            address borrower,
            uint256 seizedAssets,
            uint256 repaidShares,
            bytes calldata packedSteps,
            uint256 minProfit,
            uint64 maxBlockNumber
        ) external returns (uint256 profit);

        function executeAaveV3Liquidation(
            address lendingPool,
            address collateralAsset,
            address debtAsset,
            address borrower,
            uint256 debtToCover,
            bytes calldata packedSteps,
            uint256 minProfit,
            uint64 maxBlockNumber
        ) external returns (uint256 profit);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LendingProtocol {
    MorphoBlue,
    AaveV3,
    Seamless,
}

impl fmt::Display for LendingProtocol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LendingProtocol::MorphoBlue => write!(f, "MorphoBlue"),
            LendingProtocol::AaveV3 => write!(f, "AaveV3"),
            LendingProtocol::Seamless => write!(f, "Seamless"),
        }
    }
}

/// Morpho Blue 市场参数（纯 Rust 结构体，方便跨线程传递与序列化）
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MorphoMarket {
    pub id: B256,
    pub loan_token: Address,
    pub collateral_token: Address,
    pub oracle: Address,
    pub irm: Address,
    pub lltv: U256,
    pub total_borrow_assets: u128,
    pub total_borrow_shares: u128,
    pub last_update: u128,
    pub oracle_price_e36: U256,
}

impl MorphoMarket {
    pub fn to_sol_params(&self) -> ILiqExecutor::MorphoMarketParams {
        ILiqExecutor::MorphoMarketParams {
            loanToken: self.loan_token,
            collateralToken: self.collateral_token,
            oracle: self.oracle,
            irm: self.irm,
            lltv: self.lltv,
        }
    }
}

/// Morpho Blue 借款人仓位
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MorphoPosition {
    pub market_id: B256,
    pub borrower: Address,
    pub borrow_shares: u128,
    pub collateral: u128,
    /// 预计算的破产预言机价格（1e36 精度）：当 `oracle_price_e36 < liquidation_price_e36` 时可清算
    pub liquidation_price_e36: U256,
}

/// Aave V3 / Seamless 储备元数据
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AaveReserveInfo {
    pub asset: Address,
    pub decimals: u8,
    /// 例如 10500 表示 5% 清算奖励
    pub liquidation_bonus_bps: u64,
    pub liquidation_threshold_bps: u64,
    pub usage_as_collateral_enabled: bool,
    pub is_active: bool,
    pub is_frozen: bool,
    /// AaveOracle 价格（8 decimals USD）
    pub price_base: U256,
}

/// Aave V3 / Seamless 单个用户的抵押/债务详情
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AaveUserPosition {
    pub protocol: LendingProtocol,
    pub pool: Address,
    pub borrower: Address,
    pub health_factor: U256,
    pub total_collateral_base: U256,
    pub total_debt_base: U256,
    /// `(asset, aTokenBalance)`（仅保留开启抵押且余额 > 0 的资产）
    pub collaterals: Vec<(Address, U256)>,
    /// `(asset, totalDebt)`（variable + stable > 0）
    pub debts: Vec<(Address, U256)>,
}

/// 清算目标指令（Morpho 或 Aave V3/Seamless）
#[derive(Debug, Clone)]
pub enum LiquidationTarget {
    Morpho {
        market: MorphoMarket,
        borrower: Address,
        seized_assets: U256,
        repaid_shares: U256,
    },
    AaveV3 {
        protocol: LendingProtocol,
        lending_pool: Address,
        borrower: Address,
        collateral_asset: Address,
        debt_asset: Address,
        debt_to_cover: U256,
    },
}

/// 经过 DEX 路由与部分清算三分寻优后的可执行清算计划
#[derive(Debug, Clone)]
pub struct LiquidationPlan {
    pub protocol: LendingProtocol,
    pub target: LiquidationTarget,
    pub borrower: Address,
    pub collateral_token: Address,
    pub debt_token: Address,
    /// 预计偿还的债务数量（以 debt_token 最小单位计）
    pub debt_to_cover: U256,
    /// 预计扣押的抵押品数量（以 collateral_token 最小单位计）
    pub expected_seized: U256,
    /// collateral_token -> debt_token 的最优 DEX 变现路径（同币为空）
    pub hops: Vec<SwapHop>,
    /// 预计 DEX 变现产出（debt_token）
    pub expected_dex_out: U256,
    /// 以 debt_token 计价的毛利（expected_dex_out - debt_to_cover）
    pub gross_profit_debt: U256,
    /// 折算成 WETH wei 的毛利
    pub estimated_gross_eth_wei: U256,
    /// 结合 Gas 与动态 Priority Fee 后的预估总 Gas 成本（wei）
    pub estimated_gas_cost_wei: U256,
    /// 动态竞价 Priority Fee（wei）
    pub priority_fee_wei: u128,
    /// 扣除全口径 Gas 后的预估 WETH 净利润（wei）
    pub net_profit_eth_wei: U256,
    /// 合约级 minProfit 兜底门槛（以 debt_token 计价）
    pub min_profit_debt: U256,
}
