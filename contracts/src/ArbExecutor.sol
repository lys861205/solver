// SPDX-License-Identifier: MIT
pragma solidity ^0.8.28;

interface IERC20 {
    function balanceOf(address account) external view returns (uint256);
    function transfer(address to, uint256 amount) external returns (bool);
    function approve(address spender, uint256 amount) external returns (bool);
    function transferFrom(address from, address to, uint256 amount) external returns (bool);
}

interface IWETH is IERC20 {
    function withdraw(uint256 wad) external;
}

interface IUniswapV2Pair {
    function token0() external view returns (address);
    function token1() external view returns (address);
    function getReserves() external view returns (uint112 reserve0, uint112 reserve1, uint32 blockTimestampLast);
    function swap(uint256 amount0Out, uint256 amount1Out, address to, bytes calldata data) external;
}

interface IAerodromeV2Pool {
    function getAmountOut(uint256 amountIn, address tokenIn) external view returns (uint256);
    function swap(uint256 amount0Out, uint256 amount1Out, address to, bytes calldata data) external;
}

interface IUniswapV3Pool {
    function token0() external view returns (address);
    function token1() external view returns (address);
    function swap(
        address recipient,
        bool zeroForOne,
        int256 amountSpecified,
        uint160 sqrtPriceLimitX96,
        bytes calldata data
    ) external returns (int256 amount0, int256 amount1);
}

/// @notice UniswapX Reactor 标准结构体与接口（兼容 Base PriorityOrderReactor）
struct SignedOrder {
    bytes order;
    bytes sig;
}

struct InputToken {
    address token;
    uint256 amount;
    uint256 maxAmount;
}

struct OutputToken {
    address token;
    uint256 amount;
    address recipient;
}

struct OrderInfo {
    address reactor;
    address swapper;
    uint256 nonce;
    uint256 deadline;
    address additionalValidationContract;
    bytes additionalValidationData;
}

struct ResolvedOrder {
    OrderInfo info;
    InputToken input;
    OutputToken[] outputs;
    bytes sig;
    bytes32 hash;
}

interface IReactor {
    function executeWithCallback(SignedOrder calldata order, bytes calldata callbackData) external payable;
}

