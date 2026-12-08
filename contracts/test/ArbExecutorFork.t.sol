// SPDX-License-Identifier: MIT
pragma solidity ^0.8.28;

import {
    ArbExecutor,
    IAerodromeV2Pool,
    IERC20,
    IUniswapV3Pool,
    SignedOrder
} from "../src/ArbExecutor.sol";

interface IForkVm {
    function deal(address who, uint256 newBalance) external;
    function expectRevert() external;
}

interface IWETH is IERC20 {
    function deposit() external payable;
}

interface IUniV3Factory {
    function getPool(address tokenA, address tokenB, uint24 fee) external view returns (address);
}

interface IAeroV2Factory {
    function getPool(address tokenA, address tokenB, bool stable) external view returns (address);
}

interface IAeroCLFactory {
    function getPool(address tokenA, address tokenB, int24 tickSpacing) external view returns (address);
}

/// @notice Base 主网真实合约 Fork 端到端测试（仅在 `--fork-url <BASE_RPC>` 下激活，离线 `forge test` 自动跳过）
/// @dev 验证内容：
///      1) 真实 Uniswap V3 <-> Aerodrome Slipstream CL 零本金 Flash Swap 与嵌套回调
///      2) 真实 Aerodrome V2 (`hook` 回调) <-> Uniswap V3 零本金 Flash Swap
///      3) 真实 PancakeSwap V3 (`pancakeV3SwapCallback`) <-> Uniswap V3 零本金 Flash Swap
///      4) 真实 Base UniswapX `PriorityOrderReactor` 部署与 `executeWithCallback` ABI 兼容性
contract ArbExecutorForkTest {
    IForkVm internal constant vm =
        IForkVm(address(uint160(uint256(keccak256("hevm cheat code")))));

    address internal constant WETH = 0x4200000000000000000000000000000000000006;
    address internal constant USDC = 0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913;

    address internal constant UNISWAP_V3_FACTORY = 0x33128a8fC17869897dcE68Ed026d694621f6FDfD;
    address internal constant AERODROME_V2_FACTORY = 0x420DD381b31aEf6683db6B902084cB0FFECe40Da;
    address internal constant AERODROME_CL_FACTORY = 0x5e7BB104d84c7CB9B682AaC2F3d509f5F406809A;
    address internal constant PANCAKE_V3_FACTORY = 0x0BFbCF9fa4f9C56B0F40a671Ad40E0805A091865;
    address internal constant PRIORITY_ORDER_REACTOR =
        0x000000001Ec5656dcdB24D90DFa42742738De729;

    uint160 internal constant MIN_SQRT_RATIO_PLUS_ONE = 4295128740;
    uint160 internal constant MAX_SQRT_RATIO_MINUS_ONE =
        1461446703485210103287273052203988822378723970341;

    ArbExecutor internal executor;

    modifier onlyBaseFork() {
        if (block.chainid != 8453) return;
        _;
    }

    function setUp() public {
        if (block.chainid != 8453) return;
        executor = new ArbExecutor();
    }

    // 供本测试合约作为巨鲸直接调用真实 V3/CL 池砸盘制造价差时的回调付款
    function uniswapV3SwapCallback(int256 amount0Delta, int256 amount1Delta, bytes calldata data)
        external
    {
        address tokenToPay = abi.decode(data, (address));
        uint256 owed = amount0Delta > 0 ? uint256(amount0Delta) : uint256(amount1Delta);
        require(IERC20(tokenToPay).transfer(msg.sender, owed), "whale pay failed");
    }

    function pancakeV3SwapCallback(int256 amount0Delta, int256 amount1Delta, bytes calldata data)
        external
    {
        address tokenToPay = abi.decode(data, (address));
        uint256 owed = amount0Delta > 0 ? uint256(amount0Delta) : uint256(amount1Delta);
        require(IERC20(tokenToPay).transfer(msg.sender, owed), "whale pay failed");
    }

    /// @notice 用真实 WETH 砸盘指定 V3/CL 池（WETH -> USDC），人为制造真实跨所价差
    function _dislocateV3PoolSellWeth(address pool, uint256 wethAmount) internal {
        vm.deal(address(this), wethAmount);
        IWETH(WETH).deposit{value: wethAmount}();
        bool zeroForOne = IUniswapV3Pool(pool).token0() == WETH;
        uint160 limit = zeroForOne ? MIN_SQRT_RATIO_PLUS_ONE : MAX_SQRT_RATIO_MINUS_ONE;
        IUniswapV3Pool(pool).swap(
            address(this), zeroForOne, int256(wethAmount), limit, abi.encode(WETH)
        );
    }

    /// @notice 用真实 WETH 砸盘指定 Aerodrome V2 池（WETH -> USDC），人为制造跨所价差
    function _dislocateAeroV2PoolSellWeth(address pool, uint256 wethAmount) internal {
        vm.deal(address(this), wethAmount);
        IWETH(WETH).deposit{value: wethAmount}();
        uint256 outUsdc = IAerodromeV2Pool(pool).getAmountOut(wethAmount, WETH);
        require(IERC20(WETH).transfer(pool, wethAmount), "aero transfer failed");
        bool zeroForOne = IUniswapV3Pool(pool).token0() == WETH;
        (uint256 a0, uint256 a1) = zeroForOne ? (uint256(0), outUsdc) : (outUsdc, uint256(0));
        IAerodromeV2Pool(pool).swap(a0, a1, address(this), "");
    }

    function testFork_RealUniV3ToAeroCL_ZeroCapitalArb() public onlyBaseFork {
        address uniV3Pool = IUniV3Factory(UNISWAP_V3_FACTORY).getPool(WETH, USDC, 500);
        address aeroClPool = IAeroCLFactory(AERODROME_CL_FACTORY).getPool(WETH, USDC, 100);
        require(uniV3Pool != address(0) && aeroClPool != address(0), "pools missing");

        // 砸盘 AeroCL（卖 80 WETH 换 USDC），使 AeroCL 上 WETH 偏便宜、UniV3 上 WETH 偏贵
        // 套利方向：第 0 跳在 UniV3 卖 WETH 换 USDC -> 第 1 跳在 AeroCL 用 USDC 买回更多 WETH
        _dislocateV3PoolSellWeth(aeroClPool, 80 ether);

        bool uniZfo = IUniswapV3Pool(uniV3Pool).token0() == WETH;
        bool aeroZfo = IUniswapV3Pool(aeroClPool).token0() == USDC;

        ArbExecutor.SwapStep[] memory steps = new ArbExecutor.SwapStep[](2);
        steps[0] = ArbExecutor.SwapStep({
            pool: uniV3Pool,
            protocol: executor.PROTOCOL_UNI_V3(),
            zeroForOne: uniZfo,
            tokenIn: WETH,
            tokenOut: USDC
        });
        steps[1] = ArbExecutor.SwapStep({
            pool: aeroClPool,
            protocol: executor.PROTOCOL_UNI_V3(),
            zeroForOne: aeroZfo,
            tokenIn: USDC,
            tokenOut: WETH
        });

        require(IERC20(WETH).balanceOf(address(executor)) == 0, "must start with 0 capital");
        uint256 profit = executor.executeArb(steps, 1 ether, 1, block.number + 1);
        require(profit > 0, "expected real profit on UniV3 -> AeroCL");
        require(IERC20(WETH).balanceOf(address(executor)) == profit, "profit mismatch");
    }

    function testFork_RealAeroV2HookToUniV3_ZeroCapitalArb() public onlyBaseFork {
        address aeroV2Pool = IAeroV2Factory(AERODROME_V2_FACTORY).getPool(WETH, USDC, false);
        address uniV3Pool = IUniV3Factory(UNISWAP_V3_FACTORY).getPool(WETH, USDC, 500);
        require(aeroV2Pool != address(0) && uniV3Pool != address(0), "pools missing");

        // 砸盘 AeroV2（卖 30 WETH 换 USDC），使 AeroV2 上 WETH 便宜、USDC 贵
        // 反过来先从 AeroV2 发起 Flash Swap：卖 USDC 换便宜 WETH，再在 UniV3 卖 WETH 换回更多 USDC
        // 或直接砸盘 UniV3 再从 AeroV2 发起 WETH -> USDC -> WETH（验证 AeroV2 `hook` 回调）
        _dislocateV3PoolSellWeth(uniV3Pool, 150 ether);

        bool aeroZfo = IUniswapV3Pool(aeroV2Pool).token0() == WETH;
        bool uniZfo = IUniswapV3Pool(uniV3Pool).token0() == USDC;

        ArbExecutor.SwapStep[] memory steps = new ArbExecutor.SwapStep[](2);
        steps[0] = ArbExecutor.SwapStep({
            pool: aeroV2Pool,
            protocol: executor.PROTOCOL_AERO_V2(),
            zeroForOne: aeroZfo,
            tokenIn: WETH,
            tokenOut: USDC
        });
        steps[1] = ArbExecutor.SwapStep({
            pool: uniV3Pool,
            protocol: executor.PROTOCOL_UNI_V3(),
            zeroForOne: uniZfo,
            tokenIn: USDC,
            tokenOut: WETH
        });

        require(IERC20(WETH).balanceOf(address(executor)) == 0, "must start with 0 capital");
        uint256 profit = executor.executeArb(steps, 0.5 ether, 1, block.number + 1);
        require(profit > 0, "expected real profit on AeroV2(hook) -> UniV3");
    }

    function testFork_RealPancakeV3CallbackToUniV3_ZeroCapitalArb() public onlyBaseFork {
        address cakeV3Pool = IUniV3Factory(PANCAKE_V3_FACTORY).getPool(WETH, USDC, 500);
        address uniV3Pool = IUniV3Factory(UNISWAP_V3_FACTORY).getPool(WETH, USDC, 500);
        require(cakeV3Pool != address(0) && uniV3Pool != address(0), "pools missing");

        // 砸盘 UniV3（卖 150 WETH 换 USDC），从 PancakeV3 发起 Flash Swap（验证 pancakeV3SwapCallback）
        _dislocateV3PoolSellWeth(uniV3Pool, 150 ether);

        bool cakeZfo = IUniswapV3Pool(cakeV3Pool).token0() == WETH;
        bool uniZfo = IUniswapV3Pool(uniV3Pool).token0() == USDC;

        ArbExecutor.SwapStep[] memory steps = new ArbExecutor.SwapStep[](2);
        steps[0] = ArbExecutor.SwapStep({
            pool: cakeV3Pool,
            protocol: executor.PROTOCOL_UNI_V3(),
            zeroForOne: cakeZfo,
            tokenIn: WETH,
            tokenOut: USDC
        });
        steps[1] = ArbExecutor.SwapStep({
            pool: uniV3Pool,
            protocol: executor.PROTOCOL_UNI_V3(),
            zeroForOne: uniZfo,
            tokenIn: USDC,
            tokenOut: WETH
        });

        require(IERC20(WETH).balanceOf(address(executor)) == 0, "must start with 0 capital");
        uint256 profit = executor.executeArb(steps, 0.5 ether, 1, block.number + 1);
        require(profit > 0, "expected real profit on PancakeV3 -> UniV3");
    }

    function testFork_RealPriorityOrderReactorExistsAndRevertsInvalidOrder() public onlyBaseFork {
        require(PRIORITY_ORDER_REACTOR.code.length > 0, "PriorityOrderReactor not deployed");
        address uniV3Pool = IUniV3Factory(UNISWAP_V3_FACTORY).getPool(WETH, USDC, 500);

        ArbExecutor.SwapStep[] memory steps = new ArbExecutor.SwapStep[](1);
        steps[0] = ArbExecutor.SwapStep({
            pool: uniV3Pool,
            protocol: executor.PROTOCOL_UNI_V3(),
            zeroForOne: IUniswapV3Pool(uniV3Pool).token0() == WETH,
            tokenIn: WETH,
            tokenOut: USDC
        });

        SignedOrder memory badOrder = SignedOrder({order: hex"deadbeef", sig: hex"1234"});
        vm.expectRevert();
        executor.fillUniswapX(PRIORITY_ORDER_REACTOR, badOrder, steps, 1, block.number + 1);
    }
}
