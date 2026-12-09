// SPDX-License-Identifier: MIT
pragma solidity ^0.8.28;

interface IERC20 {
    function balanceOf(address account) external view returns (uint256);
    function allowance(address owner, address spender) external view returns (uint256);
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
    /// @dev Batch 跨本位 ETH 估值汇率缩放基准（1e18）
    uint256 internal constant WAD = 1e18;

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
        /// @notice 每 1e18 最小单位 `baseToken` 折算为 WETH wei 的保守汇率（WETH 本位固定为 1e18），供批级总盈利兜底校验
        uint256 ethRateWad;
    }

    /// @notice Base 官方 UniswapX PriorityOrderReactor（构造函数默认加入白名单）
    address public constant BASE_PRIORITY_ORDER_REACTOR =
        0x000000001Ec5656dcdB24D90DFa42742738De729;
    /// @notice Base 官方 WETH 合约地址（热钱包 Gas 自补充默认解包资产）
    address public constant BASE_WETH = 0x4200000000000000000000000000000000000006;

    // 注意：槽位 0..4 严格与本地 revm HotMemDb::inject_arb_executor 对齐，新增状态仅追加于槽位 5+ 或打包于槽位 3 剩余 96 bit
    address public owner; // slot 0
    address public pendingOwner; // slot 1
    address public operator; // slot 2
    /// @notice 可选利润自动归集地址（非 0 且非本合约时，每次盈利后直接将净利润转至冷钱包，合约零余额留存）
    address public profitRecipient; // slot 3 (160b)
    /// @notice 热钱包 Gas 自动补充目标水位（0 = 关闭；与 profitRecipient 打包在 slot 3，关闭时零额外 SLOAD 开销）
    uint96 public gasRefillTarget; // slot 3 (96b)
    /// @notice 允许 `fillUniswapX` / `fillUniswapXPacked` 调用的 Reactor 白名单（仅 Owner 可配置）
    mapping(address => bool) public allowedReactors; // slot 4

    /// @notice 热钱包 Gas 自补充风控配置（槽位 5 & 6，仅 Owner 可配置，杜绝泄露热钱包超额提取）
    address public gasRefillWeth; // slot 5 (160b)
    uint48 public gasRefillCooldown; // slot 5 (48b)
    uint48 public lastGasRefillAt; // slot 5 (48b)
    uint128 public gasRefillMaxAmount; // slot 6 (128b)
    uint128 public gasRefillTrigger; // slot 6 (128b，0 时默认取 gasRefillTarget / 2)
    /// @notice 多热钱包并发池授权白名单（槽位 7，仅 Owner 可配置，消除单 EOA Nonce 队头阻塞）
    mapping(address => bool) public allowedOperators; // slot 7

    // EIP-1153 Transient Storage 回调防伪装锁与嵌套额度上限（Cancun/Base 原生支持，每次读写仅 ~100 gas）
    address private transient _activeFlashPool;
    address private transient _activeNestedV3Pool;
    address private transient _activeNestedTokenIn;
    uint256 private transient _activeNestedMaxPay;
    uint256 private transient _activeFlashOutBefore;
    uint256 private transient _activeBaseBalBefore;
    address private transient _activeReactor;
    uint8 private transient _callbackMode; // 0 = legacy SwapStep[], 1 = compact packed, 2 = compact packed + Hop1 prefunded
    // H-1 修复：Flash 回调参数与 callbackData 指纹全部落瞬态存储，回调不再信任池子传入的 data 参数
    bytes32 private transient _flashDataHash;
    address private transient _flashBaseToken;
    address private transient _flashNextTokenIn;
    uint256 private transient _flashAmountOwed;
    uint256 private transient _flashMinProfit;

    error Unauthorized();
    error InvalidSteps();
    error InvalidCallback();
    error InsufficientProfit(uint256 actualProfit, uint256 minProfit);
    error Expired(uint256 currentBlock, uint256 maxBlockNumber);
    error TransferFailed();
    error GasRefillNotNeeded();
    error GasRefillCooldownActive(uint256 nextAllowedAt);

    event ArbitrageExecuted(address indexed baseToken, uint256 amountIn, uint256 profit);
    event IntentFilled(address indexed profitToken, uint256 profit);
    event OperatorUpdated(address indexed previousOperator, address indexed newOperator);
    event AllowedOperatorUpdated(address indexed operator, bool allowed);
    event ProfitRecipientUpdated(address indexed previousRecipient, address indexed newRecipient);
    event ReactorAllowedUpdated(address indexed reactor, bool allowed);
    event OwnershipTransferStarted(address indexed previousOwner, address indexed newOwner);
    event OwnershipTransferred(address indexed previousOwner, address indexed newOwner);
    event GasRefillConfigUpdated(
        address indexed wethToken,
        uint96 targetBalance,
        uint128 triggerBalance,
        uint128 maxRefillAmount,
        uint48 cooldownSeconds
    );
    event OperatorGasRefilled(address indexed operator, uint256 amountWei, uint256 newBalanceWei);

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
        gasRefillWeth = BASE_WETH;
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

    /// @notice 极简低 Gas 批量套利入口（内置 `try/catch` 隔离 + 批级总 ETH 价值兜底：杜绝部分子项被抢后仅凭残余盈利倒贴高额 Priority Fee 成交）
    /// @param minTotalValueWei 批内所有成交子项按 `ethRateWad` 折算 WETH wei 后的总毛利底线（0 表示不启用总价值门槛，仅要求至少 1 条成交）
    function executeBatchArbPacked(
        PackedArbParams[] calldata batch,
        uint64 maxBlockNumber,
        uint256 minTotalValueWei
    ) external onlyOperator returns (uint256[] memory profits) {
        if (maxBlockNumber != 0 && block.number > maxBlockNumber) {
            revert Expired(block.number, maxBlockNumber);
        }
        uint256 len = batch.length;
        if (len == 0) revert InvalidSteps();
        profits = new uint256[](len);
        uint256 succeeded = 0;
        uint256 totalValueWei = 0;
        for (uint256 i = 0; i < len;) {
            PackedArbParams calldata item = batch[i];
            try this.executePackedSingleSelf(
                item.baseToken, item.packedSteps, item.amountIn, item.minProfit
            ) returns (uint256 p) {
                profits[i] = p;
                if (minTotalValueWei != 0) {
                    uint256 rate = item.ethRateWad;
                    if (rate != 0) {
                        totalValueWei += (p * rate) / WAD;
                    }
                }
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
        if (succeeded == 0) {
            revert InsufficientProfit(0, minTotalValueWei != 0 ? minTotalValueWei : 1);
        }
        if (minTotalValueWei != 0 && totalValueWei < minTotalValueWei) {
            revert InsufficientProfit(totalValueWei, minTotalValueWei);
        }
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

        // 解码第 0 跳、第 1 跳与末跳校验（零内存分配）
        (address firstPool, uint8 firstProto, bool firstZfo, address firstTokenOut) =
            _decodePackedStep(packedSteps, 0);
        (address secondPool, uint8 secondProto,,) = _decodePackedStep(packedSteps, PACKED_STEP_SIZE);
        (,,, address lastTokenOut) = _decodePackedStep(packedSteps, stepsLen - PACKED_STEP_SIZE);
        if (lastTokenOut != baseToken || firstTokenOut == baseToken) revert InvalidSteps();

        // 若第 0 跳为 V3/CL 且第 1 跳为 V2/AeroV2：直接由 V3 池把产出转入第 1 跳池子，省去一整次中转 ERC20 transfer（省 ~25k-35k gas）
        bool directToSecond = (firstProto == PROTOCOL_UNI_V3)
            && (secondProto == PROTOCOL_UNI_V2 || secondProto == PROTOCOL_AERO_V2);

        uint256 baseBalBefore = IERC20(baseToken).balanceOf(address(this));

        // 紧凑回调负载：[baseToken(20B) | firstTokenOut(20B) | amountIn(32B) | minProfit(32B) | remainingSteps]
        bytes memory callbackData = abi.encodePacked(
            baseToken, firstTokenOut, amountIn, minProfit, packedSteps[PACKED_STEP_SIZE:]
        );

        _flashDataHash = keccak256(callbackData);
        _flashBaseToken = baseToken;
        _flashNextTokenIn = firstTokenOut;
        _flashAmountOwed = amountIn;
        _flashMinProfit = minProfit;

        _activeFlashPool = firstPool;
        _activeBaseBalBefore = baseBalBefore;
        if (directToSecond) {
            _activeFlashOutBefore = 0;
            _callbackMode = 2;
        } else {
            _activeFlashOutBefore = IERC20(firstTokenOut).balanceOf(address(this));
            _callbackMode = 1;
        }

        if (firstProto == PROTOCOL_UNI_V2) {
            uint256 firstOut = _quoteV2Out(firstPool, firstZfo, amountIn);
            (uint256 amount0Out, uint256 amount1Out) =
                firstZfo ? (uint256(0), firstOut) : (firstOut, uint256(0));
            IUniswapV2Pair(firstPool).swap(amount0Out, amount1Out, address(this), callbackData);
        } else if (firstProto == PROTOCOL_UNI_V3) {
            uint160 sqrtPriceLimit =
                firstZfo ? MIN_SQRT_RATIO_PLUS_ONE : MAX_SQRT_RATIO_MINUS_ONE;
            IUniswapV3Pool(firstPool).swap(
                directToSecond ? secondPool : address(this),
                firstZfo,
                int256(amountIn),
                sqrtPriceLimit,
                callbackData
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
        _activeBaseBalBefore = 0;
        _callbackMode = 0;
        _flashDataHash = bytes32(0);
        _flashBaseToken = address(0);
        _flashNextTokenIn = address(0);
        _flashAmountOwed = 0;
        _flashMinProfit = 0;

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

        _flashDataHash = keccak256(callbackData);
        _flashBaseToken = baseToken;
        _flashNextTokenIn = first.tokenOut;
        _flashAmountOwed = amountIn;
        _flashMinProfit = minProfit;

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
        _flashDataHash = bytes32(0);
        _flashBaseToken = address(0);
        _flashNextTokenIn = address(0);
        _flashAmountOwed = 0;
        _flashMinProfit = 0;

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

    /// @notice 极简低 Gas 零本金吃单入口（41B/跳紧凑路由 + 池对池直连 + 白名单 Reactor 懒授权复用）
    function fillUniswapXPacked(
        address reactor,
        SignedOrder calldata signedOrder,
        bytes calldata packedSteps,
        uint256 minProfit,
        uint64 maxBlockNumber
    ) external onlyOperator returns (uint256 profit) {
        if (maxBlockNumber != 0 && block.number > maxBlockNumber) {
            revert Expired(block.number, maxBlockNumber);
        }
        if (!allowedReactors[reactor]) revert Unauthorized();
        uint256 stepsLen = packedSteps.length;
        if (stepsLen < PACKED_STEP_SIZE || stepsLen % PACKED_STEP_SIZE != 0) {
            revert InvalidSteps();
        }

        (,,, address profitToken) = _decodePackedStep(packedSteps, stepsLen - PACKED_STEP_SIZE);
        uint256 balanceBefore = IERC20(profitToken).balanceOf(address(this));

        _activeReactor = reactor;
        _activeBaseBalBefore = balanceBefore;
        _callbackMode = 1;
        IReactor(reactor).executeWithCallback(signedOrder, abi.encodePacked(minProfit, packedSteps));
        _activeReactor = address(0);
        _activeBaseBalBefore = 0;
        _callbackMode = 0;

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

    /// @notice 零本金吃单入口（标准结构体，向后兼容）：仅允许调用 Owner 白名单内的 Reactor，经 V2/V3 兑换后交付 outputToken 并留存利润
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
        _callbackMode = 0;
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

    /// @notice UniswapX Reactor 标准回调（IReactorCallback，支持紧凑/结构体双模式、ERC20 与原生 ETH `address(0)` 输出 + 懒授权复用）
    function reactorCallback(
        ResolvedOrder[] calldata resolvedOrders,
        bytes calldata callbackData
    ) external {
        if (msg.sender != _activeReactor) revert InvalidCallback();
        if (resolvedOrders.length != 1 || resolvedOrders[0].outputs.length == 0) {
            revert InvalidSteps();
        }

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
        uint256 minProfit;
        address lastTokenOut;
        uint256 finalAmount;

        if (_callbackMode == 1) {
            if (callbackData.length < 32 + PACKED_STEP_SIZE) revert InvalidSteps();
            assembly ("memory-safe") {
                minProfit := calldataload(callbackData.offset)
            }
            bytes calldata packedSteps = callbackData[32:];
            uint256 stepsLen = packedSteps.length;
            if (stepsLen % PACKED_STEP_SIZE != 0) revert InvalidSteps();
            (,,, lastTokenOut) = _decodePackedStep(packedSteps, stepsLen - PACKED_STEP_SIZE);

            if (isNativeOutput) {
                if (lastTokenOut == address(0)) revert InvalidSteps();
            } else if (lastTokenOut != outputToken) {
                revert InvalidSteps();
            }

            finalAmount = _executeSwapStepsPackedWithToken(
                packedSteps,
                resolved.input.token,
                inputAmount,
                false,
                resolved.input.token != lastTokenOut
            );
        } else {
            SwapStep[] memory steps;
            (steps, minProfit) = abi.decode(callbackData, (SwapStep[], uint256));
            if (steps.length == 0) revert InvalidSteps();
            lastTokenOut = steps[steps.length - 1].tokenOut;

            if (steps[0].tokenIn != resolved.input.token) revert InvalidSteps();
            if (isNativeOutput) {
                if (lastTokenOut == address(0)) revert InvalidSteps();
            } else if (lastTokenOut != outputToken) {
                revert InvalidSteps();
            }

            finalAmount = _executeSwapSteps(steps, 0, inputAmount);
        }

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
            // M-2 修复：仅按本单实际应付精确授权，成交后额度被 Reactor 拉取归零，
            // 避免最大授权在 Reactor 被移除白名单或升级后被残留额度盗用。
            if (IERC20(outputToken).allowance(address(this), msg.sender) < requiredOutput) {
                _safeApprove(outputToken, msg.sender, requiredOutput);
            }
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
        // H-1 修复：首跳池子由 operator 指定、可能是恶意合约并伪造回调 data。
        // 仅接受与本合约发起 Flash Swap 时完全一致的 callbackData，参数一律来自瞬态存储。
        if (keccak256(data) != _flashDataHash) revert InvalidCallback();
        uint256 borrowedAmount = amount0 > 0 ? amount0 : amount1;

        if (_callbackMode == 1) {
            uint256 pStepIn = _actualFlashReceived(_flashNextTokenIn, borrowedAmount);
            uint256 pFinalAmount = _executeSwapStepsPackedWithToken(
                data[PACKED_CB_HEADER:], _flashNextTokenIn, pStepIn, false, true
            );
            if (pFinalAmount < _flashAmountOwed + _flashMinProfit) {
                uint256 actualProfit =
                    pFinalAmount > _flashAmountOwed ? pFinalAmount - _flashAmountOwed : 0;
                revert InsufficientProfit(actualProfit, _flashMinProfit);
            }
            _safeTransfer(_flashBaseToken, msg.sender, _flashAmountOwed);
            return;
        }

        // legacy 模式仍从 data 解出路由（其内容已被上方指纹校验绑定），但金额/币种以瞬态存储为准
        (SwapStep[] memory steps,,) = abi.decode(data, (SwapStep[], uint256, uint256));

        uint256 stepIn = _actualFlashReceived(_flashNextTokenIn, borrowedAmount);
        uint256 finalAmount = _executeSwapSteps(steps, 1, stepIn);

        if (finalAmount < _flashAmountOwed + _flashMinProfit) {
            uint256 actualProfit =
                finalAmount > _flashAmountOwed ? finalAmount - _flashAmountOwed : 0;
            revert InsufficientProfit(actualProfit, _flashMinProfit);
        }
        _safeTransfer(_flashBaseToken, msg.sender, _flashAmountOwed);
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
        // 嵌套 V3 回调：严格依据瞬态存储中的 tokenIn 与剩余最大应付额付款，完全忽略外部 data，杜绝恶意池盗币
        if (msg.sender == _activeNestedV3Pool) {
            uint256 amountOwed = amount0Delta > 0 ? uint256(amount0Delta) : uint256(amount1Delta);
            uint256 maxPay = _activeNestedMaxPay;
            if (amountOwed == 0 || amountOwed > maxPay) revert InvalidCallback();
            unchecked {
                _activeNestedMaxPay = maxPay - amountOwed;
            }
            _safeTransfer(_activeNestedTokenIn, msg.sender, amountOwed);
            return;
        }

        if (msg.sender != _activeFlashPool) revert InvalidCallback();
        // H-1 修复：仅接受与本合约发起 Flash Swap 时完全一致的 callbackData，参数一律来自瞬态存储
        if (keccak256(data) != _flashDataHash) revert InvalidCallback();
        uint256 borrowedAmount = amount0Delta < 0 ? uint256(-amount0Delta) : uint256(-amount1Delta);

        uint8 mode = _callbackMode;
        if (mode == 1 || mode == 2) {
            uint256 pStepIn;
            bool firstPrefunded = (mode == 2);
            if (firstPrefunded) {
                if (borrowedAmount == 0) revert InvalidCallback();
                pStepIn = borrowedAmount;
            } else {
                pStepIn = _actualFlashReceived(_flashNextTokenIn, borrowedAmount);
            }
            uint256 pFinalAmount = _executeSwapStepsPackedWithToken(
                data[PACKED_CB_HEADER:], _flashNextTokenIn, pStepIn, firstPrefunded, true
            );
            if (pFinalAmount < _flashAmountOwed + _flashMinProfit) {
                uint256 actualProfit =
                    pFinalAmount > _flashAmountOwed ? pFinalAmount - _flashAmountOwed : 0;
                revert InsufficientProfit(actualProfit, _flashMinProfit);
            }
            _safeTransfer(_flashBaseToken, msg.sender, _flashAmountOwed);
            return;
        }

        // legacy 模式仍从 data 解出路由（其内容已被上方指纹校验绑定），但金额/币种以瞬态存储为准
        (SwapStep[] memory steps,,) = abi.decode(data, (SwapStep[], uint256, uint256));

        uint256 stepIn = _actualFlashReceived(_flashNextTokenIn, borrowedAmount);
        uint256 finalAmount = _executeSwapSteps(steps, 1, stepIn);

        if (finalAmount < _flashAmountOwed + _flashMinProfit) {
            uint256 actualProfit =
                finalAmount > _flashAmountOwed ? finalAmount - _flashAmountOwed : 0;
            revert InsufficientProfit(actualProfit, _flashMinProfit);
        }
        _safeTransfer(_flashBaseToken, msg.sender, _flashAmountOwed);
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

    /// @dev 紧凑二进制路由执行器：按 41B 步长读取每跳参数；当下一跳为 V2/AeroV2 时采用池对池直连省去中转 transfer，
    ///      并复用瞬态 `_activeBaseBalBefore` 裁剪末跳冗余 `balanceOf`。
    function _executeSwapStepsPackedWithToken(
        bytes calldata remSteps,
        address tokenIn,
        uint256 currentAmount,
        bool firstStepPrefunded,
        bool hasCachedFinalBefore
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

            uint256 outBefore = sendDirectToNext
                ? 0
                : (
                    isLast && hasCachedFinalBefore
                        ? _activeBaseBalBefore
                        : IERC20(tokenOut).balanceOf(address(this))
                );

            uint256 directOut = 0;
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
                if (sendDirectToNext) {
                    int256 outDelta = zeroForOne ? a1 : a0;
                    if (outDelta >= 0) return 0;
                    directOut = uint256(-outDelta);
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
            } else {
                revert InvalidSteps();
            }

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
        // 与 profitRecipient 同处 slot 3：未开启 Gas 自补充时零额外 SLOAD 开销
        address recipient = profitRecipient;
        uint96 target = gasRefillTarget;

        // 通道 1（零额外交易内联自补充）：当盈利币种为 WETH 且热钱包 Gas 低于触发水位时，直接从本次利润解包补气
        if (target != 0 && profit > 0 && token == gasRefillWeth) {
            address op = operator;
            if (op != address(0)) {
                uint256 opBal = op.balance;
                uint256 trigger =
                    gasRefillTrigger != 0 ? uint256(gasRefillTrigger) : uint256(target) / 2;
                uint48 lastAt = lastGasRefillAt;
                bool cooledDown = lastAt == 0
                    || block.timestamp >= uint256(lastAt) + uint256(gasRefillCooldown);
                if (opBal < trigger && cooledDown) {
                    uint256 needed = uint256(target) - opBal;
                    uint256 cap = uint256(gasRefillMaxAmount);
                    uint256 topUp = needed < cap ? needed : cap;
                    if (topUp > profit) topUp = profit;
                    if (topUp > 0) {
                        lastGasRefillAt = uint48(block.timestamp);
                        IWETH(token).withdraw(topUp);
                        (bool ok,) = payable(op).call{value: topUp}("");
                        if (!ok) revert TransferFailed();
                        unchecked {
                            profit -= topUp;
                        }
                        emit OperatorGasRefilled(op, topUp, op.balance);
                    }
                }
            }
        }

        if (recipient != address(0) && recipient != address(this) && profit > 0) {
            _safeTransfer(token, recipient, profit);
        }
    }

    /// @notice 通道 2（独立热钱包补气入口）：受 Owner 预设的 target/trigger/maxAmount/cooldown 四重风控保护，
    ///         将合约内沉淀的原生 ETH 或 WETH 解包补充给 `operator`，彻底防止 7x24 运行热钱包 Gas 耗尽停机
    function refillOperatorGas() external onlyOperator returns (uint256 refilled) {
        uint96 target = gasRefillTarget;
        if (target == 0) revert GasRefillNotNeeded();
        address op = msg.sender == owner ? operator : msg.sender;
        if (op == address(0)) revert Unauthorized();

        uint48 lastAt = lastGasRefillAt;
        if (lastAt != 0) {
            uint256 nextAllowed = uint256(lastAt) + uint256(gasRefillCooldown);
            if (block.timestamp < nextAllowed) {
                revert GasRefillCooldownActive(nextAllowed);
            }
        }

        uint256 opBal = op.balance;
        uint256 trigger = gasRefillTrigger != 0 ? uint256(gasRefillTrigger) : uint256(target) / 2;
        if (opBal >= trigger) revert GasRefillNotNeeded();

        uint256 needed = uint256(target) - opBal;
        uint256 cap = uint256(gasRefillMaxAmount);
        uint256 desired = needed < cap ? needed : cap;
        if (desired == 0) revert GasRefillNotNeeded();

        uint256 nativeBal = address(this).balance;
        uint256 toUnwrap = 0;
        if (nativeBal >= desired) {
            refilled = desired;
        } else {
            uint256 deficit = desired - nativeBal;
            address wethToken = gasRefillWeth;
            uint256 wethBal = wethToken != address(0) ? IERC20(wethToken).balanceOf(address(this)) : 0;
            toUnwrap = wethBal < deficit ? wethBal : deficit;
            refilled = nativeBal + toUnwrap;
        }
        if (refilled == 0) revert GasRefillNotNeeded();

        lastGasRefillAt = uint48(block.timestamp);
        if (toUnwrap > 0) {
            IWETH(gasRefillWeth).withdraw(toUnwrap);
        }
        (bool ok,) = payable(op).call{value: refilled}("");
        if (!ok) revert TransferFailed();
        emit OperatorGasRefilled(op, refilled, op.balance);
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

    /// @notice 仅 Owner（冷钱包）可批量增删多热钱包并发池中的额外 Operator（配合引擎多 EOA 消除 Nonce 队头阻塞）
    function setAllowedOperator(address extraOperator, bool allowed) external onlyOwner {
        if (extraOperator == address(0)) revert InvalidSteps();
        allowedOperators[extraOperator] = allowed;
        emit AllowedOperatorUpdated(extraOperator, allowed);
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

    /// @notice 仅 Owner（冷钱包）可配置热钱包 Gas 自补充风控参数（targetBalance = 0 表示关闭；triggerBalance = 0 默认取 target/2）
    function setGasRefillConfig(
        address wethToken,
        uint96 targetBalance,
        uint128 triggerBalance,
        uint128 maxRefillAmount,
        uint48 cooldownSeconds
    ) external onlyOwner {
        if (targetBalance != 0 && (wethToken == address(0) || maxRefillAmount == 0)) {
            revert InvalidSteps();
        }
        if (triggerBalance > targetBalance) revert InvalidSteps();
        gasRefillWeth = wethToken;
        gasRefillTarget = targetBalance;
        gasRefillTrigger = triggerBalance;
        gasRefillMaxAmount = maxRefillAmount;
        gasRefillCooldown = cooldownSeconds;
        emit GasRefillConfigUpdated(
            wethToken, targetBalance, triggerBalance, maxRefillAmount, cooldownSeconds
        );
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