/// @title ArbExecutor
/// @notice 极致低 Gas 双引擎原子执行合约（EIP-1153 瞬态锁 + Yul 零扩容内联 + 41B/跳紧凑位打包 Calldata）：
///         1) DEX 零本金 Flash Swap 原子套利（`executeArbPacked` / `executeBatchArbPacked` + 向后兼容结构体入口）
///         2) UniswapX 零本金用户意图吃单（支持 ERC20 与原生 ETH `address(0)` 输出 + `maxBlockNumber` 保护）
contract ArbExecutor {
    // Uniswap V3 价格边界常量（与 TickMath 一致）
    uint160 internal constant MIN_SQRT_RATIO_PLUS_ONE = 4295128740;
    uint160 internal constant MAX_SQRT_RATIO_MINUS_ONE =
        1461446703485210103287273052203988822378723970341;

    uint8 public constant PROTOCOL_UNI_V2 = 0;
    uint8 public constant PROTOCOL_UNI_V3 = 1; // 同时兼容 Uniswap V3 / Aerodrome Slipstream CL / PancakeV3 / SushiV3
    uint8 public constant PROTOCOL_AERO_V2 = 2;

    /// @dev 紧凑二进制路由每跳固定 41 字节：[pool(20B) | flags(1B: bit0=zeroForOne, bits1..7=protocol) | tokenOut(20B)]
    uint256 internal constant PACKED_STEP_SIZE = 41;
    /// @dev 紧凑回调头部固定 104 字节：[baseToken(20B) | nextTokenIn(20B) | amountOwed(32B) | minProfit(32B)]
    uint256 internal constant PACKED_CB_HEADER = 104;

    struct SwapStep {
        address pool;
        uint8 protocol; // 0 = UniV2, 1 = UniV3/AeroCL/PancakeV3/SushiV3, 2 = AeroV2 (Volatile & Stable)
        bool zeroForOne;
        address tokenIn;
        address tokenOut;
    }

    struct ArbParams {
        SwapStep[] steps;
        uint256 amountIn;
        uint256 minProfit;
    }

    struct PackedArbParams {
        address baseToken;
        bytes packedSteps;
        uint256 amountIn;
        uint256 minProfit;
    }

    /// @notice Base 官方 UniswapX PriorityOrderReactor（构造函数默认加入白名单）
    address public constant BASE_PRIORITY_ORDER_REACTOR =
        0x000000001Ec5656dcdB24D90DFa42742738De729;

    address public owner;
    address public pendingOwner;
    address public operator;
    /// @notice 可选利润自动归集地址（非 0 且非本合约时，每次盈利后直接将净利润转至冷钱包，合约零余额留存）
    address public profitRecipient;
    /// @notice 允许 `fillUniswapX` 调用的 Reactor 白名单（仅 Owner 可配置，杜绝热钱包泄露后传入恶意 Reactor 盗币）
    mapping(address => bool) public allowedReactors;

    // EIP-1153 Transient Storage 回调防伪装锁与嵌套额度上限（Cancun/Base 原生支持，每次读写仅 ~100 gas）
    address private transient _activeFlashPool;
    address private transient _activeNestedV3Pool;
    address private transient _activeNestedTokenIn;
    uint256 private transient _activeNestedMaxPay;
    uint256 private transient _activeFlashOutBefore;
    address private transient _activeReactor;
    uint8 private transient _callbackMode; // 0 = legacy SwapStep[], 1 = compact packed bytes

    error Unauthorized();
    error InvalidSteps();
    error InvalidCallback();
    error InsufficientProfit(uint256 actualProfit, uint256 minProfit);
    error Expired(uint256 currentBlock, uint256 maxBlockNumber);
    error TransferFailed();

    event ArbitrageExecuted(address indexed baseToken, uint256 amountIn, uint256 profit);
    event IntentFilled(address indexed profitToken, uint256 profit);
    event OperatorUpdated(address indexed previousOperator, address indexed newOperator);
    event ProfitRecipientUpdated(address indexed previousRecipient, address indexed newRecipient);
    event ReactorAllowedUpdated(address indexed reactor, bool allowed);
    event OwnershipTransferStarted(address indexed previousOwner, address indexed newOwner);
    event OwnershipTransferred(address indexed previousOwner, address indexed newOwner);

    modifier onlyOwner() {
        if (msg.sender != owner) revert Unauthorized();
        _;
    }

    modifier onlyOperator() {
        if (msg.sender != operator && msg.sender != owner) revert Unauthorized();
        _;
    }

    constructor() {
        owner = msg.sender;
        operator = msg.sender;
        allowedReactors[BASE_PRIORITY_ORDER_REACTOR] = true;
        emit ReactorAllowedUpdated(BASE_PRIORITY_ORDER_REACTOR, true);
    }

    // =========================================================================
    // 引擎 A（极速紧凑通道）：41B/跳紧凑位打包 Calldata + Yul 零堆分配回调
    // =========================================================================

    /// @notice 极简低 Gas 零本金原子套利入口（41B/跳紧凑编码 + 实盘余额增量校验，防伪造池绕过）
    /// @param baseToken 起点/终点本位币地址
    /// @param packedSteps 连续 41B/跳二进制编码：`[pool(20B) | flags(1B) | tokenOut(20B)] * N` (N >= 2)
    /// @param amountIn 第 0 跳输入数量（以 `baseToken` 计价）
    /// @param minProfit 最低净利润（以 `baseToken` 计价，须包含全口径 Gas + 净利底线）
    /// @param maxBlockNumber 最大允许打包区块号（0 表示不限制）
    function executeArbPacked(
        address baseToken,
        bytes calldata packedSteps,
        uint256 amountIn,
        uint256 minProfit,
        uint64 maxBlockNumber
    ) external onlyOperator returns (uint256 profit) {
        if (maxBlockNumber != 0 && block.number > maxBlockNumber) {
            revert Expired(block.number, maxBlockNumber);
        }
        profit = _executeArbPackedInternal(baseToken, packedSteps, amountIn, minProfit);
    }

    /// @notice 仅限本合约内部 `try/catch` 自调用，用于批量套利子项失败隔离
    function executePackedSingleSelf(
        address baseToken,
        bytes calldata packedSteps,
        uint256 amountIn,
        uint256 minProfit
    ) external returns (uint256 profit) {
        if (msg.sender != address(this)) revert Unauthorized();
        profit = _executeArbPackedInternal(baseToken, packedSteps, amountIn, minProfit);
    }

    /// @notice 极简低 Gas 批量套利入口（内置 `try/catch` 隔离：单条子路径被抢不影响其余大肉单成交，全败则整体 Revert）
    function executeBatchArbPacked(
        PackedArbParams[] calldata batch,
        uint64 maxBlockNumber
    ) external onlyOperator returns (uint256[] memory profits) {
        if (maxBlockNumber != 0 && block.number > maxBlockNumber) {
            revert Expired(block.number, maxBlockNumber);
        }
        uint256 len = batch.length;
        if (len == 0) revert InvalidSteps();
        profits = new uint256[](len);
        uint256 succeeded = 0;
        for (uint256 i = 0; i < len;) {
            PackedArbParams calldata item = batch[i];
            try this.executePackedSingleSelf(
                item.baseToken, item.packedSteps, item.amountIn, item.minProfit
            ) returns (uint256 p) {
                profits[i] = p;
                unchecked {
                    ++succeeded;
                }
            } catch {
                profits[i] = 0;
            }
            unchecked {
                ++i;
            }
        }
        if (succeeded == 0) revert InsufficientProfit(0, 1);
    }

    function _executeArbPackedInternal(
        address baseToken,
        bytes calldata packedSteps,
        uint256 amountIn,
        uint256 minProfit
    ) internal returns (uint256 profit) {
        uint256 stepsLen = packedSteps.length;
        if (amountIn == 0 || stepsLen < PACKED_STEP_SIZE * 2 || stepsLen % PACKED_STEP_SIZE != 0) {
            revert InvalidSteps();
        }

        // 解码第 0 跳与末跳校验（零内存分配）
        (address firstPool, uint8 firstProto, bool firstZfo, address firstTokenOut) =
            _decodePackedStep(packedSteps, 0);
        (,,, address lastTokenOut) = _decodePackedStep(packedSteps, stepsLen - PACKED_STEP_SIZE);
        if (lastTokenOut != baseToken || firstTokenOut == baseToken) revert InvalidSteps();

        uint256 baseBalBefore = IERC20(baseToken).balanceOf(address(this));
        uint256 firstOutBefore = IERC20(firstTokenOut).balanceOf(address(this));

        // 紧凑回调负载：[baseToken(20B) | firstTokenOut(20B) | amountIn(32B) | minProfit(32B) | remainingSteps]
        bytes memory callbackData = abi.encodePacked(
            baseToken, firstTokenOut, amountIn, minProfit, packedSteps[PACKED_STEP_SIZE:]
        );

        _activeFlashPool = firstPool;
        _activeFlashOutBefore = firstOutBefore;
        _callbackMode = 1;

        if (firstProto == PROTOCOL_UNI_V2) {
            uint256 firstOut = _quoteV2Out(firstPool, firstZfo, amountIn);
            (uint256 amount0Out, uint256 amount1Out) =
                firstZfo ? (uint256(0), firstOut) : (firstOut, uint256(0));
            IUniswapV2Pair(firstPool).swap(amount0Out, amount1Out, address(this), callbackData);
        } else if (firstProto == PROTOCOL_UNI_V3) {
            uint160 sqrtPriceLimit =
                firstZfo ? MIN_SQRT_RATIO_PLUS_ONE : MAX_SQRT_RATIO_MINUS_ONE;
            IUniswapV3Pool(firstPool).swap(
                address(this), firstZfo, int256(amountIn), sqrtPriceLimit, callbackData
            );
        } else if (firstProto == PROTOCOL_AERO_V2) {
            uint256 firstOut = IAerodromeV2Pool(firstPool).getAmountOut(amountIn, baseToken);
            (uint256 amount0Out, uint256 amount1Out) =
                firstZfo ? (uint256(0), firstOut) : (firstOut, uint256(0));
            IAerodromeV2Pool(firstPool).swap(amount0Out, amount1Out, address(this), callbackData);
        } else {
            revert InvalidSteps();
        }

        _activeFlashPool = address(0);
        _activeFlashOutBefore = 0;
        _callbackMode = 0;

        uint256 baseBalAfter = IERC20(baseToken).balanceOf(address(this));
        if (baseBalAfter <= baseBalBefore) {
            revert InsufficientProfit(0, minProfit);
        }
        unchecked {
            profit = baseBalAfter - baseBalBefore;
        }
        if (profit < minProfit) {
            revert InsufficientProfit(profit, minProfit);
        }

        _maybeSweepProfit(baseToken, profit);
        emit ArbitrageExecuted(baseToken, amountIn, profit);
    }

    // =========================================================================
    // 引擎 A（标准结构体入口，向后兼容）
    // =========================================================================

    /// @notice 零本金原子套利入口：自动从第 0 跳池子发起 Flash Swap，完成后续跳数后归还本金并校验真实余额净增
    /// @param maxBlockNumber 最大允许打包区块号（0 表示不限制；防止交易延迟上链踩坑）
    function executeArb(
        SwapStep[] calldata steps,
        uint256 amountIn,
        uint256 minProfit,
        uint256 maxBlockNumber
    ) external onlyOperator returns (uint256 profit) {
        if (maxBlockNumber != 0 && block.number > maxBlockNumber) {
            revert Expired(block.number, maxBlockNumber);
        }
        profit = _executeArbInternal(steps, amountIn, minProfit);
    }

    /// @notice 仅限本合约内部 `try/catch` 自调用，用于批量套利子项失败隔离
    function executeSingleSelf(
        SwapStep[] calldata steps,
        uint256 amountIn,
        uint256 minProfit
    ) external returns (uint256 profit) {
        if (msg.sender != address(this)) revert Unauthorized();
        profit = _executeArbInternal(steps, amountIn, minProfit);
    }

    /// @notice 单笔交易批量执行多条不冲突套利闭环（内置 `try/catch` 隔离：单条被抢不影响其余成交，全败整体 Revert）
    function executeBatchArb(
        ArbParams[] calldata batch,
        uint256 maxBlockNumber
    ) external onlyOperator returns (uint256[] memory profits) {
        if (maxBlockNumber != 0 && block.number > maxBlockNumber) {
            revert Expired(block.number, maxBlockNumber);
        }
        uint256 len = batch.length;
        if (len == 0) revert InvalidSteps();
        profits = new uint256[](len);
        uint256 succeeded = 0;
        for (uint256 i = 0; i < len;) {
            try this.executeSingleSelf(batch[i].steps, batch[i].amountIn, batch[i].minProfit)
                returns (uint256 p)
            {
                profits[i] = p;
                unchecked {
                    ++succeeded;
                }
            } catch {
                profits[i] = 0;
            }
            unchecked {
                ++i;
            }
        }
        if (succeeded == 0) revert InsufficientProfit(0, 1);
    }

    function _executeArbInternal(
        SwapStep[] calldata steps,
        uint256 amountIn,
        uint256 minProfit
    ) internal returns (uint256 profit) {
        if (steps.length < 2 || amountIn == 0) revert InvalidSteps();
        address baseToken = steps[0].tokenIn;
        if (steps[steps.length - 1].tokenOut != baseToken || steps[0].tokenOut == baseToken) {
            revert InvalidSteps();
        }

        uint256 baseBalBefore = IERC20(baseToken).balanceOf(address(this));
        uint256 firstOutBefore = IERC20(steps[0].tokenOut).balanceOf(address(this));

        SwapStep calldata first = steps[0];
        bytes memory callbackData = abi.encode(steps, amountIn, minProfit);

        _activeFlashPool = first.pool;
        _activeFlashOutBefore = firstOutBefore;
        _callbackMode = 0;

        if (first.protocol == PROTOCOL_UNI_V2) {
            uint256 firstOut = _quoteV2Out(first.pool, first.zeroForOne, amountIn);
            (uint256 amount0Out, uint256 amount1Out) =
                first.zeroForOne ? (uint256(0), firstOut) : (firstOut, uint256(0));
            IUniswapV2Pair(first.pool).swap(amount0Out, amount1Out, address(this), callbackData);
        } else if (first.protocol == PROTOCOL_UNI_V3) {
            uint160 sqrtPriceLimit =
                first.zeroForOne ? MIN_SQRT_RATIO_PLUS_ONE : MAX_SQRT_RATIO_MINUS_ONE;
            IUniswapV3Pool(first.pool).swap(
                address(this), first.zeroForOne, int256(amountIn), sqrtPriceLimit, callbackData
            );
        } else if (first.protocol == PROTOCOL_AERO_V2) {
            uint256 firstOut = IAerodromeV2Pool(first.pool).getAmountOut(amountIn, first.tokenIn);
            (uint256 amount0Out, uint256 amount1Out) =
                first.zeroForOne ? (uint256(0), firstOut) : (firstOut, uint256(0));
            IAerodromeV2Pool(first.pool).swap(amount0Out, amount1Out, address(this), callbackData);
        } else {
            revert InvalidSteps();
        }

        _activeFlashPool = address(0);
        _activeFlashOutBefore = 0;

        uint256 baseBalAfter = IERC20(baseToken).balanceOf(address(this));
        if (baseBalAfter <= baseBalBefore) {
            revert InsufficientProfit(0, minProfit);
        }
        unchecked {
            profit = baseBalAfter - baseBalBefore;
        }
        if (profit < minProfit) {
            revert InsufficientProfit(profit, minProfit);
        }

        _maybeSweepProfit(baseToken, profit);
        emit ArbitrageExecuted(baseToken, amountIn, profit);
    }

    // =========================================================================
    // 引擎 B：零本金 UniswapX 用户意图吃单（PriorityOrderReactor）
    // =========================================================================

    /// @notice 零本金吃单入口：仅允许调用 Owner 白名单内的 Reactor，经 V2/V3 兑换后交付 outputToken 并留存利润
    function fillUniswapX(
        address reactor,
        SignedOrder calldata signedOrder,
        SwapStep[] calldata steps,
        uint256 minProfit,
        uint256 maxBlockNumber
    ) external onlyOperator returns (uint256 profit) {
        if (maxBlockNumber != 0 && block.number > maxBlockNumber) {
            revert Expired(block.number, maxBlockNumber);
        }
        if (!allowedReactors[reactor]) revert Unauthorized();
        if (steps.length == 0) revert InvalidSteps();
        address profitToken = steps[steps.length - 1].tokenOut;
        uint256 balanceBefore = IERC20(profitToken).balanceOf(address(this));

        _activeReactor = reactor;
        IReactor(reactor).executeWithCallback(signedOrder, abi.encode(steps, minProfit));
        _activeReactor = address(0);

        uint256 balanceAfter = IERC20(profitToken).balanceOf(address(this));
        if (balanceAfter <= balanceBefore) {
            revert InsufficientProfit(0, minProfit);
        }
        unchecked {
            profit = balanceAfter - balanceBefore;
        }
        if (profit < minProfit) {
            revert InsufficientProfit(profit, minProfit);
        }

        _maybeSweepProfit(profitToken, profit);
        emit IntentFilled(profitToken, profit);
    }

    /// @notice UniswapX Reactor 标准回调（IReactorCallback，支持 ERC20 输出与原生 ETH `address(0)` 输出）
    function reactorCallback(
        ResolvedOrder[] calldata resolvedOrders,
        bytes calldata callbackData
    ) external {
        if (msg.sender != _activeReactor) revert InvalidCallback();
        if (resolvedOrders.length != 1 || resolvedOrders[0].outputs.length == 0) {
            revert InvalidSteps();
        }

        (SwapStep[] memory steps, uint256 minProfit) =
            abi.decode(callbackData, (SwapStep[], uint256));
        if (steps.length == 0) revert InvalidSteps();

        ResolvedOrder calldata resolved = resolvedOrders[0];
        uint256 inputAmount = resolved.input.amount;
        address outputToken = resolved.outputs[0].token;
        uint256 requiredOutput = 0;
        uint256 outputsLen = resolved.outputs.length;
        for (uint256 i = 0; i < outputsLen;) {
            if (resolved.outputs[i].token != outputToken) revert InvalidSteps();
            requiredOutput += resolved.outputs[i].amount;
            unchecked {
                ++i;
            }
        }

        bool isNativeOutput = outputToken == address(0);
        address lastTokenOut = steps[steps.length - 1].tokenOut;

        if (steps[0].tokenIn != resolved.input.token) revert InvalidSteps();
        if (isNativeOutput) {
            if (lastTokenOut == address(0)) revert InvalidSteps();
        } else if (lastTokenOut != outputToken) {
            revert InvalidSteps();
        }

        uint256 finalAmount = _executeSwapSteps(steps, 0, inputAmount);

        if (finalAmount < requiredOutput + minProfit) {
            uint256 actualProfit =
                finalAmount > requiredOutput ? finalAmount - requiredOutput : 0;
            revert InsufficientProfit(actualProfit, minProfit);
        }

        if (isNativeOutput) {
            IWETH(lastTokenOut).withdraw(requiredOutput);
            (bool ok,) = payable(msg.sender).call{value: requiredOutput}("");
            if (!ok) revert TransferFailed();
        } else {
            _safeApprove(outputToken, msg.sender, requiredOutput);
        }
    }

    // =========================================================================
    // Uniswap V2 / V3 底层回调与兑换逻辑
    // =========================================================================

    function uniswapV2Call(
        address sender,
        uint256 amount0,
        uint256 amount1,
        bytes calldata data
    ) external {
        _handleV2FlashCallback(sender, amount0, amount1, data);
    }

    /// @notice Aerodrome V2 Pool Flash Swap 标准回调（hook）
    function hook(
        address sender,
        uint256 amount0,
        uint256 amount1,
        bytes calldata data
    ) external {
        _handleV2FlashCallback(sender, amount0, amount1, data);
    }

    function _handleV2FlashCallback(
        address sender,
        uint256 amount0,
        uint256 amount1,
        bytes calldata data
    ) internal {
        if (msg.sender != _activeFlashPool || sender != address(this)) revert InvalidCallback();
        uint256 borrowedAmount = amount0 > 0 ? amount0 : amount1;

        if (_callbackMode == 1) {
            (address pBaseToken, address pNextTokenIn, uint256 pAmountOwed, uint256 pMinProfit) =
                _decodePackedCbHeader(data);
            uint256 pStepIn = _actualFlashReceived(pNextTokenIn, borrowedAmount);
            uint256 pFinalAmount = _executeSwapStepsPackedWithToken(
                data[PACKED_CB_HEADER:], pNextTokenIn, pStepIn
            );
            if (pFinalAmount < pAmountOwed + pMinProfit) {
                uint256 actualProfit = pFinalAmount > pAmountOwed ? pFinalAmount - pAmountOwed : 0;
                revert InsufficientProfit(actualProfit, pMinProfit);
            }
            _safeTransfer(pBaseToken, msg.sender, pAmountOwed);
            return;
        }

        (SwapStep[] memory steps, uint256 amountOwed, uint256 minProfit) =
            abi.decode(data, (SwapStep[], uint256, uint256));

        uint256 stepIn = _actualFlashReceived(steps[0].tokenOut, borrowedAmount);
        uint256 finalAmount = _executeSwapSteps(steps, 1, stepIn);

        if (finalAmount < amountOwed + minProfit) {
            uint256 actualProfit = finalAmount > amountOwed ? finalAmount - amountOwed : 0;
            revert InsufficientProfit(actualProfit, minProfit);
        }
        _safeTransfer(steps[0].tokenIn, msg.sender, amountOwed);
    }

    function uniswapV3SwapCallback(
        int256 amount0Delta,
        int256 amount1Delta,
        bytes calldata data
    ) external {
        _handleV3SwapCallback(amount0Delta, amount1Delta, data);
    }

    /// @notice PancakeSwap V3 标准回调（与 Uniswap V3 参数与语义完全一致）
    function pancakeV3SwapCallback(
        int256 amount0Delta,
        int256 amount1Delta,
        bytes calldata data
    ) external {
        _handleV3SwapCallback(amount0Delta, amount1Delta, data);
    }

    function _handleV3SwapCallback(
        int256 amount0Delta,
        int256 amount1Delta,
        bytes calldata data
    ) internal {
        uint256 amountOwed = amount0Delta > 0 ? uint256(amount0Delta) : uint256(amount1Delta);

        // 嵌套 V3 回调：严格依据瞬态存储中的 tokenIn 与剩余最大应付额付款，完全忽略外部 data，杜绝恶意池盗币
        if (msg.sender == _activeNestedV3Pool) {
            uint256 maxPay = _activeNestedMaxPay;
            if (amountOwed == 0 || amountOwed > maxPay) revert InvalidCallback();
            unchecked {
                _activeNestedMaxPay = maxPay - amountOwed;
            }
            _safeTransfer(_activeNestedTokenIn, msg.sender, amountOwed);
            return;
        }

        if (msg.sender != _activeFlashPool) revert InvalidCallback();
        uint256 borrowedAmount = amount0Delta < 0 ? uint256(-amount0Delta) : uint256(-amount1Delta);

        if (_callbackMode == 1) {
            (address pBaseToken, address pNextTokenIn,, uint256 pMinProfit) =
                _decodePackedCbHeader(data);
            uint256 pStepIn = _actualFlashReceived(pNextTokenIn, borrowedAmount);
            uint256 pFinalAmount = _executeSwapStepsPackedWithToken(
                data[PACKED_CB_HEADER:], pNextTokenIn, pStepIn
            );
            if (pFinalAmount < amountOwed + pMinProfit) {
                uint256 actualProfit = pFinalAmount > amountOwed ? pFinalAmount - amountOwed : 0;
                revert InsufficientProfit(actualProfit, pMinProfit);
            }
            _safeTransfer(pBaseToken, msg.sender, amountOwed);
            return;
        }

        (SwapStep[] memory steps,, uint256 minProfit) =
            abi.decode(data, (SwapStep[], uint256, uint256));

        uint256 stepIn = _actualFlashReceived(steps[0].tokenOut, borrowedAmount);
        uint256 finalAmount = _executeSwapSteps(steps, 1, stepIn);

        if (finalAmount < amountOwed + minProfit) {
            uint256 actualProfit = finalAmount > amountOwed ? finalAmount - amountOwed : 0;
            revert InsufficientProfit(actualProfit, minProfit);
        }
        _safeTransfer(steps[0].tokenIn, msg.sender, amountOwed);
    }

    /// @dev 校验第 0 跳 Flash Swap 实际到账数量，绝不动用合约内既有沉淀资金
    function _actualFlashReceived(address token, uint256 expected) internal view returns (uint256) {
        uint256 balNow = IERC20(token).balanceOf(address(this));
        uint256 before = _activeFlashOutBefore;
        if (balNow <= before) revert InvalidCallback();
        uint256 actual;
        unchecked {
            actual = balNow - before;
        }
        uint256 usable = actual < expected ? actual : expected;
        if (usable == 0) revert InvalidCallback();
        return usable;
    }

    /// @dev 紧凑二进制路由执行器：按 41B 步长读取每跳参数，每跳以真实到账余额增量作为下跳输入
    function _executeSwapStepsPackedWithToken(
        bytes calldata remSteps,
        address tokenIn,
        uint256 currentAmount
    ) internal returns (uint256) {
        uint256 len = remSteps.length;
        for (uint256 offset = 0; offset < len;) {
            (address pool, uint8 protocol, bool zeroForOne, address tokenOut) =
                _decodePackedStep(remSteps, offset);
            uint256 outBefore = IERC20(tokenOut).balanceOf(address(this));

            if (protocol == PROTOCOL_UNI_V2) {
                uint256 amountOut = _quoteV2Out(pool, zeroForOne, currentAmount);
                _safeTransfer(tokenIn, pool, currentAmount);
                (uint256 amount0Out, uint256 amount1Out) =
                    zeroForOne ? (uint256(0), amountOut) : (amountOut, uint256(0));
                IUniswapV2Pair(pool).swap(amount0Out, amount1Out, address(this), "");
            } else if (protocol == PROTOCOL_UNI_V3) {
                uint160 sqrtPriceLimit =
                    zeroForOne ? MIN_SQRT_RATIO_PLUS_ONE : MAX_SQRT_RATIO_MINUS_ONE;
                _activeNestedV3Pool = pool;
                _activeNestedTokenIn = tokenIn;
                _activeNestedMaxPay = currentAmount;
                IUniswapV3Pool(pool).swap(
                    address(this), zeroForOne, int256(currentAmount), sqrtPriceLimit, ""
                );
                _activeNestedV3Pool = address(0);
                _activeNestedTokenIn = address(0);
                _activeNestedMaxPay = 0;
            } else if (protocol == PROTOCOL_AERO_V2) {
                uint256 amountOut = IAerodromeV2Pool(pool).getAmountOut(currentAmount, tokenIn);
                _safeTransfer(tokenIn, pool, currentAmount);
                (uint256 amount0Out, uint256 amount1Out) =
                    zeroForOne ? (uint256(0), amountOut) : (amountOut, uint256(0));
                IAerodromeV2Pool(pool).swap(amount0Out, amount1Out, address(this), "");
            } else {
                revert InvalidSteps();
            }

            uint256 outAfter = IERC20(tokenOut).balanceOf(address(this));
            if (outAfter <= outBefore) return 0;
            unchecked {
                currentAmount = outAfter - outBefore;
                offset += PACKED_STEP_SIZE;
            }
            tokenIn = tokenOut;
        }
        return currentAmount;
    }

    function _executeSwapSteps(
        SwapStep[] memory steps,
        uint256 startIdx,
        uint256 currentAmount
    ) internal returns (uint256) {
        uint256 len = steps.length;
        for (uint256 i = startIdx; i < len;) {
            SwapStep memory step = steps[i];
            uint256 outBefore = IERC20(step.tokenOut).balanceOf(address(this));

            if (step.protocol == PROTOCOL_UNI_V2) {
                uint256 amountOut = _quoteV2Out(step.pool, step.zeroForOne, currentAmount);
                _safeTransfer(step.tokenIn, step.pool, currentAmount);
                (uint256 amount0Out, uint256 amount1Out) =
                    step.zeroForOne ? (uint256(0), amountOut) : (amountOut, uint256(0));
                IUniswapV2Pair(step.pool).swap(amount0Out, amount1Out, address(this), "");
            } else if (step.protocol == PROTOCOL_UNI_V3) {
                uint160 sqrtPriceLimit =
                    step.zeroForOne ? MIN_SQRT_RATIO_PLUS_ONE : MAX_SQRT_RATIO_MINUS_ONE;
                _activeNestedV3Pool = step.pool;
                _activeNestedTokenIn = step.tokenIn;
                _activeNestedMaxPay = currentAmount;
                IUniswapV3Pool(step.pool).swap(
                    address(this), step.zeroForOne, int256(currentAmount), sqrtPriceLimit, ""
                );
                _activeNestedV3Pool = address(0);
                _activeNestedTokenIn = address(0);
                _activeNestedMaxPay = 0;
            } else if (step.protocol == PROTOCOL_AERO_V2) {
                uint256 amountOut =
                    IAerodromeV2Pool(step.pool).getAmountOut(currentAmount, step.tokenIn);
                _safeTransfer(step.tokenIn, step.pool, currentAmount);
                (uint256 amount0Out, uint256 amount1Out) =
                    step.zeroForOne ? (uint256(0), amountOut) : (amountOut, uint256(0));
                IAerodromeV2Pool(step.pool).swap(amount0Out, amount1Out, address(this), "");
            } else {
                revert InvalidSteps();
            }

            uint256 outAfter = IERC20(step.tokenOut).balanceOf(address(this));
            if (outAfter <= outBefore) return 0;
            unchecked {
                currentAmount = outAfter - outBefore;
                ++i;
            }
        }
        return currentAmount;
    }

    function _maybeSweepProfit(address token, uint256 profit) internal {
        address recipient = profitRecipient;
        if (recipient != address(0) && recipient != address(this) && profit > 0) {
            _safeTransfer(token, recipient, profit);
        }
    }

    // =========================================================================
    // Yul 内联低开销工具函数（零内存扩容）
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

    function _decodePackedCbHeader(
        bytes calldata data
    )
        internal
        pure
        returns (address baseToken, address nextTokenIn, uint256 amountOwed, uint256 minProfit)
    {
        assembly ("memory-safe") {
            let base := data.offset
            baseToken := shr(96, calldataload(base))
            nextTokenIn := shr(96, calldataload(add(base, 20)))
            amountOwed := calldataload(add(base, 40))
            minProfit := calldataload(add(base, 72))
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
            mstore(0x00, 0x0902f1ac00000000000000000000000000000000000000000000000000000000) // getReserves()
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
            mstore(ptr, 0xa9059cbb00000000000000000000000000000000000000000000000000000000) // transfer(address,uint256)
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
            mstore(ptr, 0x095ea7b300000000000000000000000000000000000000000000000000000000) // approve(address,uint256)
            mstore(add(ptr, 0x04), spender)
            mstore(add(ptr, 0x24), amount)
            ok := call(gas(), token, 0, ptr, 0x44, 0x00, 0x20)
            ok := and(ok, or(iszero(returndatasize()), eq(mload(0x00), 1)))
        }
        if (ok) return;

        // 兼容 USDT 等非标准 ERC20：非零 allowance 修改前需先归零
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

    /// @notice 提取合约内积累的 ERC20 套利/吃单利润到安全钱包
    function withdrawToken(address token, address to) external onlyOwner {
        uint256 bal = IERC20(token).balanceOf(address(this));
        if (bal > 0) {
            _safeTransfer(token, to, bal);
        }
    }

    /// @notice 批量提取合约内多种 ERC20 利润到安全钱包（零余额币种自动跳过）
    function withdrawTokens(address[] calldata tokens, address to) external onlyOwner {
        uint256 len = tokens.length;
        for (uint256 i = 0; i < len;) {
            address token = tokens[i];
            uint256 bal = IERC20(token).balanceOf(address(this));
            if (bal > 0) {
                _safeTransfer(token, to, bal);
            }
            unchecked {
                ++i;
            }
        }
    }

    /// @notice 提取合约内可能残留的原生 ETH
    function withdrawETH(address payable to) external onlyOwner {
        uint256 bal = address(this).balance;
        if (bal > 0) {
            (bool ok,) = to.call{value: bal}("");
            if (!ok) revert TransferFailed();
        }
    }

    /// @notice 仅 Owner（冷钱包）可设置或吊销日常发单热钱包 Operator（设为 address(0) 可立即停用热钱包）
    function setOperator(address newOperator) external onlyOwner {
        emit OperatorUpdated(operator, newOperator);
        operator = newOperator;
    }

    /// @notice 仅 Owner 可配置允许 `fillUniswapX` 回调的官方 Reactor 白名单
    function setAllowedReactor(address reactor, bool allowed) external onlyOwner {
        if (reactor == address(0)) revert InvalidSteps();
        allowedReactors[reactor] = allowed;
        emit ReactorAllowedUpdated(reactor, allowed);
    }

    /// @notice 仅 Owner 可设置利润自动归集地址（设为冷钱包后每笔利润直接出账，合约零沉淀余额；设 address(0) 恢复留存合约）
    function setProfitRecipient(address newRecipient) external onlyOwner {
        emit ProfitRecipientUpdated(profitRecipient, newRecipient);
        profitRecipient = newRecipient;
    }

    /// @notice 两步式所有权转移第一步：指定待接任冷钱包，防止填错地址永久锁死资产
    function transferOwnership(address newOwner) external onlyOwner {
        if (newOwner == address(0)) revert Unauthorized();
        pendingOwner = newOwner;
        emit OwnershipTransferStarted(owner, newOwner);
    }

    /// @notice 两步式所有权转移第二步：由待接任冷钱包主动确认接收
    function acceptOwnership() external {
        if (msg.sender != pendingOwner) revert Unauthorized();
        address prev = owner;
        owner = msg.sender;
        pendingOwner = address(0);
        emit OwnershipTransferred(prev, msg.sender);
    }

    receive() external payable {}
}
