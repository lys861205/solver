// SPDX-License-Identifier: MIT
pragma solidity ^0.8.28;

interface IERC20 {
    function balanceOf(address account) external view returns (uint256);
    function allowance(address owner, address spender) external view returns (uint256);
    function transfer(address to, uint256 amount) external returns (bool);
    function approve(address spender, uint256 amount) external returns (bool);
}

interface IWETH is IERC20 {
    function deposit() external payable;
    function withdraw(uint256 wad) external;
}

interface IUniswapV2Pair {
    function getReserves() external view returns (uint112 reserve0, uint112 reserve1, uint32 blockTimestampLast);
    function swap(uint256 amount0Out, uint256 amount1Out, address to, bytes calldata data) external;
}

interface IAerodromeV2Pool {
    function getAmountOut(uint256 amountIn, address tokenIn) external view returns (uint256);
    function swap(uint256 amount0Out, uint256 amount1Out, address to, bytes calldata data) external;
}

interface IUniswapV3Pool {
    function swap(
        address recipient,
        bool zeroForOne,
        int256 amountSpecified,
        uint160 sqrtPriceLimitX96,
        bytes calldata data
    ) external returns (int256 amount0, int256 amount1);
}

struct V4PoolKey {
    address currency0;
    address currency1;
    uint24 fee;
    int24 tickSpacing;
    address hooks;
}

struct V4SwapParams {
    bool zeroForOne;
    int256 amountSpecified;
    uint160 sqrtPriceLimitX96;
}

interface IPoolManager {
    function unlock(bytes calldata data) external returns (bytes memory);
    function swap(V4PoolKey memory key, V4SwapParams memory params, bytes calldata hookData)
        external
        returns (int256 swapDelta);
    function take(address currency, address to, uint256 amount) external;
    function sync(address currency) external;
    function settle() external payable returns (uint256 paid);
}

/// @notice Morpho Blue 市场参数结构体（与 IMorpho.MarketParams ABI 完全一致）
struct MorphoMarketParams {
    address loanToken;
    address collateralToken;
    address oracle;
    address irm;
    uint256 lltv;
}

interface IMorpho {
    function liquidate(
        MorphoMarketParams memory marketParams,
        address borrower,
        uint256 seizedAssets,
        uint256 repaidShares,
        bytes memory data
    ) external returns (uint256, uint256);

    function flashLoan(address token, uint256 assets, bytes calldata data) external;
}

interface IAaveV3Pool {
    function liquidationCall(
        address collateralAsset,
        address debtAsset,
        address user,
        uint256 debtToCover,
        bool receiveAToken
    ) external;

    function getUserAccountData(address user)
        external
        view
        returns (
            uint256 totalCollateralBase,
            uint256 totalDebtBase,
            uint256 availableBorrowsBase,
            uint256 currentLiquidationThreshold,
            uint256 ltv,
            uint256 healthFactor
        );
}

/// @title LiqExecutor
/// @notice Base 主网 100% 零本金纯链上原子清算执行合约（独立部署，与 ArbExecutor 隔离）：
///         1) Morpho Blue 原生回调清算（`onMorphoLiquidate` 零闪电贷费 + 41B/跳紧凑 DEX 变现）
///         2) Aave V3 / Seamless 原子清算（Morpho Blue 0% 费率 `flashLoan` + HF 前置早退 + 41B/跳紧凑 DEX 变现）
///         兼容 Uniswap V2/V3/V4、Aerodrome V2/CL、PancakeV3、SushiV3。
contract LiqExecutor {
    uint160 internal constant MIN_SQRT_RATIO_PLUS_ONE = 4295128740;
    uint160 internal constant MAX_SQRT_RATIO_MINUS_ONE =
        1461446703485210103287273052203988822378723970341;

    uint8 public constant PROTOCOL_UNI_V2 = 0;
    uint8 public constant PROTOCOL_UNI_V3 = 1; // UniV3 / AeroCL / PancakeV3 / SushiV3
    uint8 public constant PROTOCOL_AERO_V2 = 2;
    uint8 public constant PROTOCOL_UNI_V4 = 3;

    uint8 public constant LENDING_MORPHO_BLUE = 1;
    uint8 public constant LENDING_AAVE_V3 = 2; // Aave V3 & Seamless Protocol

    /// @dev 紧凑二进制路由每跳固定 41 字节：[pool(20B) | flags(1B: bit0=zeroForOne, bits1..7=protocol) | tokenOut(20B)]
    uint256 internal constant PACKED_STEP_SIZE = 41;
    uint256 internal constant HEALTH_FACTOR_ONE = 1e18;

    /// @notice Base 官方核心协议地址（构造函数自动配置默认白名单）
    address public constant BASE_MORPHO_BLUE = 0xBBBBBbbBBb9cC5e90e3b3Af64bdAF62C37EEFFCb;
    address public constant BASE_AAVE_V3_POOL = 0xA238Dd80C259a72e81d7e4664a9801593F98d1c5;
    address public constant BASE_SEAMLESS_POOL = 0x8F44Fd754285aa6A2b8B9B97739B79746e0475a7;
    address public constant BASE_UNISWAP_V4_POOL_MANAGER =
        0x498581fF718922c3f8e6A244956aF099B2652b2b;

    address public owner;
    address public pendingOwner;
    address public operator;
    address public profitRecipient;
    address public morphoBlue;
    address public v4PoolManager;

    mapping(address => bool) public allowedOperators;
    mapping(address => bool) public allowedLendingPools;

    // EIP-1153 Transient Storage 回调锁与上下文（防恶意回调、零持久 SSTORE 开销）
    address private transient _activeMorpho;
    uint8 private transient _morphoMode; // 1 = onMorphoLiquidate, 2 = onMorphoFlashLoan (Aave V3 / Seamless)
    bytes32 private transient _cbDataHash;
    address private transient _cbLendingPool;
    address private transient _cbBorrower;
    address private transient _cbCollateral;
    address private transient _cbDebt;
    uint256 private transient _cbColBalBefore;
    uint256 private transient _cbMinProfit;
    uint256 private transient _cbDebtCovered;

    address private transient _activeNestedV3Pool;
    address private transient _activeNestedTokenIn;
    uint256 private transient _activeNestedMaxPay;
    address private transient _activeV4Manager;
    bool private transient _inV4Unlock;

    error Unauthorized();
    error InvalidParams();
    error InvalidCallback();
    error Expired(uint256 currentBlock, uint256 maxBlockNumber);
    error PositionHealthy(uint256 healthFactor);
    error NothingSeized();
    error InsufficientProfit(uint256 actualProfit, uint256 minProfit);
    error TransferFailed();

    event LiquidationExecuted(
        uint8 indexed lendingProtocol,
        address indexed lendingPool,
        address indexed borrower,
        address collateralAsset,
        address debtAsset,
        uint256 debtCovered,
        uint256 profit
    );
    event OperatorUpdated(address indexed previousOperator, address indexed newOperator);
    event AllowedOperatorUpdated(address indexed operator, bool allowed);
    event AllowedLendingPoolUpdated(address indexed lendingPool, bool allowed);
    event ProfitRecipientUpdated(address indexed previousRecipient, address indexed newRecipient);
    event MorphoBlueUpdated(address indexed previousMorpho, address indexed newMorpho);
    event V4PoolManagerUpdated(address indexed previousManager, address indexed newManager);
    event OwnershipTransferStarted(address indexed previousOwner, address indexed newOwner);
    event OwnershipTransferred(address indexed previousOwner, address indexed newOwner);

    modifier onlyOwner() {
        if (msg.sender != owner) revert Unauthorized();
        _;
    }

    modifier onlyOperator() {
        if (msg.sender != operator && msg.sender != owner && !allowedOperators[msg.sender]) {
            revert Unauthorized();
        }
        _;
    }

    constructor() {
        owner = msg.sender;
        operator = msg.sender;
        morphoBlue = BASE_MORPHO_BLUE;
        v4PoolManager = BASE_UNISWAP_V4_POOL_MANAGER;
        allowedLendingPools[BASE_AAVE_V3_POOL] = true;
        allowedLendingPools[BASE_SEAMLESS_POOL] = true;
        emit AllowedLendingPoolUpdated(BASE_AAVE_V3_POOL, true);
        emit AllowedLendingPoolUpdated(BASE_SEAMLESS_POOL, true);
    }

    // =========================================================================
    // 1. Morpho Blue 原生零本金原子清算（0% 闪电贷费，onMorphoLiquidate 回调变现）
    // =========================================================================

    /// @notice 执行 Morpho Blue 零本金原子清算
    /// @param marketParams Morpho 市场五元组
    /// @param borrower 被清算借款人地址
    /// @param seizedAssets 指定扣押抵押品数量（与 repaidShares 二选一，另一个传 0）
    /// @param repaidShares 指定偿还债务份额（与 seizedAssets 二选一，另一个传 0）
    /// @param packedSteps 41B/跳紧凑路由：将 `collateralToken` 兑换为 `loanToken`（若同币可传空）
    /// @param minProfit 以 `loanToken` 计价的最低净利润门槛
    /// @param maxBlockNumber 最大允许打包区块号（0 表示不限制）
    function executeMorphoLiquidation(
        MorphoMarketParams calldata marketParams,
        address borrower,
        uint256 seizedAssets,
        uint256 repaidShares,
        bytes calldata packedSteps,
        uint256 minProfit,
        uint64 maxBlockNumber
    ) external onlyOperator returns (uint256 profit) {
        if (maxBlockNumber != 0 && block.number > maxBlockNumber) {
            revert Expired(block.number, maxBlockNumber);
        }
        address morpho = morphoBlue;
        if (morpho == address(0) || borrower == address(0)) revert InvalidParams();
        if ((seizedAssets == 0) == (repaidShares == 0)) revert InvalidParams();

        address collateral = marketParams.collateralToken;
        address loan = marketParams.loanToken;
        _validateLiquidationSteps(collateral, loan, packedSteps);

        uint256 loanBalBefore = IERC20(loan).balanceOf(address(this));
        uint256 colBalBefore =
            collateral == loan ? loanBalBefore : IERC20(collateral).balanceOf(address(this));

        _activeMorpho = morpho;
        _morphoMode = 1;
        _cbDataHash = keccak256(packedSteps);
        _cbCollateral = collateral;
        _cbDebt = loan;
        _cbColBalBefore = colBalBefore;
        _cbMinProfit = minProfit;
        _cbDebtCovered = 0;

        IMorpho(morpho).liquidate(marketParams, borrower, seizedAssets, repaidShares, packedSteps);

        uint256 debtCovered = _cbDebtCovered;
        _clearMorphoTransient();

        profit = _finalizeProfitAndSweep(loan, loanBalBefore, minProfit);
        emit LiquidationExecuted(
            LENDING_MORPHO_BLUE, morpho, borrower, collateral, loan, debtCovered, profit
        );
    }

    /// @notice Morpho Blue 标准清算回调：先收到抵押品 -> 经 DEX 卖出 -> 授权 Morpho 扣回 `repaidAssets`
    function onMorphoLiquidate(uint256 repaidAssets, bytes calldata data) external {
        if (msg.sender != _activeMorpho || _morphoMode != 1) revert InvalidCallback();
        if (keccak256(data) != _cbDataHash) revert InvalidCallback();

        address collateral = _cbCollateral;
        address loan = _cbDebt;
        uint256 colNow = IERC20(collateral).balanceOf(address(this));
        uint256 colBefore = _cbColBalBefore;
        if (colNow <= colBefore) revert NothingSeized();
        uint256 seized;
        unchecked {
            seized = colNow - colBefore;
        }

        uint256 loanReceived = data.length == 0
            ? seized
            : _executeSwapStepsPackedWithToken(data, collateral, seized, false);

        uint256 minProfit = _cbMinProfit;
        if (loanReceived < repaidAssets + minProfit) {
            uint256 actualProfit = loanReceived > repaidAssets ? loanReceived - repaidAssets : 0;
            revert InsufficientProfit(actualProfit, minProfit);
        }

        _cbDebtCovered = repaidAssets;
        _safeApprove(loan, msg.sender, repaidAssets);
    }

    // =========================================================================
    // 2. Aave V3 / Seamless 零本金原子清算（Morpho Blue 0% 费率闪电贷驱动）
    // =========================================================================

    /// @notice 执行 Aave V3 或 Seamless Protocol 零本金原子清算
    /// @dev 入口先做 `getUserAccountData` 健康因子早退检查（被抢跑时 ~28k gas 快速 revert），
    ///      再通过 Morpho Blue 0% 费率 `flashLoan` 借入 `debtAsset` 完成清算与 DEX 变现。
    function executeAaveV3Liquidation(
        address lendingPool,
        address collateralAsset,
        address debtAsset,
        address borrower,
        uint256 debtToCover,
        bytes calldata packedSteps,
        uint256 minProfit,
        uint64 maxBlockNumber
    ) external onlyOperator returns (uint256 profit) {
        if (maxBlockNumber != 0 && block.number > maxBlockNumber) {
            revert Expired(block.number, maxBlockNumber);
        }
        if (!allowedLendingPools[lendingPool]) revert Unauthorized();
        address morpho = morphoBlue;
        if (morpho == address(0) || borrower == address(0) || debtToCover == 0) {
            revert InvalidParams();
        }
        _validateLiquidationSteps(collateralAsset, debtAsset, packedSteps);

        // 前置健康因子早退：若已被同行抢先清算至健康状态，跳过昂贵闪电贷直接退出
        (,,,,, uint256 hf) = IAaveV3Pool(lendingPool).getUserAccountData(borrower);
        if (hf >= HEALTH_FACTOR_ONE) {
            revert PositionHealthy(hf);
        }

        uint256 debtBalBefore = IERC20(debtAsset).balanceOf(address(this));

        _activeMorpho = morpho;
        _morphoMode = 2;
        _cbDataHash = keccak256(packedSteps);
        _cbLendingPool = lendingPool;
        _cbBorrower = borrower;
        _cbCollateral = collateralAsset;
        _cbDebt = debtAsset;
        _cbMinProfit = minProfit;
        _cbDebtCovered = 0;

        IMorpho(morpho).flashLoan(debtAsset, debtToCover, packedSteps);

        uint256 debtCovered = _cbDebtCovered;
        _clearMorphoTransient();

        profit = _finalizeProfitAndSweep(debtAsset, debtBalBefore, minProfit);
        emit LiquidationExecuted(
            LENDING_AAVE_V3, lendingPool, borrower, collateralAsset, debtAsset, debtCovered, profit
        );
    }

    /// @notice Morpho Blue 0% 费率闪电贷回调：清算 Aave V3 / Seamless -> DEX 卖出抵押品 -> 归还本金
    function onMorphoFlashLoan(uint256 assets, bytes calldata data) external {
        if (msg.sender != _activeMorpho || _morphoMode != 2) revert InvalidCallback();
        if (keccak256(data) != _cbDataHash) revert InvalidCallback();

        address lendingPool = _cbLendingPool;
        address borrower = _cbBorrower;
        address collateral = _cbCollateral;
        address debt = _cbDebt;

        uint256 debtBalBeforeCall = IERC20(debt).balanceOf(address(this));
        uint256 colBalBeforeCall =
            collateral == debt ? debtBalBeforeCall : IERC20(collateral).balanceOf(address(this));

        _safeApprove(debt, lendingPool, assets);
        IAaveV3Pool(lendingPool).liquidationCall(collateral, debt, borrower, assets, false);

        uint256 debtBalAfterCall = IERC20(debt).balanceOf(address(this));
        uint256 actualDebtUsed =
            debtBalBeforeCall > debtBalAfterCall ? debtBalBeforeCall - debtBalAfterCall : 0;
        // 若实际消耗少于借入额度，立即清零残留授权
        if (actualDebtUsed < assets) {
            _safeApprove(debt, lendingPool, 0);
        }

        uint256 unspentDebt = assets > actualDebtUsed ? assets - actualDebtUsed : 0;
        uint256 debtRecovered;

        if (collateral == debt) {
            if (debtBalAfterCall <= debtBalBeforeCall) revert NothingSeized();
            unchecked {
                debtRecovered = debtBalAfterCall - debtBalBeforeCall + assets;
            }
            actualDebtUsed = assets;
        } else {
            uint256 colBalAfterCall = IERC20(collateral).balanceOf(address(this));
            if (colBalAfterCall <= colBalBeforeCall) revert NothingSeized();
            uint256 seized;
            unchecked {
                seized = colBalAfterCall - colBalBeforeCall;
            }
            uint256 swappedDebt =
                _executeSwapStepsPackedWithToken(data, collateral, seized, false);
            debtRecovered = unspentDebt + swappedDebt;
        }

        uint256 minProfit = _cbMinProfit;
        if (debtRecovered < assets + minProfit) {
            uint256 actualProfit = debtRecovered > assets ? debtRecovered - assets : 0;
            revert InsufficientProfit(actualProfit, minProfit);
        }

        _cbDebtCovered = actualDebtUsed;
        _safeApprove(debt, msg.sender, assets);
    }

    // =========================================================================
    // 3. DEX 回调与 41B/跳紧凑路由执行引擎（与 ArbExecutor 编码 100% 兼容）
    // =========================================================================

    function uniswapV3SwapCallback(
        int256 amount0Delta,
        int256 amount1Delta,
        bytes calldata
    ) external {
        _handleNestedV3Callback(amount0Delta, amount1Delta);
    }

    function pancakeV3SwapCallback(
        int256 amount0Delta,
        int256 amount1Delta,
        bytes calldata
    ) external {
        _handleNestedV3Callback(amount0Delta, amount1Delta);
    }

    function _handleNestedV3Callback(int256 amount0Delta, int256 amount1Delta) internal {
        if (msg.sender != _activeNestedV3Pool) revert InvalidCallback();
        uint256 amountOwed = amount0Delta > 0 ? uint256(amount0Delta) : uint256(amount1Delta);
        uint256 maxPay = _activeNestedMaxPay;
        if (amountOwed == 0 || amountOwed > maxPay) revert InvalidCallback();
        unchecked {
            _activeNestedMaxPay = maxPay - amountOwed;
        }
        _safeTransfer(_activeNestedTokenIn, msg.sender, amountOwed);
    }

    function unlockCallback(bytes calldata data) external returns (bytes memory) {
        address mgr = _activeV4Manager;
        if (mgr == address(0) || msg.sender != mgr || !_inV4Unlock) revert InvalidCallback();
        (
            address poolMeta,
            bool zeroForOne,
            address tokenIn,
            address tokenOut,
            uint256 amountIn,
            address recipient
        ) = abi.decode(data, (address, bool, address, address, uint256, address));
        uint256 outAmt =
            _swapV4InsideUnlock(mgr, poolMeta, zeroForOne, tokenIn, tokenOut, amountIn, recipient);
        return abi.encode(outAmt);
    }

    function _validateLiquidationSteps(
        address collateral,
        address debt,
        bytes calldata packedSteps
    ) internal pure {
        if (collateral == address(0) || debt == address(0)) revert InvalidParams();
        if (collateral == debt) {
            if (packedSteps.length != 0) revert InvalidParams();
            return;
        }
        uint256 len = packedSteps.length;
        if (len < PACKED_STEP_SIZE || len % PACKED_STEP_SIZE != 0) revert InvalidParams();
        (,,, address lastTokenOut) = _decodePackedStep(packedSteps, len - PACKED_STEP_SIZE);
        if (lastTokenOut != debt) revert InvalidParams();
    }

    function _clearMorphoTransient() internal {
        _activeMorpho = address(0);
        _morphoMode = 0;
        _cbDataHash = bytes32(0);
        _cbLendingPool = address(0);
        _cbBorrower = address(0);
        _cbCollateral = address(0);
        _cbDebt = address(0);
        _cbColBalBefore = 0;
        _cbMinProfit = 0;
        _cbDebtCovered = 0;
    }

    function _executeSwapStepsPackedWithToken(
        bytes calldata remSteps,
        address tokenIn,
        uint256 currentAmount,
        bool firstStepPrefunded
    ) internal returns (uint256) {
        uint256 len = remSteps.length;
        bool prevSentDirect = firstStepPrefunded;
        for (uint256 offset = 0; offset < len;) {
            (address pool, uint8 protocol, bool zeroForOne, address tokenOut) =
                _decodePackedStep(remSteps, offset);

            uint256 nextOffset;
            unchecked {
                nextOffset = offset + PACKED_STEP_SIZE;
            }
            bool isLast = nextOffset == len;
            address recipient = address(this);
            bool sendDirectToNext = false;
            if (!isLast) {
                (address nextPool, uint8 nextProto,,) = _decodePackedStep(remSteps, nextOffset);
                if (nextProto == PROTOCOL_UNI_V2 || nextProto == PROTOCOL_AERO_V2) {
                    recipient = nextPool;
                    sendDirectToNext = true;
                }
            }

            uint256 outBefore = sendDirectToNext ? 0 : IERC20(tokenOut).balanceOf(address(this));

            uint256 directOut = _executeSingleHop(
                pool,
                protocol,
                zeroForOne,
                tokenIn,
                tokenOut,
                currentAmount,
                recipient,
                prevSentDirect,
                sendDirectToNext
            );

            if (sendDirectToNext) {
                if (directOut == 0) return 0;
                currentAmount = directOut;
            } else {
                uint256 outAfter = IERC20(tokenOut).balanceOf(address(this));
                if (outAfter <= outBefore) return 0;
                unchecked {
                    currentAmount = outAfter - outBefore;
                }
            }

            prevSentDirect = sendDirectToNext;
            offset = nextOffset;
            tokenIn = tokenOut;
        }
        return currentAmount;
    }

    function _executeSingleHop(
        address pool,
        uint8 protocol,
        bool zeroForOne,
        address tokenIn,
        address tokenOut,
        uint256 currentAmount,
        address recipient,
        bool prevSentDirect,
        bool needDirectOut
    ) internal returns (uint256 directOut) {
        if (protocol == PROTOCOL_UNI_V2) {
            uint256 amountOut = _quoteV2Out(pool, zeroForOne, currentAmount);
            if (!prevSentDirect) {
                _safeTransfer(tokenIn, pool, currentAmount);
            }
            (uint256 amount0Out, uint256 amount1Out) =
                zeroForOne ? (uint256(0), amountOut) : (amountOut, uint256(0));
            IUniswapV2Pair(pool).swap(amount0Out, amount1Out, recipient, "");
            directOut = amountOut;
        } else if (protocol == PROTOCOL_UNI_V3) {
            uint160 sqrtPriceLimit =
                zeroForOne ? MIN_SQRT_RATIO_PLUS_ONE : MAX_SQRT_RATIO_MINUS_ONE;
            _activeNestedV3Pool = pool;
            _activeNestedTokenIn = tokenIn;
            _activeNestedMaxPay = currentAmount;
            (int256 a0, int256 a1) = IUniswapV3Pool(pool).swap(
                recipient, zeroForOne, int256(currentAmount), sqrtPriceLimit, ""
            );
            _activeNestedV3Pool = address(0);
            _activeNestedTokenIn = address(0);
            _activeNestedMaxPay = 0;
            if (needDirectOut) {
                int256 outDelta = zeroForOne ? a1 : a0;
                if (outDelta < 0) {
                    directOut = uint256(-outDelta);
                }
            }
        } else if (protocol == PROTOCOL_AERO_V2) {
            uint256 amountOut = IAerodromeV2Pool(pool).getAmountOut(currentAmount, tokenIn);
            if (!prevSentDirect) {
                _safeTransfer(tokenIn, pool, currentAmount);
            }
            (uint256 amount0Out, uint256 amount1Out) =
                zeroForOne ? (uint256(0), amountOut) : (amountOut, uint256(0));
            IAerodromeV2Pool(pool).swap(amount0Out, amount1Out, recipient, "");
            directOut = amountOut;
        } else if (protocol == PROTOCOL_UNI_V4) {
            directOut = _executeV4SingleStep(
                pool, zeroForOne, tokenIn, tokenOut, currentAmount, recipient
            );
        } else {
            revert InvalidParams();
        }
    }

    function _executeV4SingleStep(
        address poolMeta,
        bool zeroForOne,
        address tokenIn,
        address tokenOut,
        uint256 currentAmount,
        address recipient
    ) internal returns (uint256) {
        address mgr = v4PoolManager;
        if (mgr == address(0)) revert InvalidParams();
        if (_inV4Unlock) {
            return _swapV4InsideUnlock(
                mgr, poolMeta, zeroForOne, tokenIn, tokenOut, currentAmount, recipient
            );
        }
        _activeV4Manager = mgr;
        _inV4Unlock = true;
        bytes memory ret = IPoolManager(mgr).unlock(
            abi.encode(poolMeta, zeroForOne, tokenIn, tokenOut, currentAmount, recipient)
        );
        _inV4Unlock = false;
        _activeV4Manager = address(0);
        return abi.decode(ret, (uint256));
    }

    function _swapV4InsideUnlock(
        address mgr,
        address poolMeta,
        bool zeroForOne,
        address tokenIn,
        address tokenOut,
        uint256 amountIn,
        address recipient
    ) internal returns (uint256 amountOut) {
        (uint24 fee, int24 tickSpacing, bool isNative0) = _unpackV4Meta(poolMeta);
        address currency0 = zeroForOne
            ? (isNative0 ? address(0) : tokenIn)
            : (isNative0 ? address(0) : tokenOut);
        address currency1 = zeroForOne ? tokenOut : tokenIn;

        int256 delta = IPoolManager(mgr).swap(
            V4PoolKey({
                currency0: currency0,
                currency1: currency1,
                fee: fee,
                tickSpacing: tickSpacing,
                hooks: address(0)
            }),
            V4SwapParams({
                zeroForOne: zeroForOne,
                amountSpecified: -int256(amountIn),
                sqrtPriceLimitX96: zeroForOne ? MIN_SQRT_RATIO_PLUS_ONE : MAX_SQRT_RATIO_MINUS_ONE
            }),
            ""
        );

        int128 a0;
        int128 a1;
        assembly ("memory-safe") {
            a0 := sar(128, delta)
            a1 := signextend(15, delta)
        }

        uint256 amountOwed;
        address owedCurrency;
        address outCurrency;
        if (zeroForOne) {
            if (a0 < 0 && a1 > 0) {
                amountOwed = uint256(-int256(a0));
                amountOut = uint256(int256(a1));
                owedCurrency = currency0;
                outCurrency = currency1;
            }
        } else {
            if (a1 < 0 && a0 > 0) {
                amountOwed = uint256(-int256(a1));
                amountOut = uint256(int256(a0));
                owedCurrency = currency1;
                outCurrency = currency0;
            }
        }
        if (amountOwed == 0 || amountOut == 0) return 0;

        if (owedCurrency == address(0)) {
            IWETH(tokenIn).withdraw(amountOwed);
            IPoolManager(mgr).settle{value: amountOwed}();
        } else {
            IPoolManager(mgr).sync(owedCurrency);
            _safeTransfer(owedCurrency, mgr, amountOwed);
            IPoolManager(mgr).settle();
        }

        if (outCurrency == address(0)) {
            IPoolManager(mgr).take(address(0), address(this), amountOut);
            IWETH(tokenOut).deposit{value: amountOut}();
            if (recipient != address(this)) {
                _safeTransfer(tokenOut, recipient, amountOut);
            }
        } else {
            IPoolManager(mgr).take(outCurrency, recipient, amountOut);
        }
    }

    function _unpackV4Meta(address packedMeta)
        internal
        pure
        returns (uint24 fee, int24 tickSpacing, bool isNative0)
    {
        uint160 raw = uint160(packedMeta);
        fee = uint24(raw >> 136);
        uint24 tsRaw = uint24(raw >> 112);
        tickSpacing = int24(tsRaw);
        isNative0 = ((raw >> 104) & 1) == 1;
    }

    function _finalizeProfitAndSweep(
        address token,
        uint256 balBefore,
        uint256 minProfit
    ) internal returns (uint256 profit) {
        uint256 balAfter = IERC20(token).balanceOf(address(this));
        if (balAfter <= balBefore) {
            revert InsufficientProfit(0, minProfit);
        }
        unchecked {
            profit = balAfter - balBefore;
        }
        if (profit < minProfit) {
            revert InsufficientProfit(profit, minProfit);
        }
        address recipient = profitRecipient;
        if (recipient != address(0) && recipient != address(this) && profit > 0) {
            _safeTransfer(token, recipient, profit);
        }
    }

    // =========================================================================
    // 4. Yul 底层辅助函数
    // =========================================================================

    function _decodePackedStep(
        bytes calldata buf,
        uint256 offset
    ) internal pure returns (address pool, uint8 protocol, bool zeroForOne, address tokenOut) {
        assembly ("memory-safe") {
            let base := add(buf.offset, offset)
            let w0 := calldataload(base)
            pool := shr(96, w0)
            let flags := and(shr(88, w0), 0xff)
            zeroForOne := and(flags, 1)
            protocol := shr(1, flags)
            tokenOut := shr(96, calldataload(add(base, 21)))
        }
    }

    function _quoteV2Out(
        address pair,
        bool zeroForOne,
        uint256 amountIn
    ) internal view returns (uint256 amountOut) {
        uint256 r0;
        uint256 r1;
        assembly ("memory-safe") {
            mstore(0x00, 0x0902f1ac00000000000000000000000000000000000000000000000000000000)
            if iszero(staticcall(gas(), pair, 0x00, 0x04, 0x00, 0x40)) {
                revert(0, 0)
            }
            r0 := mload(0x00)
            r1 := mload(0x20)
        }
        unchecked {
            (uint256 reserveIn, uint256 reserveOut) = zeroForOne ? (r0, r1) : (r1, r0);
            uint256 amountInWithFee = amountIn * 997;
            amountOut = (amountInWithFee * reserveOut) / (reserveIn * 1000 + amountInWithFee);
        }
    }

    function _safeTransfer(address token, address to, uint256 amount) internal {
        bool ok;
        assembly ("memory-safe") {
            let ptr := mload(0x40)
            mstore(ptr, 0xa9059cbb00000000000000000000000000000000000000000000000000000000)
            mstore(add(ptr, 0x04), to)
            mstore(add(ptr, 0x24), amount)
            ok := call(gas(), token, 0, ptr, 0x44, 0x00, 0x20)
            ok := and(ok, or(iszero(returndatasize()), eq(mload(0x00), 1)))
        }
        if (!ok) revert TransferFailed();
    }

    function _safeApprove(address token, address spender, uint256 amount) internal {
        bool ok;
        assembly ("memory-safe") {
            let ptr := mload(0x40)
            mstore(ptr, 0x095ea7b300000000000000000000000000000000000000000000000000000000)
            mstore(add(ptr, 0x04), spender)
            mstore(add(ptr, 0x24), amount)
            ok := call(gas(), token, 0, ptr, 0x44, 0x00, 0x20)
            ok := and(ok, or(iszero(returndatasize()), eq(mload(0x00), 1)))
        }
        if (ok) return;

        assembly ("memory-safe") {
            let ptr := mload(0x40)
            mstore(ptr, 0x095ea7b300000000000000000000000000000000000000000000000000000000)
            mstore(add(ptr, 0x04), spender)
            mstore(add(ptr, 0x24), 0)
            let ok0 := call(gas(), token, 0, ptr, 0x44, 0x00, 0x20)
            ok0 := and(ok0, or(iszero(returndatasize()), eq(mload(0x00), 1)))
            if ok0 {
                mstore(add(ptr, 0x24), amount)
                ok := call(gas(), token, 0, ptr, 0x44, 0x00, 0x20)
                ok := and(ok, or(iszero(returndatasize()), eq(mload(0x00), 1)))
            }
        }
        if (!ok) revert TransferFailed();
    }

    // =========================================================================
    // 5. Owner 管理接口
    // =========================================================================

    function withdrawToken(address token, address to) external onlyOwner {
        uint256 bal = IERC20(token).balanceOf(address(this));
        if (bal > 0) _safeTransfer(token, to, bal);
    }

    function withdrawTokens(address[] calldata tokens, address to) external onlyOwner {
        uint256 len = tokens.length;
        for (uint256 i = 0; i < len;) {
            address token = tokens[i];
            uint256 bal = IERC20(token).balanceOf(address(this));
            if (bal > 0) _safeTransfer(token, to, bal);
            unchecked {
                ++i;
            }
        }
    }

    function withdrawETH(address payable to) external onlyOwner {
        uint256 bal = address(this).balance;
        if (bal > 0) {
            (bool ok,) = to.call{value: bal}("");
            if (!ok) revert TransferFailed();
        }
    }

    function setOperator(address newOperator) external onlyOwner {
        emit OperatorUpdated(operator, newOperator);
        operator = newOperator;
    }

    function setAllowedOperator(address extraOperator, bool allowed) external onlyOwner {
        if (extraOperator == address(0)) revert InvalidParams();
        allowedOperators[extraOperator] = allowed;
        emit AllowedOperatorUpdated(extraOperator, allowed);
    }

    function setAllowedLendingPool(address lendingPool, bool allowed) external onlyOwner {
        if (lendingPool == address(0)) revert InvalidParams();
        allowedLendingPools[lendingPool] = allowed;
        emit AllowedLendingPoolUpdated(lendingPool, allowed);
    }

    function setMorphoBlue(address newMorpho) external onlyOwner {
        if (newMorpho == address(0)) revert InvalidParams();
        emit MorphoBlueUpdated(morphoBlue, newMorpho);
        morphoBlue = newMorpho;
    }

    function setV4PoolManager(address newManager) external onlyOwner {
        if (newManager == address(0)) revert InvalidParams();
        emit V4PoolManagerUpdated(v4PoolManager, newManager);
        v4PoolManager = newManager;
    }

    function setProfitRecipient(address newRecipient) external onlyOwner {
        emit ProfitRecipientUpdated(profitRecipient, newRecipient);
        profitRecipient = newRecipient;
    }

    function transferOwnership(address newOwner) external onlyOwner {
        if (newOwner == address(0)) revert Unauthorized();
        pendingOwner = newOwner;
        emit OwnershipTransferStarted(owner, newOwner);
    }

    function acceptOwnership() external {
        if (msg.sender != pendingOwner) revert Unauthorized();
        address prev = owner;
        owner = msg.sender;
        pendingOwner = address(0);
        emit OwnershipTransferred(prev, msg.sender);
    }

    receive() external payable {}
}
