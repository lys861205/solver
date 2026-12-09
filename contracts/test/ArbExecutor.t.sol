// SPDX-License-Identifier: MIT
pragma solidity ^0.8.28;

import {
    ArbExecutor,
    IERC20,
    IPoolManager,
    IReactor,
    IUniswapV2Pair,
    IUniswapV3Pool,
    InputToken,
    OrderInfo,
    OutputToken,
    ResolvedOrder,
    SignedOrder,
    V4PoolKey,
    V4SwapParams
} from "../src/ArbExecutor.sol";

interface Vm {
    function prank(address) external;
    function roll(uint256) external;
    function warp(uint256) external;
    function deal(address, uint256) external;
    function expectRevert(bytes4) external;
    function expectRevert(bytes calldata) external;
}

contract MockERC20 is IERC20 {
    mapping(address => uint256) public override balanceOf;
    mapping(address => mapping(address => uint256)) public allowance;

    function mint(address to, uint256 amount) external {
        balanceOf[to] += amount;
    }

    function deposit() external payable {
        balanceOf[msg.sender] += msg.value;
    }

    function withdraw(uint256 wad) external {
        require(balanceOf[msg.sender] >= wad, "WETH: insufficient balance");
        balanceOf[msg.sender] -= wad;
        (bool ok,) = payable(msg.sender).call{value: wad}("");
        require(ok, "WETH: ETH transfer failed");
    }

    receive() external payable {}

    function transfer(address to, uint256 amount) external override returns (bool) {
        require(balanceOf[msg.sender] >= amount, "ERC20: insufficient balance");
        balanceOf[msg.sender] -= amount;
        balanceOf[to] += amount;
        return true;
    }

    function approve(address spender, uint256 amount) external override returns (bool) {
        allowance[msg.sender][spender] = amount;
        return true;
    }

    function transferFrom(address from, address to, uint256 amount) external override returns (bool) {
        require(balanceOf[from] >= amount, "ERC20: insufficient balance");
        require(allowance[from][msg.sender] >= amount, "ERC20: insufficient allowance");
        allowance[from][msg.sender] -= amount;
        balanceOf[from] -= amount;
        balanceOf[to] += amount;
        return true;
    }
}

/// @notice 模拟 Base UniswapX PriorityOrderReactor 的零本金回调流程
contract MockPriorityOrderReactor is IReactor {
    function executeWithCallback(
        SignedOrder calldata signedOrder,
        bytes calldata callbackData
    ) external payable override {
        (address swapper, address inputToken, uint256 inputAmount, address outputToken, uint256 outputAmount) =
            abi.decode(signedOrder.order, (address, address, uint256, address, uint256));

        // 1. 模拟 Permit2 从用户钱包先转入 inputToken 到 Filler（ArbExecutor）
        IERC20(inputToken).transferFrom(swapper, msg.sender, inputAmount);

        // 2. 构造 ResolvedOrder 并回调 Filler
        ResolvedOrder[] memory resolved = new ResolvedOrder[](1);
        OutputToken[] memory outs = new OutputToken[](1);
        outs[0] = OutputToken({token: outputToken, amount: outputAmount, recipient: swapper});
        resolved[0] = ResolvedOrder({
            info: OrderInfo({
                reactor: address(this),
                swapper: swapper,
                nonce: 1,
                deadline: block.timestamp + 600,
                additionalValidationContract: address(0),
                additionalValidationData: ""
            }),
            input: InputToken({token: inputToken, amount: inputAmount, maxAmount: inputAmount}),
            outputs: outs,
            sig: signedOrder.sig,
            hash: keccak256(signedOrder.order)
        });

        ArbExecutor(payable(msg.sender)).reactorCallback(resolved, callbackData);

        // 3. 交付用户应得的 outputAmount（支持 ERC20 与原生 ETH `address(0)`）
        if (outputToken == address(0)) {
            require(address(this).balance >= outputAmount, "Reactor: insufficient ETH");
            (bool ok,) = payable(swapper).call{value: outputAmount}("");
            require(ok, "Reactor: ETH transfer failed");
        } else {
            IERC20(outputToken).transferFrom(msg.sender, swapper, outputAmount);
        }
    }

    receive() external payable {}
}

/// @notice 模拟支持多输出（如用户主输出 + Uniswap 前端 25bps 手续费输出）的 PriorityOrderReactor
contract MockMultiOutputPriorityOrderReactor is IReactor {
    function executeWithCallback(
        SignedOrder calldata signedOrder,
        bytes calldata callbackData
    ) external payable override {
        (
            address swapper,
            address feeRecipient,
            address inputToken,
            uint256 inputAmount,
            address outputToken,
            uint256 userOutputAmount,
            uint256 feeOutputAmount
        ) = abi.decode(
            signedOrder.order, (address, address, address, uint256, address, uint256, uint256)
        );

        IERC20(inputToken).transferFrom(swapper, msg.sender, inputAmount);

        ResolvedOrder[] memory resolved = new ResolvedOrder[](1);
        OutputToken[] memory outs = new OutputToken[](2);
        outs[0] = OutputToken({token: outputToken, amount: userOutputAmount, recipient: swapper});
        outs[1] = OutputToken({token: outputToken, amount: feeOutputAmount, recipient: feeRecipient});
        resolved[0] = ResolvedOrder({
            info: OrderInfo({
                reactor: address(this),
                swapper: swapper,
                nonce: 2,
                deadline: block.timestamp + 600,
                additionalValidationContract: address(0),
                additionalValidationData: ""
            }),
            input: InputToken({token: inputToken, amount: inputAmount, maxAmount: inputAmount}),
            outputs: outs,
            sig: signedOrder.sig,
            hash: keccak256(signedOrder.order)
        });

        ArbExecutor(payable(msg.sender)).reactorCallback(resolved, callbackData);

        IERC20(outputToken).transferFrom(msg.sender, swapper, userOutputAmount);
        IERC20(outputToken).transferFrom(msg.sender, feeRecipient, feeOutputAmount);
    }
}

/// @notice 遵循标准 Uniswap V2 恒定乘积 + Flash Swap 回调机制的测试池
contract MockUniV2Pair is IUniswapV2Pair {
    address public override token0;
    address public override token1;
    uint112 public reserve0;
    uint112 public reserve1;

    constructor(address _t0, address _t1) {
        token0 = _t0;
        token1 = _t1;
    }

    function sync() external {
        reserve0 = uint112(IERC20(token0).balanceOf(address(this)));
        reserve1 = uint112(IERC20(token1).balanceOf(address(this)));
    }

    function getReserves() external view override returns (uint112, uint112, uint32) {
        return (reserve0, reserve1, 0);
    }

    function swap(
        uint256 amount0Out,
        uint256 amount1Out,
        address to,
        bytes calldata data
    ) external override {
        require(amount0Out > 0 || amount1Out > 0, "V2: INSUFFICIENT_OUTPUT");
        if (amount0Out > 0) IERC20(token0).transfer(to, amount0Out);
        if (amount1Out > 0) IERC20(token1).transfer(to, amount1Out);

        if (data.length > 0) {
            ArbExecutor(payable(to)).uniswapV2Call(msg.sender, amount0Out, amount1Out, data);
        }

        uint256 bal0 = IERC20(token0).balanceOf(address(this));
        uint256 bal1 = IERC20(token1).balanceOf(address(this));

        uint256 amount0In = bal0 > uint256(reserve0) - amount0Out ? bal0 - (uint256(reserve0) - amount0Out) : 0;
        uint256 amount1In = bal1 > uint256(reserve1) - amount1Out ? bal1 - (uint256(reserve1) - amount1Out) : 0;
        require(amount0In > 0 || amount1In > 0, "V2: INSUFFICIENT_INPUT");

        uint256 bal0Adjusted = bal0 * 1000 - amount0In * 3;
        uint256 bal1Adjusted = bal1 * 1000 - amount1In * 3;
        require(bal0Adjusted * bal1Adjusted >= uint256(reserve0) * uint256(reserve1) * 1_000_000, "V2: K");

        reserve0 = uint112(bal0);
        reserve1 = uint112(bal1);
    }
}

/// @notice 遵循标准 Uniswap V3 回调机制的线性汇率测试池（支持 Flash Swap 与普通 Swap）
contract MockUniV3Pool is IUniswapV3Pool {
    address public override token0;
    address public override token1;
    /// rateBps: 1 token0 = rateBps / 10000 token1
    uint256 public rateBps;
    /// 可选用于测试入口状态断言的模拟 sqrtPriceX96（0 时由 slot0 返回默认 2^96）
    uint160 public mockSqrtPriceX96;

    constructor(address _t0, address _t1, uint256 _rateBps) {
        token0 = _t0;
        token1 = _t1;
        rateBps = _rateBps;
    }

    function setMockSqrtPriceX96(uint160 _sp) external {
        mockSqrtPriceX96 = _sp;
    }

    function slot0()
        external
        view
        returns (uint160 sqrtPriceX96, int24 tick, uint16, uint16, uint16, uint8, bool)
    {
        uint160 sp = mockSqrtPriceX96 == 0 ? uint160(1 << 96) : mockSqrtPriceX96;
        return (sp, 0, 0, 0, 0, 0, true);
    }

    function swap(
        address recipient,
        bool zeroForOne,
        int256 amountSpecified,
        uint160,
        bytes calldata data
    ) external override returns (int256 amount0, int256 amount1) {
        require(amountSpecified != 0, "V3: zero amount");
        uint256 amountIn;
        uint256 amountOut;
        if (amountSpecified > 0) {
            amountIn = uint256(amountSpecified);
            // 0.05% fee
            uint256 amountInAfterFee = (amountIn * 9995) / 10_000;
            amountOut = zeroForOne
                ? (amountInAfterFee * rateBps) / 10_000
                : (amountInAfterFee * 10_000) / rateBps;
        } else {
            // exactOutput 模式：按 0.05% 手续费向上取整计算应付 amountIn
            amountOut = uint256(-amountSpecified);
            uint256 amountInBeforeFee = zeroForOne
                ? (amountOut * 10_000 + rateBps - 1) / rateBps
                : (amountOut * rateBps + 10_000 - 1) / 10_000;
            amountIn = (amountInBeforeFee * 10_000 + 9994) / 9995;
        }

        if (zeroForOne) {
            IERC20(token1).transfer(recipient, amountOut);
            amount0 = int256(amountIn);
            amount1 = -int256(amountOut);
            uint256 balBefore = IERC20(token0).balanceOf(address(this));
            ArbExecutor(payable(msg.sender)).uniswapV3SwapCallback(amount0, amount1, data);
            require(IERC20(token0).balanceOf(address(this)) >= balBefore + amountIn, "V3: IIA");
        } else {
            IERC20(token0).transfer(recipient, amountOut);
            amount0 = -int256(amountOut);
            amount1 = int256(amountIn);
            uint256 balBefore = IERC20(token1).balanceOf(address(this));
            ArbExecutor(payable(msg.sender)).uniswapV3SwapCallback(amount0, amount1, data);
            require(IERC20(token1).balanceOf(address(this)) >= balBefore + amountIn, "V3: IIA");
        }
    }
}

contract ArbExecutorTest {
    Vm internal constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    MockERC20 internal weth;
    MockERC20 internal usdc;
    MockERC20 internal cbbtc;
    ArbExecutor internal executor;

    function setUp() public {
        weth = new MockERC20();
        usdc = new MockERC20();
        cbbtc = new MockERC20();
        executor = new ArbExecutor();
    }

    function testZeroCapitalV2ToV3FlashSwapArb() public {
        // V2 池：100 WETH / 108 USDC（1 WETH -> ~1.07 USDC）
        MockUniV2Pair v2 = new MockUniV2Pair(address(weth), address(usdc));
        weth.mint(address(v2), 100 ether);
        usdc.mint(address(v2), 108 ether);
        v2.sync();

        // V3 池：1 WETH = 1.00 USDC（用 USDC 换回更多 WETH）
        MockUniV3Pool v3 = new MockUniV3Pool(address(weth), address(usdc), 10_000);
        weth.mint(address(v3), 100 ether);
        usdc.mint(address(v3), 100 ether);

        // 确认合约初始本金严格为 0
        require(weth.balanceOf(address(executor)) == 0, "initial WETH must be 0");

        ArbExecutor.SwapStep[] memory steps = new ArbExecutor.SwapStep[](2);
        steps[0] = ArbExecutor.SwapStep({
            pool: address(v2),
            protocol: executor.PROTOCOL_UNI_V2(),
            zeroForOne: true,
            tokenIn: address(weth),
            tokenOut: address(usdc)
        });
        steps[1] = ArbExecutor.SwapStep({
            pool: address(v3),
            protocol: executor.PROTOCOL_UNI_V3(),
            zeroForOne: false,
            tokenIn: address(usdc),
            tokenOut: address(weth)
        });

        uint256 profit = executor.executeArb(steps, 1 ether, 0.01 ether, block.number + 2);
        require(profit > 0.05 ether, "expected >0.05 ETH profit");
        require(weth.balanceOf(address(executor)) == profit, "balance mismatch");

        // 验证 Owner 提取利润到冷钱包
        address coldWallet = address(0xC01D);
        executor.withdrawToken(address(weth), coldWallet);
        require(weth.balanceOf(coldWallet) == profit, "withdraw failed");
        require(weth.balanceOf(address(executor)) == 0, "executor should be empty");
    }

    function testZeroCapitalV3ToV2FlashSwapArb() public {
        // V3 池：1 WETH = 1.08 USDC（从 V3 发起 Flash Swap 借出 USDC）
        MockUniV3Pool v3 = new MockUniV3Pool(address(weth), address(usdc), 10_800);
        weth.mint(address(v3), 100 ether);
        usdc.mint(address(v3), 108 ether);

        // V2 池：100 WETH / 100 USDC（用 1.08 USDC 换回 >1 WETH）
        MockUniV2Pair v2 = new MockUniV2Pair(address(weth), address(usdc));
        weth.mint(address(v2), 100 ether);
        usdc.mint(address(v2), 100 ether);
        v2.sync();

        ArbExecutor.SwapStep[] memory steps = new ArbExecutor.SwapStep[](2);
        steps[0] = ArbExecutor.SwapStep({
            pool: address(v3),
            protocol: executor.PROTOCOL_UNI_V3(),
            zeroForOne: true,
            tokenIn: address(weth),
            tokenOut: address(usdc)
        });
        steps[1] = ArbExecutor.SwapStep({
            pool: address(v2),
            protocol: executor.PROTOCOL_UNI_V2(),
            zeroForOne: false,
            tokenIn: address(usdc),
            tokenOut: address(weth)
        });

        uint256 profit = executor.executeArb(steps, 1 ether, 0.01 ether, block.number + 2);
        require(profit > 0.05 ether, "expected >0.05 ETH profit from V3->V2");
    }

    function testZeroCapitalThreeHopTriangularArb() public {
        // WETH -> USDC (1:1.05) -> CBBTC (1:1.05) -> WETH (1:1.00)
        MockUniV2Pair p1 = new MockUniV2Pair(address(weth), address(usdc));
        weth.mint(address(p1), 100 ether);
        usdc.mint(address(p1), 105 ether);
        p1.sync();

        MockUniV2Pair p2 = new MockUniV2Pair(address(usdc), address(cbbtc));
        usdc.mint(address(p2), 100 ether);
        cbbtc.mint(address(p2), 105 ether);
        p2.sync();

        MockUniV3Pool p3 = new MockUniV3Pool(address(cbbtc), address(weth), 10_000);
        cbbtc.mint(address(p3), 100 ether);
        weth.mint(address(p3), 100 ether);

        ArbExecutor.SwapStep[] memory steps = new ArbExecutor.SwapStep[](3);
        steps[0] = ArbExecutor.SwapStep(address(p1), 0, true, address(weth), address(usdc));
        steps[1] = ArbExecutor.SwapStep(address(p2), 0, true, address(usdc), address(cbbtc));
        steps[2] = ArbExecutor.SwapStep(address(p3), 1, true, address(cbbtc), address(weth));

        uint256 profit = executor.executeArb(steps, 1 ether, 0.01 ether, 0);
        require(profit > 0.05 ether, "expected >0.05 ETH 3-hop profit");
    }

    function testRevertWhenExpired() public {
        ArbExecutor.SwapStep[] memory steps = new ArbExecutor.SwapStep[](2);
        uint256 curBlock = block.number;
        uint256 expiredMaxBlock = curBlock > 1 ? curBlock - 1 : 1;
        if (curBlock <= expiredMaxBlock) {
            vm.roll(expiredMaxBlock + 1);
        }
        vm.expectRevert(
            abi.encodeWithSelector(ArbExecutor.Expired.selector, block.number, expiredMaxBlock)
        );
        executor.executeArb(steps, 1 ether, 1, expiredMaxBlock);
    }

    function testRevertWhenUnprofitable() public {
        MockUniV2Pair v2 = new MockUniV2Pair(address(weth), address(usdc));
        weth.mint(address(v2), 100 ether);
        usdc.mint(address(v2), 100 ether);
        v2.sync();

        MockUniV3Pool v3 = new MockUniV3Pool(address(weth), address(usdc), 10_000);
        weth.mint(address(v3), 100 ether);
        usdc.mint(address(v3), 100 ether);

        ArbExecutor.SwapStep[] memory steps = new ArbExecutor.SwapStep[](2);
        steps[0] = ArbExecutor.SwapStep(address(v2), 0, true, address(weth), address(usdc));
        steps[1] = ArbExecutor.SwapStep(address(v3), 1, false, address(usdc), address(weth));

        vm.expectRevert(abi.encodeWithSelector(ArbExecutor.InsufficientProfit.selector, 0, 1));
        executor.executeArb(steps, 1 ether, 1, 0);
    }

    function testRevertUnauthorizedCallerAndSpoofedCallback() public {
        ArbExecutor.SwapStep[] memory steps = new ArbExecutor.SwapStep[](2);

        vm.prank(address(0xBAD));
        vm.expectRevert(ArbExecutor.Unauthorized.selector);
        executor.executeArb(steps, 1 ether, 1, 0);

        vm.prank(address(0xBAD));
        vm.expectRevert(ArbExecutor.InvalidCallback.selector);
        executor.uniswapV2Call(address(executor), 1 ether, 0, "");

        vm.prank(address(0xBAD));
        vm.expectRevert(ArbExecutor.InvalidCallback.selector);
        executor.uniswapV3SwapCallback(1 ether, -1 ether, "");

        ResolvedOrder[] memory emptyResolved = new ResolvedOrder[](0);
        vm.prank(address(0xBAD));
        vm.expectRevert(ArbExecutor.InvalidCallback.selector);
        executor.reactorCallback(emptyResolved, "");
    }

    function testZeroCapitalUniswapXIntentFill() public {
        MockPriorityOrderReactor reactor = new MockPriorityOrderReactor();
        executor.setAllowedReactor(address(reactor), true);
        address swapper = address(0x5A00);

        // 准备 V3 池：1 USDC = 1.00 WETH (0.05% fee)
        MockUniV3Pool v3 = new MockUniV3Pool(address(weth), address(usdc), 10_000);
        weth.mint(address(v3), 100 ether);
        usdc.mint(address(v3), 100 ether);

        // 用户持有 1 USDC，授权给 Reactor，愿意至少换回 0.96 WETH
        usdc.mint(swapper, 1 ether);
        vm.prank(swapper);
        usdc.approve(address(reactor), 1 ether);

        // 确认合约初始 0 本金
        require(weth.balanceOf(address(executor)) == 0, "initial WETH must be 0");
        require(usdc.balanceOf(address(executor)) == 0, "initial USDC must be 0");

        SignedOrder memory signed = SignedOrder({
            order: abi.encode(swapper, address(usdc), uint256(1 ether), address(weth), uint256(0.96 ether)),
            sig: hex"1234"
        });

        ArbExecutor.SwapStep[] memory steps = new ArbExecutor.SwapStep[](1);
        steps[0] = ArbExecutor.SwapStep({
            pool: address(v3),
            protocol: executor.PROTOCOL_UNI_V3(),
            zeroForOne: false,
            tokenIn: address(usdc),
            tokenOut: address(weth)
        });

        uint256 profit = executor.fillUniswapX(address(reactor), signed, steps, 0.01 ether, 0);
        require(profit > 0.03 ether, "expected >0.03 ETH intent surplus profit");
        require(weth.balanceOf(swapper) == 0.96 ether, "swapper must receive exact required output");
        require(weth.balanceOf(address(executor)) == profit, "profit must remain in ArbExecutor");
    }

    function testZeroCapitalUniswapXNativeEthOutputFill() public {
        MockPriorityOrderReactor reactor = new MockPriorityOrderReactor();
        executor.setAllowedReactor(address(reactor), true);
        address swapper = address(0x5A09);

        // 给 Mock WETH 注入 ETH 准备金以支持 withdraw 解包
        vm.deal(address(weth), 100 ether);

        MockUniV3Pool v3 = new MockUniV3Pool(address(weth), address(usdc), 10_000);
        weth.mint(address(v3), 100 ether);
        usdc.mint(address(v3), 100 ether);

        usdc.mint(swapper, 1 ether);
        vm.prank(swapper);
        usdc.approve(address(reactor), 1 ether);

        // 用户意图单输出为原生 ETH（address(0)），至少 0.96 ETH；路由末跳输出 WETH
        SignedOrder memory signed = SignedOrder({
            order: abi.encode(swapper, address(usdc), uint256(1 ether), address(0), uint256(0.96 ether)),
            sig: hex"1234"
        });

        ArbExecutor.SwapStep[] memory steps = new ArbExecutor.SwapStep[](1);
        steps[0] = ArbExecutor.SwapStep({
            pool: address(v3),
            protocol: executor.PROTOCOL_UNI_V3(),
            zeroForOne: false,
            tokenIn: address(usdc),
            tokenOut: address(weth)
        });

        uint256 swapperEthBefore = swapper.balance;
        uint256 profit =
            executor.fillUniswapX(address(reactor), signed, steps, 0.01 ether, block.number + 2);
        require(profit > 0.03 ether, "expected >0.03 WETH surplus profit on native ETH fill");
        require(swapper.balance - swapperEthBefore == 0.96 ether, "swapper must receive native ETH");
        require(weth.balanceOf(address(executor)) == profit, "surplus must stay as WETH");
    }

    function testRevertUniswapXWhenExpired() public {
        MockPriorityOrderReactor reactor = new MockPriorityOrderReactor();
        SignedOrder memory signed = SignedOrder({order: "", sig: ""});
        ArbExecutor.SwapStep[] memory steps = new ArbExecutor.SwapStep[](1);
        steps[0] = ArbExecutor.SwapStep(address(0x1), 1, false, address(usdc), address(weth));

        vm.roll(100);
        vm.expectRevert(abi.encodeWithSelector(ArbExecutor.Expired.selector, 100, 99));
        executor.fillUniswapX(address(reactor), signed, steps, 1, 99);
    }

    function testRevertUniswapXIntentWhenUnprofitable() public {
        MockPriorityOrderReactor reactor = new MockPriorityOrderReactor();
        executor.setAllowedReactor(address(reactor), true);
        address swapper = address(0x5A01);

        MockUniV3Pool v3 = new MockUniV3Pool(address(weth), address(usdc), 10_000);
        weth.mint(address(v3), 100 ether);
        usdc.mint(address(v3), 100 ether);

        usdc.mint(swapper, 1 ether);
        vm.prank(swapper);
        usdc.approve(address(reactor), 1 ether);

        // 用户索要 1.05 WETH，超过池子能换出的 ~0.9995 WETH => 必须 Revert
        SignedOrder memory signed = SignedOrder({
            order: abi.encode(swapper, address(usdc), uint256(1 ether), address(weth), uint256(1.05 ether)),
            sig: hex"1234"
        });

        ArbExecutor.SwapStep[] memory steps = new ArbExecutor.SwapStep[](1);
        steps[0] = ArbExecutor.SwapStep(address(v3), 1, false, address(usdc), address(weth));

        vm.expectRevert(abi.encodeWithSelector(ArbExecutor.InsufficientProfit.selector, 0, 1));
        executor.fillUniswapX(address(reactor), signed, steps, 1, 0);
    }

    function testZeroCapitalUniswapXMultiOutputInterfaceFeeFill() public {
        MockMultiOutputPriorityOrderReactor reactor = new MockMultiOutputPriorityOrderReactor();
        executor.setAllowedReactor(address(reactor), true);
        address swapper = address(0x5A02);
        address feeCollector = address(0xFEE1);

        MockUniV3Pool v3 = new MockUniV3Pool(address(weth), address(usdc), 10_000);
        weth.mint(address(v3), 100 ether);
        usdc.mint(address(v3), 100 ether);

        usdc.mint(swapper, 1 ether);
        vm.prank(swapper);
        usdc.approve(address(reactor), 1 ether);

        // 用户获得 0.95 WETH + 前端费地址获得 0.01 WETH（共需 0.96 WETH），池子产出 ~0.9995 WETH
        SignedOrder memory signed = SignedOrder({
            order: abi.encode(
                swapper,
                feeCollector,
                address(usdc),
                uint256(1 ether),
                address(weth),
                uint256(0.95 ether),
                uint256(0.01 ether)
            ),
            sig: hex"1234"
        });

        ArbExecutor.SwapStep[] memory steps = new ArbExecutor.SwapStep[](1);
        steps[0] = ArbExecutor.SwapStep(address(v3), 1, false, address(usdc), address(weth));

        uint256 profit = executor.fillUniswapX(address(reactor), signed, steps, 0.01 ether, 0);
        require(profit > 0.03 ether, "expected >0.03 ETH profit after multi-output fill");
        require(weth.balanceOf(swapper) == 0.95 ether, "swapper output mismatch");
        require(weth.balanceOf(feeCollector) == 0.01 ether, "feeCollector output mismatch");
        require(weth.balanceOf(address(executor)) == profit, "executor profit mismatch");
    }

    function testZeroCapitalBatchArbMultipleBaseTokens() public {
        // 闭环 1（WETH 本位）：WETH -> USDC (V2 1:1.08) -> WETH (V3 1:1.00)
        MockUniV2Pair v2a = new MockUniV2Pair(address(weth), address(usdc));
        weth.mint(address(v2a), 100 ether);
        usdc.mint(address(v2a), 108 ether);
        v2a.sync();
        MockUniV3Pool v3a = new MockUniV3Pool(address(weth), address(usdc), 10_000);
        weth.mint(address(v3a), 100 ether);
        usdc.mint(address(v3a), 100 ether);

        // 闭环 2（USDC 本位）：USDC -> CBBTC (V2 1:1.08) -> USDC (V3 1:1.00)
        MockUniV2Pair v2b = new MockUniV2Pair(address(usdc), address(cbbtc));
        usdc.mint(address(v2b), 100 ether);
        cbbtc.mint(address(v2b), 108 ether);
        v2b.sync();
        MockUniV3Pool v3b = new MockUniV3Pool(address(usdc), address(cbbtc), 10_000);
        usdc.mint(address(v3b), 100 ether);
        cbbtc.mint(address(v3b), 100 ether);

        ArbExecutor.ArbParams[] memory batch = new ArbExecutor.ArbParams[](2);
        batch[0].steps = new ArbExecutor.SwapStep[](2);
        batch[0].steps[0] = ArbExecutor.SwapStep(address(v2a), 0, true, address(weth), address(usdc));
        batch[0].steps[1] = ArbExecutor.SwapStep(address(v3a), 1, false, address(usdc), address(weth));
        batch[0].amountIn = 1 ether;
        batch[0].minProfit = 0.01 ether;

        batch[1].steps = new ArbExecutor.SwapStep[](2);
        batch[1].steps[0] = ArbExecutor.SwapStep(address(v2b), 0, true, address(usdc), address(cbbtc));
        batch[1].steps[1] = ArbExecutor.SwapStep(address(v3b), 1, false, address(cbbtc), address(usdc));
        batch[1].amountIn = 1 ether;
        batch[1].minProfit = 0.01 ether;

        uint256[] memory profits = executor.executeBatchArb(batch, block.number + 2);
        require(profits.length == 2, "expected 2 profits");
        require(profits[0] > 0.05 ether, "expected >0.05 WETH profit");
        require(profits[1] > 0.05 ether, "expected >0.05 USDC profit");
        require(weth.balanceOf(address(executor)) == profits[0], "WETH balance mismatch");
        require(usdc.balanceOf(address(executor)) == profits[1], "USDC balance mismatch");
    }

    function _packStep(address pool, uint8 protocol, bool zeroForOne, address tokenOut)
        internal
        pure
        returns (bytes memory)
    {
        uint8 flags = (protocol << 1) | (zeroForOne ? 1 : 0);
        return abi.encodePacked(pool, flags, tokenOut);
    }

    function testZeroCapitalPackedV2ToV3FlashSwapArb() public {
        MockUniV2Pair v2 = new MockUniV2Pair(address(weth), address(usdc));
        weth.mint(address(v2), 100 ether);
        usdc.mint(address(v2), 108 ether);
        v2.sync();

        MockUniV3Pool v3 = new MockUniV3Pool(address(weth), address(usdc), 10_000);
        weth.mint(address(v3), 100 ether);
        usdc.mint(address(v3), 100 ether);

        bytes memory packed = bytes.concat(
            _packStep(address(v2), 0, true, address(usdc)),
            _packStep(address(v3), 1, false, address(weth))
        );

        uint256 profit =
            executor.executeArbPacked(address(weth), packed, 1 ether, 0.01 ether, uint64(block.number + 2));
        require(profit > 0.05 ether, "expected >0.05 ETH packed profit");
        require(weth.balanceOf(address(executor)) == profit, "packed profit balance mismatch");
    }

    function testZeroCapitalPackedThreeHopTriangularArb() public {
        MockUniV2Pair p1 = new MockUniV2Pair(address(weth), address(usdc));
        weth.mint(address(p1), 100 ether);
        usdc.mint(address(p1), 106 ether);
        p1.sync();

        MockUniV2Pair p2 = new MockUniV2Pair(address(usdc), address(cbbtc));
        usdc.mint(address(p2), 100 ether);
        cbbtc.mint(address(p2), 106 ether);
        p2.sync();

        MockUniV3Pool p3 = new MockUniV3Pool(address(cbbtc), address(weth), 10_000);
        cbbtc.mint(address(p3), 100 ether);
        weth.mint(address(p3), 100 ether);

        bytes memory packed = bytes.concat(
            _packStep(address(p1), 0, true, address(usdc)),
            _packStep(address(p2), 0, true, address(cbbtc)),
            _packStep(address(p3), 1, true, address(weth))
        );

        uint256 profit =
            executor.executeArbPacked(address(weth), packed, 1 ether, 0.01 ether, 0);
        require(profit > 0.05 ether, "expected >0.05 ETH packed 3-hop profit");
        require(weth.balanceOf(address(executor)) == profit, "packed 3-hop profit mismatch");
    }

    function testZeroCapitalBatchArbPackedMultipleBaseTokens() public {
        MockUniV2Pair v2a = new MockUniV2Pair(address(weth), address(usdc));
        weth.mint(address(v2a), 100 ether);
        usdc.mint(address(v2a), 108 ether);
        v2a.sync();
        MockUniV3Pool v3a = new MockUniV3Pool(address(weth), address(usdc), 10_000);
        weth.mint(address(v3a), 100 ether);
        usdc.mint(address(v3a), 100 ether);

        MockUniV2Pair v2b = new MockUniV2Pair(address(usdc), address(cbbtc));
        usdc.mint(address(v2b), 100 ether);
        cbbtc.mint(address(v2b), 108 ether);
        v2b.sync();
        MockUniV3Pool v3b = new MockUniV3Pool(address(usdc), address(cbbtc), 10_000);
        usdc.mint(address(v3b), 100 ether);
        cbbtc.mint(address(v3b), 100 ether);

        ArbExecutor.PackedArbParams[] memory batch = new ArbExecutor.PackedArbParams[](2);
        batch[0] = ArbExecutor.PackedArbParams({
            baseToken: address(weth),
            packedSteps: bytes.concat(
                _packStep(address(v2a), 0, true, address(usdc)),
                _packStep(address(v3a), 1, false, address(weth))
            ),
            amountIn: 1 ether,
            minProfit: 0.01 ether,
            ethRateWad: 1e18
        });
        batch[1] = ArbExecutor.PackedArbParams({
            baseToken: address(usdc),
            packedSteps: bytes.concat(
                _packStep(address(v2b), 0, true, address(cbbtc)),
                _packStep(address(v3b), 1, false, address(usdc))
            ),
            amountIn: 1 ether,
            minProfit: 0.01 ether,
            ethRateWad: 1e18
        });

        uint256[] memory profits =
            executor.executeBatchArbPacked(batch, uint64(block.number + 2), 0.1 ether);
        require(profits.length == 2, "expected 2 packed batch profits");
        require(profits[0] > 0.05 ether && profits[1] > 0.05 ether, "packed batch profit too low");
    }

    function testOperatorRoleSeparationAndRevocation() public {
        address hotBot = address(0xB07);
        address attacker = address(0xBAD1);

        // 准备套利池
        MockUniV2Pair v2 = new MockUniV2Pair(address(weth), address(usdc));
        weth.mint(address(v2), 100 ether);
        usdc.mint(address(v2), 108 ether);
        v2.sync();
        MockUniV3Pool v3 = new MockUniV3Pool(address(weth), address(usdc), 10_000);
        weth.mint(address(v3), 100 ether);
        usdc.mint(address(v3), 100 ether);

        bytes memory packed = bytes.concat(
            _packStep(address(v2), 0, true, address(usdc)),
            _packStep(address(v3), 1, false, address(weth))
        );

        // 非 owner 不能设置 operator
        vm.prank(attacker);
        vm.expectRevert(ArbExecutor.Unauthorized.selector);
        executor.setOperator(hotBot);

        // owner 授权热钱包为 operator
        executor.setOperator(hotBot);
        require(executor.operator() == hotBot, "operator mismatch");

        // 热钱包可以正常执行套利，利润留在合约内
        vm.prank(hotBot);
        uint256 profit = executor.executeArbPacked(address(weth), packed, 1 ether, 0.01 ether, 0);
        require(profit > 0.05 ether, "operator arb failed");

        // 热钱包无权提现利润、无权更改 operator、无权转移所有权
        vm.prank(hotBot);
        vm.expectRevert(ArbExecutor.Unauthorized.selector);
        executor.withdrawToken(address(weth), hotBot);

        vm.prank(hotBot);
        vm.expectRevert(ArbExecutor.Unauthorized.selector);
        executor.withdrawETH(payable(hotBot));

        vm.prank(hotBot);
        vm.expectRevert(ArbExecutor.Unauthorized.selector);
        executor.setOperator(attacker);

        vm.prank(hotBot);
        vm.expectRevert(ArbExecutor.Unauthorized.selector);
        executor.transferOwnership(hotBot);

        // owner 吊销热钱包后，热钱包立刻失去执行权限
        executor.setOperator(address(0));
        vm.prank(hotBot);
        vm.expectRevert(ArbExecutor.Unauthorized.selector);
        executor.executeArbPacked(address(weth), packed, 1 ether, 0.01 ether, 0);

        // 仅 owner（冷钱包）可安全提走利润
        address coldWallet = address(0xC01D);
        executor.withdrawToken(address(weth), coldWallet);
        require(weth.balanceOf(coldWallet) == profit, "cold wallet withdraw failed");
    }

    function testTwoStepOwnershipTransfer() public {
        address newOwner = address(0x9999);
        address randomUser = address(0x8888);

        // 禁止转移给零地址
        vm.expectRevert(ArbExecutor.Unauthorized.selector);
        executor.transferOwnership(address(0));

        // 第一步：发起转移，此时 owner 仍未变更
        executor.transferOwnership(newOwner);
        require(executor.pendingOwner() == newOwner, "pendingOwner mismatch");
        require(executor.owner() == address(this), "owner should not change before accept");

        // 非 pendingOwner 不能 accept
        vm.prank(randomUser);
        vm.expectRevert(ArbExecutor.Unauthorized.selector);
        executor.acceptOwnership();

        // 第二步：由 newOwner 确认接任
        vm.prank(newOwner);
        executor.acceptOwnership();
        require(executor.owner() == newOwner, "owner did not update");
        require(executor.pendingOwner() == address(0), "pendingOwner not cleared");

        // 旧 owner 失去管理权限
        vm.expectRevert(ArbExecutor.Unauthorized.selector);
        executor.setOperator(randomUser);
    }

    function testWithdrawTokensBatchAndOwnerOnly() public {
        address hotBot = address(0xB07);
        address coldWallet = address(0xC01D);
        executor.setOperator(hotBot);

        // 模拟合约内沉淀了 WETH 和 USDC 利润，CBBTC 余额为 0
        weth.mint(address(executor), 2 ether);
        usdc.mint(address(executor), 500 ether);

        address[] memory tokens = new address[](3);
        tokens[0] = address(weth);
        tokens[1] = address(usdc);
        tokens[2] = address(cbbtc);

        // 热钱包无权批量提现
        vm.prank(hotBot);
        vm.expectRevert(ArbExecutor.Unauthorized.selector);
        executor.withdrawTokens(tokens, hotBot);

        // 冷钱包一笔交易批量提走全部有余额的币种，零余额币种安全跳过
        executor.withdrawTokens(tokens, coldWallet);
        require(weth.balanceOf(coldWallet) == 2 ether, "batch withdraw WETH failed");
        require(usdc.balanceOf(coldWallet) == 500 ether, "batch withdraw USDC failed");
        require(cbbtc.balanceOf(coldWallet) == 0, "zero-balance token should remain 0");
        require(weth.balanceOf(address(executor)) == 0, "executor WETH not drained");
        require(usdc.balanceOf(address(executor)) == 0, "executor USDC not drained");
    }

    function testCompromisedOperatorCannotDrainViaEvilPoolsOrEvilReactor() public {
        address hotBot = address(0xB07);
        executor.setOperator(hotBot);

        // 模拟合约内已沉淀 10 WETH + 1000 USDC 利润
        weth.mint(address(executor), 10 ether);
        usdc.mint(address(executor), 1000 ether);

        // 攻击 1：伪造 FlashPool + 伪造 NestedV3Pool（不实际转入 token，企图凭假返回值盗取 10 WETH）
        EvilFakeV3Pool evilFlash = new EvilFakeV3Pool(address(weth), address(usdc), false);
        EvilFakeV3Pool evilNested = new EvilFakeV3Pool(address(weth), address(usdc), false);
        bytes memory packedFake = bytes.concat(
            _packStep(address(evilFlash), 1, true, address(usdc)),
            _packStep(address(evilNested), 1, false, address(weth))
        );
        vm.prank(hotBot);
        vm.expectRevert(ArbExecutor.InvalidCallback.selector);
        executor.executeArbPacked(address(weth), packedFake, 10 ether, 1, 0);

        // 攻击 2：FlashPool 确实转 1 wei USDC，但嵌套 V3 池试图超额索取 500 USDC 或篡改 data 索取 WETH
        EvilFakeV3Pool evilFlashWithDust = new EvilFakeV3Pool(address(weth), address(usdc), true);
        usdc.mint(address(evilFlashWithDust), 1 ether);
        EvilOverchargeNestedV3Pool evilOvercharge = new EvilOverchargeNestedV3Pool(address(weth));
        bytes memory packedOvercharge = bytes.concat(
            _packStep(address(evilFlashWithDust), 1, true, address(usdc)),
            _packStep(address(evilOvercharge), 1, false, address(weth))
        );
        vm.prank(hotBot);
        vm.expectRevert(ArbExecutor.InvalidCallback.selector);
        executor.executeArbPacked(address(weth), packedOvercharge, 1 ether, 1, 0);

        // 攻击 3：泄露的 hotBot 试图传入未在白名单的恶意 Reactor 骗取 approve 盗币
        MockPriorityOrderReactor evilReactor = new MockPriorityOrderReactor();
        SignedOrder memory signed = SignedOrder({order: "", sig: ""});
        ArbExecutor.SwapStep[] memory steps = new ArbExecutor.SwapStep[](1);
        steps[0] = ArbExecutor.SwapStep(address(0x1), 1, false, address(usdc), address(weth));
        vm.prank(hotBot);
        vm.expectRevert(ArbExecutor.Unauthorized.selector);
        executor.fillUniswapX(address(evilReactor), signed, steps, 1, 0);

        // 确认合约沉淀资金分毫未损
        require(weth.balanceOf(address(executor)) == 10 ether, "WETH balance must be intact");
        require(usdc.balanceOf(address(executor)) == 1000 ether, "USDC balance must be intact");
    }

    function testCompromisedOperatorCannotForgeFlashCallbackData() public {
        address hotBot = address(0xB07);
        executor.setOperator(hotBot);

        // 合约内沉淀 10 WETH：若 H-1 未修复，恶意首跳池可伪造回调参数将其盗走
        weth.mint(address(executor), 10 ether);

        // 恶意首跳池：忽略 executor 传入的 data，伪造“对 WETH 欠款 10 ether 且无剩余步”的回调
        EvilForgedDataV2Pool evil = new EvilForgedDataV2Pool(address(weth), address(usdc));

        // 外层 baseToken = USDC；第 0 跳 tokenOut = cbBTC（合约余额 0，制造跨币种差值），末跳 tokenOut = USDC
        bytes memory packedSteps = bytes.concat(
            _packStep(address(evil), 0, true, address(cbbtc)),
            _packStep(address(0xDEAD), 0, false, address(usdc))
        );

        vm.prank(hotBot);
        vm.expectRevert(ArbExecutor.InvalidCallback.selector);
        executor.executeArbPacked(address(usdc), packedSteps, 1, 0, 0);

        require(weth.balanceOf(address(executor)) == 10 ether, "WETH must remain intact");
    }

    function testBatchArbPackedIsolatesFailedItemViaTryCatch() public {
        // 闭环 0：大肉单（WETH -> USDC -> WETH，盈利 >0.05 WETH）
        MockUniV2Pair v2a = new MockUniV2Pair(address(weth), address(usdc));
        weth.mint(address(v2a), 100 ether);
        usdc.mint(address(v2a), 108 ether);
        v2a.sync();
        MockUniV3Pool v3a = new MockUniV3Pool(address(weth), address(usdc), 10_000);
        weth.mint(address(v3a), 100 ether);
        usdc.mint(address(v3a), 100 ether);

        // 闭环 1：已被同行吃平的无利可图池（100:100 vs 100:100，必败）
        MockUniV2Pair v2b = new MockUniV2Pair(address(usdc), address(cbbtc));
        usdc.mint(address(v2b), 100 ether);
        cbbtc.mint(address(v2b), 100 ether);
        v2b.sync();
        MockUniV3Pool v3b = new MockUniV3Pool(address(usdc), address(cbbtc), 10_000);
        usdc.mint(address(v3b), 100 ether);
        cbbtc.mint(address(v3b), 100 ether);

        ArbExecutor.PackedArbParams[] memory batch = new ArbExecutor.PackedArbParams[](2);
        batch[0] = ArbExecutor.PackedArbParams({
            baseToken: address(weth),
            packedSteps: bytes.concat(
                _packStep(address(v2a), 0, true, address(usdc)),
                _packStep(address(v3a), 1, false, address(weth))
            ),
            amountIn: 1 ether,
            minProfit: 0.01 ether,
            ethRateWad: 1e18
        });
        batch[1] = ArbExecutor.PackedArbParams({
            baseToken: address(usdc),
            packedSteps: bytes.concat(
                _packStep(address(v2b), 0, true, address(cbbtc)),
                _packStep(address(v3b), 1, false, address(usdc))
            ),
            amountIn: 1 ether,
            minProfit: 0.01 ether,
            ethRateWad: 1e18
        });

        // 1) 当剩余成交盈利足以覆盖 minTotalValueWei（如 0.05 ether）时，闭环 1 失败被隔离，闭环 0 正常落袋
        uint256[] memory profits =
            executor.executeBatchArbPacked(batch, uint64(block.number + 2), 0.05 ether);
        require(profits[0] > 0.05 ether, "item 0 should succeed despite item 1 revert");
        require(profits[1] == 0, "item 1 should return 0 on isolated revert");
        require(weth.balanceOf(address(executor)) == profits[0], "executor WETH mismatch");

        // 2) 若批内所有条目全部失败，整笔交易必须 Revert（避免白烧 Gas）
        ArbExecutor.PackedArbParams[] memory allFail = new ArbExecutor.PackedArbParams[](1);
        allFail[0] = batch[1];
        vm.expectRevert(abi.encodeWithSelector(ArbExecutor.InsufficientProfit.selector, 0, 1));
        executor.executeBatchArbPacked(allFail, uint64(block.number + 2), 0);
    }

    function testBatchArbPackedRevertsWhenPartialFillCannotCoverMinTotalValue() public {
        // 闭环 0（WETH）：可盈利 ~0.066 WETH（通过单条 minProfit = 0.005 WETH）
        MockUniV2Pair v2a = new MockUniV2Pair(address(weth), address(usdc));
        weth.mint(address(v2a), 100 ether);
        usdc.mint(address(v2a), 108 ether);
        v2a.sync();
        MockUniV3Pool v3a = new MockUniV3Pool(address(weth), address(usdc), 10_000);
        weth.mint(address(v3a), 100 ether);
        usdc.mint(address(v3a), 100 ether);

        // 闭环 1（USDC）：已被抢跑归零
        MockUniV2Pair v2b = new MockUniV2Pair(address(usdc), address(cbbtc));
        usdc.mint(address(v2b), 100 ether);
        cbbtc.mint(address(v2b), 100 ether);
        v2b.sync();
        MockUniV3Pool v3b = new MockUniV3Pool(address(usdc), address(cbbtc), 10_000);
        usdc.mint(address(v3b), 100 ether);
        cbbtc.mint(address(v3b), 100 ether);

        ArbExecutor.PackedArbParams[] memory batch = new ArbExecutor.PackedArbParams[](2);
        batch[0] = ArbExecutor.PackedArbParams({
            baseToken: address(weth),
            packedSteps: bytes.concat(
                _packStep(address(v2a), 0, true, address(usdc)),
                _packStep(address(v3a), 1, false, address(weth))
            ),
            amountIn: 1 ether,
            minProfit: 0.005 ether,
            ethRateWad: 1e18
        });
        batch[1] = ArbExecutor.PackedArbParams({
            baseToken: address(usdc),
            packedSteps: bytes.concat(
                _packStep(address(v2b), 0, true, address(cbbtc)),
                _packStep(address(v3b), 1, false, address(usdc))
            ),
            amountIn: 1 ether,
            minProfit: 0.005 ether,
            ethRateWad: 0.5e18 // 1 USDC = 0.5 WETH (模拟异本位加权)
        });

        // 整笔交易高额 PriorityFee 要求总价值 >= 0.08 ETH；
        // 闭环 1 失败后，闭环 0 虽然自身盈利 ~0.066 ETH > 0.005 ETH，但不足 0.08 ETH => 必须整体 Revert 杜绝倒贴 Gas
        uint256 requiredTotalWei = 0.08 ether;
        bool revertedWithInsufficientProfit = false;
        try executor.executeBatchArbPacked(batch, uint64(block.number + 2), requiredTotalWei) {
            revert("expected batch revert when partial fill < minTotalValueWei");
        } catch (bytes memory err) {
            require(err.length == 68, "unexpected revert payload length");
            bytes4 sel;
            uint256 actualVal;
            uint256 minVal;
            assembly {
                sel := mload(add(err, 32))
                actualVal := mload(add(err, 36))
                minVal := mload(add(err, 68))
            }
            require(sel == ArbExecutor.InsufficientProfit.selector, "expected InsufficientProfit");
            require(actualVal > 0.05 ether && actualVal < requiredTotalWei, "unexpected actualVal");
            require(minVal == requiredTotalWei, "unexpected minVal");
            revertedWithInsufficientProfit = true;
        }
        require(revertedWithInsufficientProfit, "must revert with InsufficientProfit");
        require(weth.balanceOf(address(executor)) == 0, "reverted batch must leave 0 WETH");
    }

    function testAutoSweepProfitRecipientDirectToColdWallet() public {
        address hotBot = address(0xB07);
        address coldWallet = address(0xC01D);
        executor.setOperator(hotBot);
        executor.setProfitRecipient(coldWallet);

        MockUniV2Pair v2 = new MockUniV2Pair(address(weth), address(usdc));
        weth.mint(address(v2), 100 ether);
        usdc.mint(address(v2), 108 ether);
        v2.sync();
        MockUniV3Pool v3 = new MockUniV3Pool(address(weth), address(usdc), 10_000);
        weth.mint(address(v3), 100 ether);
        usdc.mint(address(v3), 100 ether);

        bytes memory packed = bytes.concat(
            _packStep(address(v2), 0, true, address(usdc)),
            _packStep(address(v3), 1, false, address(weth))
        );

        vm.prank(hotBot);
        uint256 profit = executor.executeArbPacked(address(weth), packed, 1 ether, 0.01 ether, 0);
        require(profit > 0.05 ether, "expected >0.05 WETH profit");
        require(weth.balanceOf(coldWallet) == profit, "profit must auto-sweep to cold wallet");
        require(weth.balanceOf(address(executor)) == 0, "executor must hold 0 idle profit");
    }

    function testPackedV3ToV2AndThreeHopDirectPoolToPoolTransferArb() public {
        // 1) 2 跳 V3 -> V2 池对池直连（Hop 0 V3 直接把 USDC 转给 Hop 1 V2 池，省去中转 transfer）
        MockUniV3Pool v3 = new MockUniV3Pool(address(weth), address(usdc), 10_800);
        weth.mint(address(v3), 100 ether);
        usdc.mint(address(v3), 108 ether);

        MockUniV2Pair v2 = new MockUniV2Pair(address(weth), address(usdc));
        weth.mint(address(v2), 100 ether);
        usdc.mint(address(v2), 100 ether);
        v2.sync();

        bytes memory packed2 = bytes.concat(
            _packStep(address(v3), 1, true, address(usdc)),
            _packStep(address(v2), 0, false, address(weth))
        );
        uint256 profit2 =
            executor.executeArbPacked(address(weth), packed2, 1 ether, 0.01 ether, 0);
        require(profit2 > 0.05 ether, "expected >0.05 WETH from direct V3->V2 packed arb");
        require(weth.balanceOf(address(executor)) == profit2, "V3->V2 profit mismatch");

        // 2) 3 跳 V3 -> V2 -> V2 全程池对池直连（Hop 0 V3 -> Hop 1 V2 -> Hop 2 V2）
        MockUniV3Pool p1 = new MockUniV3Pool(address(weth), address(usdc), 10_600);
        weth.mint(address(p1), 100 ether);
        usdc.mint(address(p1), 106 ether);

        MockUniV2Pair p2 = new MockUniV2Pair(address(usdc), address(cbbtc));
        usdc.mint(address(p2), 100 ether);
        cbbtc.mint(address(p2), 106 ether);
        p2.sync();

        MockUniV2Pair p3 = new MockUniV2Pair(address(cbbtc), address(weth));
        cbbtc.mint(address(p3), 100 ether);
        weth.mint(address(p3), 100 ether);
        p3.sync();

        bytes memory packed3 = bytes.concat(
            _packStep(address(p1), 1, true, address(usdc)),
            _packStep(address(p2), 0, true, address(cbbtc)),
            _packStep(address(p3), 0, true, address(weth))
        );
        uint256 balBefore = weth.balanceOf(address(executor));
        uint256 profit3 =
            executor.executeArbPacked(address(weth), packed3, 1 ether, 0.01 ether, 0);
        require(profit3 > 0.05 ether, "expected >0.05 WETH from direct 3-hop V3->V2->V2 arb");
        require(weth.balanceOf(address(executor)) - balBefore == profit3, "3-hop balance mismatch");
    }

    function testZeroCapitalUniswapXPackedFillAndExactApproveConsumed() public {
        MockPriorityOrderReactor reactor = new MockPriorityOrderReactor();
        executor.setAllowedReactor(address(reactor), true);
        address swapper = address(0x5A11);

        // 2 跳意图路由：USDC -> CBBTC (V3) -> WETH (V2 池对池直连)
        MockUniV3Pool p1 = new MockUniV3Pool(address(usdc), address(cbbtc), 10_000);
        usdc.mint(address(p1), 100 ether);
        cbbtc.mint(address(p1), 100 ether);

        MockUniV2Pair p2 = new MockUniV2Pair(address(cbbtc), address(weth));
        cbbtc.mint(address(p2), 100 ether);
        weth.mint(address(p2), 100 ether);
        p2.sync();

        usdc.mint(swapper, 2 ether);
        vm.prank(swapper);
        usdc.approve(address(reactor), 2 ether);

        bytes memory packedSteps = bytes.concat(
            _packStep(address(p1), 1, true, address(cbbtc)),
            _packStep(address(p2), 0, true, address(weth))
        );

        SignedOrder memory signed = SignedOrder({
            order: abi.encode(swapper, address(usdc), uint256(1 ether), address(weth), uint256(0.92 ether)),
            sig: hex"1234"
        });

        // 首次成交：精确授权，Reactor 拉取后额度归零（无残留最大授权）
        uint256 profit1 = executor.fillUniswapXPacked(
            address(reactor), signed, packedSteps, 0.01 ether, uint64(block.number + 2)
        );
        require(profit1 > 0.04 ether, "expected >0.04 WETH profit on packed intent #1");
        require(
            weth.allowance(address(executor), address(reactor)) == 0,
            "exact allowance must be fully consumed after fill"
        );

        // 二次成交：每笔独立精确授权，仍可正常完成
        uint256 profit2 = executor.fillUniswapXPacked(
            address(reactor), signed, packedSteps, 0.01 ether, uint64(block.number + 2)
        );
        require(profit2 > 0.02 ether, "expected >0.02 WETH profit on packed intent #2");
        require(
            weth.allowance(address(executor), address(reactor)) == 0,
            "no residual reactor allowance"
        );
        require(weth.balanceOf(swapper) == 1.84 ether, "swapper must receive both fills");
    }

    function testInlineGasAutoRefillDuringArbAndSweep() public {
        address hotBot = address(0xB071);
        address coldWallet = address(0xC01D);
        vm.deal(address(weth), 10 ether); // 给 Mock WETH 准备金支持 withdraw
        vm.deal(hotBot, 0.001 ether); // 热钱包余额低于 0.005 ETH 触发线

        executor.setOperator(hotBot);
        executor.setProfitRecipient(coldWallet);
        // 目标 0.02 ETH，触发线 0.005 ETH，单次上限 0.015 ETH，冷却 3600s
        executor.setGasRefillConfig(address(weth), 0.02 ether, 0.005 ether, 0.015 ether, 3600);

        MockUniV2Pair v2 = new MockUniV2Pair(address(weth), address(usdc));
        weth.mint(address(v2), 100 ether);
        usdc.mint(address(v2), 108 ether);
        v2.sync();
        MockUniV3Pool v3 = new MockUniV3Pool(address(weth), address(usdc), 10_000);
        weth.mint(address(v3), 100 ether);
        usdc.mint(address(v3), 100 ether);

        bytes memory packed = bytes.concat(
            _packStep(address(v2), 0, true, address(usdc)),
            _packStep(address(v3), 1, false, address(weth))
        );

        vm.prank(hotBot);
        uint256 profit = executor.executeArbPacked(address(weth), packed, 1 ether, 0.01 ether, 0);
        require(profit > 0.05 ether, "expected >0.05 WETH profit");
        // 热钱包应自动获得 0.015 ETH（受 maxRefillAmount 封顶），余额升至 0.016 ETH
        require(hotBot.balance == 0.016 ether, "hotBot should receive capped inline gas top-up");
        // 剩余利润自动归集给冷钱包
        require(
            weth.balanceOf(coldWallet) == profit - 0.015 ether,
            "coldWallet should receive profit minus gas top-up"
        );
        require(weth.balanceOf(address(executor)) == 0, "executor should keep 0 WETH");
    }

    function testStandaloneRefillOperatorGasEnforcesCapCooldownAndOwnerOnly() public {
        address hotBot = address(0xB072);
        vm.deal(address(weth), 10 ether);
        vm.deal(hotBot, 0.001 ether);
        weth.mint(address(executor), 1 ether); // 合约内沉淀 1 WETH 利润

        executor.setOperator(hotBot);

        // 未启用前调用必须 Revert
        vm.prank(hotBot);
        vm.expectRevert(ArbExecutor.GasRefillNotNeeded.selector);
        executor.refillOperatorGas();

        // 热钱包无权篡改补气配置
        vm.prank(hotBot);
        vm.expectRevert(ArbExecutor.Unauthorized.selector);
        executor.setGasRefillConfig(address(weth), 1 ether, 0.5 ether, 1 ether, 0);

        // Owner 启用补气：目标 0.02 ETH，触发 0.005 ETH，单次上限 0.01 ETH，冷却 3600s
        vm.warp(10_000);
        executor.setGasRefillConfig(address(weth), 0.02 ether, 0.005 ether, 0.01 ether, 3600);

        // 首次补气：应精准解包 0.01 ETH（受单次上限封顶）给 hotBot
        vm.prank(hotBot);
        uint256 r1 = executor.refillOperatorGas();
        require(r1 == 0.01 ether, "first refill should hit maxRefillAmount cap");
        require(hotBot.balance == 0.011 ether, "hotBot balance mismatch after refill #1");

        // 冷却期内即使余额再跌也拒绝补气，杜绝泄露热钱包连续掏空
        vm.deal(hotBot, 0.001 ether);
        vm.prank(hotBot);
        vm.expectRevert(
            abi.encodeWithSelector(ArbExecutor.GasRefillCooldownActive.selector, uint256(13_600))
        );
        executor.refillOperatorGas();

        // 冷却期结束后余额仍低于触发线 -> 允许再次补气
        vm.warp(13_600);
        vm.prank(hotBot);
        uint256 r2 = executor.refillOperatorGas();
        require(r2 == 0.01 ether, "second refill after cooldown should succeed");
        require(hotBot.balance == 0.011 ether, "hotBot balance mismatch after refill #2");

        // 冷却期过后再测余额高于触发线 -> 拒绝补气
        vm.warp(20_000);
        vm.prank(hotBot);
        vm.expectRevert(ArbExecutor.GasRefillNotNeeded.selector);
        executor.refillOperatorGas();
    }

    function testAllowedOperatorsMultiWalletPoolAndRevocation() public {
        address secondaryBot = address(0xB073);
        address attacker = address(0xBAD3);

        MockUniV2Pair v2 = new MockUniV2Pair(address(weth), address(usdc));
        weth.mint(address(v2), 100 ether);
        usdc.mint(address(v2), 108 ether);
        v2.sync();
        MockUniV3Pool v3 = new MockUniV3Pool(address(weth), address(usdc), 10_000);
        weth.mint(address(v3), 100 ether);
        usdc.mint(address(v3), 100 ether);

        bytes memory packed = bytes.concat(
            _packStep(address(v2), 0, true, address(usdc)),
            _packStep(address(v3), 1, false, address(weth))
        );

        // 非 Owner 不能授权额外热钱包
        vm.prank(attacker);
        vm.expectRevert(ArbExecutor.Unauthorized.selector);
        executor.setAllowedOperator(secondaryBot, true);

        // 未授权前 secondaryBot 无法执行套利
        vm.prank(secondaryBot);
        vm.expectRevert(ArbExecutor.Unauthorized.selector);
        executor.executeArbPacked(address(weth), packed, 1 ether, 0.01 ether, 0);

        // Owner 将 secondaryBot 加入多热钱包池后可正常执行，但仍无权提现
        executor.setAllowedOperator(secondaryBot, true);
        require(executor.allowedOperators(secondaryBot), "secondaryBot should be allowed");
        vm.prank(secondaryBot);
        uint256 profit = executor.executeArbPacked(address(weth), packed, 1 ether, 0.01 ether, 0);
        require(profit > 0.05 ether, "secondaryBot arb should succeed");

        vm.prank(secondaryBot);
        vm.expectRevert(ArbExecutor.Unauthorized.selector);
        executor.withdrawToken(address(weth), secondaryBot);

        // 吊销后立即失效
        executor.setAllowedOperator(secondaryBot, false);
        vm.prank(secondaryBot);
        vm.expectRevert(ArbExecutor.Unauthorized.selector);
        executor.executeArbPacked(address(weth), packed, 1 ether, 0.01 ether, 0);
    }

    function _packV4Meta(uint24 fee, int24 tickSpacing, bool isNative0)
        internal
        pure
        returns (address)
    {
        uint24 tsRaw = uint24(tickSpacing);
        uint160 raw = (uint160(fee) << 136)
            | (uint160(tsRaw) << 112)
            | (uint160(isNative0 ? 1 : 0) << 104);
        return address(raw);
    }

    function testZeroCapitalPackedV4ToV3FlashSwapArb() public {
        MockV4PoolManager pm = new MockV4PoolManager();
        executor.setV4PoolManager(address(pm));

        // V4 ERC20/ERC20 池：1 WETH = 1.08 USDC（fee=500, ts=10）
        V4PoolKey memory key = V4PoolKey({
            currency0: address(weth),
            currency1: address(usdc),
            fee: 500,
            tickSpacing: 10,
            hooks: address(0)
        });
        pm.setPoolRate(key, 10_800);
        weth.mint(address(pm), 100 ether);
        usdc.mint(address(pm), 108 ether);

        // V3 池：1 WETH = 1.00 USDC
        MockUniV3Pool v3 = new MockUniV3Pool(address(weth), address(usdc), 10_000);
        weth.mint(address(v3), 100 ether);
        usdc.mint(address(v3), 100 ether);

        bytes memory packed = bytes.concat(
            _packStep(_packV4Meta(500, 10, false), 3, true, address(usdc)),
            _packStep(address(v3), 1, false, address(weth))
        );

        uint256 profit = executor.executeArbPacked(
            address(weth), packed, 1 ether, 0.01 ether, uint64(block.number + 2)
        );
        require(profit > 0.05 ether, "expected >0.05 ETH profit from V4->V3");
        require(weth.balanceOf(address(executor)) == profit, "V4->V3 profit balance mismatch");
    }

    function testZeroCapitalPackedV2ToV4NativeEthArb() public {
        MockV4PoolManager pm = new MockV4PoolManager();
        executor.setV4PoolManager(address(pm));
        vm.deal(address(pm), 100 ether);
        vm.deal(address(weth), 100 ether);

        // V2 池：100 WETH / 108 USDC（1 WETH -> ~1.07 USDC）
        MockUniV2Pair v2 = new MockUniV2Pair(address(weth), address(usdc));
        weth.mint(address(v2), 100 ether);
        usdc.mint(address(v2), 108 ether);
        v2.sync();

        // V4 原生 ETH / USDC 池（currency0 = address(0), 1 ETH = 1.00 USDC）
        V4PoolKey memory key = V4PoolKey({
            currency0: address(0),
            currency1: address(usdc),
            fee: 500,
            tickSpacing: 10,
            hooks: address(0)
        });
        pm.setPoolRate(key, 10_000);
        usdc.mint(address(pm), 100 ether);

        bytes memory packed = bytes.concat(
            _packStep(address(v2), 0, true, address(usdc)),
            _packStep(_packV4Meta(500, 10, true), 3, false, address(weth))
        );

        uint256 profit = executor.executeArbPacked(
            address(weth), packed, 1 ether, 0.01 ether, uint64(block.number + 2)
        );
        require(profit > 0.05 ether, "expected >0.05 ETH profit from V2->V4(native ETH)");
        require(weth.balanceOf(address(executor)) == profit, "V2->V4 native profit mismatch");
    }

    function testZeroCapitalPackedV4NativeEthToV4Arb() public {
        MockV4PoolManager pm = new MockV4PoolManager();
        executor.setV4PoolManager(address(pm));
        vm.deal(address(pm), 100 ether);
        vm.deal(address(weth), 100 ether);

        // V4 池 1（Native ETH / USDC, fee=500, ts=10）：1 ETH = 1.08 USDC
        V4PoolKey memory key1 = V4PoolKey({
            currency0: address(0),
            currency1: address(usdc),
            fee: 500,
            tickSpacing: 10,
            hooks: address(0)
        });
        pm.setPoolRate(key1, 10_800);

        // V4 池 2（Native ETH / USDC, fee=3000, ts=60）：1 ETH = 1.00 USDC
        V4PoolKey memory key2 = V4PoolKey({
            currency0: address(0),
            currency1: address(usdc),
            fee: 3000,
            tickSpacing: 60,
            hooks: address(0)
        });
        pm.setPoolRate(key2, 10_000);
        usdc.mint(address(pm), 200 ether);

        // 2 跳纯 V4（验证同次 unlock 上下文复用，不触发嵌套 AlreadyUnlocked）
        bytes memory packed = bytes.concat(
            _packStep(_packV4Meta(500, 10, true), 3, true, address(usdc)),
            _packStep(_packV4Meta(3000, 60, true), 3, false, address(weth))
        );

        uint256 profit = executor.executeArbPacked(
            address(weth), packed, 1 ether, 0.01 ether, uint64(block.number + 2)
        );
        require(profit > 0.05 ether, "expected >0.05 ETH profit from V4->V4");
        require(weth.balanceOf(address(executor)) == profit, "V4->V4 profit mismatch");
    }

    function testZeroCapitalUniswapXPackedViaV4NativeEth() public {
        MockV4PoolManager pm = new MockV4PoolManager();
        executor.setV4PoolManager(address(pm));
        vm.deal(address(pm), 100 ether);
        vm.deal(address(weth), 100 ether);

        MockPriorityOrderReactor reactor = new MockPriorityOrderReactor();
        executor.setAllowedReactor(address(reactor), true);
        address swapper = address(0x5A14);

        V4PoolKey memory key = V4PoolKey({
            currency0: address(0),
            currency1: address(usdc),
            fee: 500,
            tickSpacing: 10,
            hooks: address(0)
        });
        pm.setPoolRate(key, 10_000);
        usdc.mint(address(pm), 100 ether);

        usdc.mint(swapper, 1 ether);
        vm.prank(swapper);
        usdc.approve(address(reactor), 1 ether);

        SignedOrder memory signed = SignedOrder({
            order: abi.encode(swapper, address(usdc), uint256(1 ether), address(0), uint256(0.95 ether)),
            sig: hex"1234"
        });

        bytes memory packed = _packStep(_packV4Meta(500, 10, true), 3, false, address(weth));
        uint256 swapperEthBefore = swapper.balance;
        uint256 profit =
            executor.fillUniswapXPacked(address(reactor), signed, packed, 0.01 ether, 0);
        require(profit > 0.03 ether, "expected >0.03 WETH profit via V4 intent fill");
        require(swapper.balance - swapperEthBefore == 0.95 ether, "swapper ETH output mismatch");
    }

    function testRevertSpoofedV4UnlockCallback() public {
        vm.prank(address(0xBAD));
        vm.expectRevert(ArbExecutor.InvalidCallback.selector);
        executor.unlockCallback("");
    }

    function testZeroCapitalPackedV3NestedTwoHopBeatsStandardGas() public {
        // PoolA: 1 WETH = 1.08 USDC；PoolB: 1 WETH = 1.00 USDC
        MockUniV3Pool poolA = new MockUniV3Pool(address(weth), address(usdc), 10_800);
        MockUniV3Pool poolB = new MockUniV3Pool(address(weth), address(usdc), 10_000);
        weth.mint(address(poolA), 200 ether);
        usdc.mint(address(poolA), 200 ether);
        weth.mint(address(poolB), 200 ether);
        usdc.mint(address(poolB), 200 ether);

        // 1 WETH -> PoolA 产出 1.07946 USDC -> PoolB 产出 ~1.07892 WETH
        uint256 hop1Usdc = ((1 ether * 9995) / 10_000 * 10_800) / 10_000;

        bytes memory packedStd = bytes.concat(
            _packStep(address(poolA), 1, true, address(usdc)),
            _packStep(address(poolB), 1, false, address(weth))
        );
        // 逆序嵌套：[PoolB(末跳 USDC->WETH) | PoolA(首跳 WETH->USDC)]
        bytes memory packedNested = bytes.concat(
            _packStep(address(poolB), 4, false, address(weth)),
            _packStep(address(poolA), 4, true, address(usdc))
        );

        // 先各自预热存储槽（消除冷写干扰），再对比稳态执行 Gas
        executor.executeArbPacked(address(weth), packedStd, 1 ether, 0.01 ether, 0);
        executor.executeArbPacked(address(weth), packedNested, hop1Usdc, 0.01 ether, 0);

        uint256 g0 = gasleft();
        uint256 profitStd =
            executor.executeArbPacked(address(weth), packedStd, 1 ether, 0.01 ether, 0);
        uint256 gasStd = g0 - gasleft();

        uint256 g1 = gasleft();
        uint256 profitNested =
            executor.executeArbPacked(address(weth), packedNested, hop1Usdc, 0.01 ether, 0);
        uint256 gasNested = g1 - gasleft();

        require(profitNested > 0.07 ether, "expected >0.07 WETH profit from V3 nested");
        // exactOutput 向上取整至多差 1~2 wei
        uint256 diff = profitStd > profitNested ? profitStd - profitNested : profitNested - profitStd;
        require(diff <= 10, "nested profit should match standard V3->V3");
        require(gasNested + 5000 < gasStd, "V3 nested should save significant gas over standard");
        require(usdc.balanceOf(address(executor)) == 0, "executor should never hold intermediate USDC");
    }

    function testZeroCapitalPackedV3NestedThreeHopArb() public {
        // 3 跳纯 V3 环路：WETH -> USDC (1.06) -> cbBTC (1.04) -> WETH (1.00)
        MockUniV3Pool poolA = new MockUniV3Pool(address(weth), address(usdc), 10_600);
        MockUniV3Pool poolB = new MockUniV3Pool(address(usdc), address(cbbtc), 10_400);
        MockUniV3Pool poolC = new MockUniV3Pool(address(cbbtc), address(weth), 10_000);

        weth.mint(address(poolA), 100 ether);
        usdc.mint(address(poolA), 100 ether);
        usdc.mint(address(poolB), 100 ether);
        cbbtc.mint(address(poolB), 100 ether);
        cbbtc.mint(address(poolC), 100 ether);
        weth.mint(address(poolC), 100 ether);

        // 逆序嵌套：[PoolC(cbBTC->WETH) | PoolB(USDC->cbBTC) | PoolA(WETH->USDC)]
        bytes memory packedNested3 = bytes.concat(
            _packStep(address(poolC), 4, true, address(weth)),
            _packStep(address(poolB), 4, true, address(cbbtc)),
            _packStep(address(poolA), 4, true, address(usdc))
        );

        uint256 lastHopCbbtcIn = 1.1 ether;
        uint256 profit = executor.executeArbPacked(
            address(weth), packedNested3, lastHopCbbtcIn, 0.05 ether, uint64(block.number + 2)
        );
        require(profit > 0.08 ether, "expected >0.08 WETH profit from 3-hop V3 nested");
        require(weth.balanceOf(address(executor)) == profit, "3-hop WETH profit mismatch");
        require(usdc.balanceOf(address(executor)) == 0, "intermediate USDC must bypass executor");
        require(cbbtc.balanceOf(address(executor)) == 0, "intermediate cbBTC must bypass executor");
    }

    function testRevertV3NestedFakeOuterPoolCannotDrainContract() public {
        // 预先在合约存入 10 WETH 沉睡利润，确保恶意最外层假池无法伪造负 delta 骗取内层付款
        weth.mint(address(executor), 10 ether);
        EvilFakeV3Pool fakeOuter = new EvilFakeV3Pool(address(usdc), address(weth), false);
        MockUniV3Pool realInner = new MockUniV3Pool(address(weth), address(usdc), 10_000);
        weth.mint(address(realInner), 100 ether);
        usdc.mint(address(realInner), 100 ether);

        bytes memory packed = bytes.concat(
            _packStep(address(fakeOuter), 4, true, address(weth)),
            _packStep(address(realInner), 4, true, address(usdc))
        );

        vm.expectRevert(ArbExecutor.InvalidCallback.selector);
        executor.executeArbPacked(address(weth), packed, 1 ether, 0, 0);
        require(weth.balanceOf(address(executor)) == 10 ether, "dormant WETH must stay intact");
    }

    function testZeroCapitalBatchArbPackedWithV3Nested() public {
        MockUniV3Pool poolA = new MockUniV3Pool(address(weth), address(usdc), 10_800);
        MockUniV3Pool poolB = new MockUniV3Pool(address(weth), address(usdc), 10_000);
        weth.mint(address(poolA), 100 ether);
        usdc.mint(address(poolA), 100 ether);
        weth.mint(address(poolB), 100 ether);
        usdc.mint(address(poolB), 100 ether);

        bytes memory packedNested = bytes.concat(
            _packStep(address(poolB), 4, false, address(weth)),
            _packStep(address(poolA), 4, true, address(usdc))
        );

        ArbExecutor.PackedArbParams[] memory items = new ArbExecutor.PackedArbParams[](1);
        items[0] = ArbExecutor.PackedArbParams({
            baseToken: address(weth),
            packedSteps: packedNested,
            amountIn: 1.07 ether,
            minProfit: 0.01 ether,
            ethRateWad: 1e18
        });

        uint256[] memory profits =
            executor.executeBatchArbPacked(items, 0.01 ether, uint64(block.number + 2));
        require(profits.length == 1, "expected 1 batch nested result");
        require(profits[0] > 0.05 ether, "expected >0.05 WETH profit in batch nested");
        require(weth.balanceOf(address(executor)) == profits[0], "batch nested WETH mismatch");
    }

    function testExecuteArbPackedGuardedV3EarlyAbortSavesGas() public {
        MockUniV3Pool poolA = new MockUniV3Pool(address(weth), address(usdc), 10_800);
        MockUniV3Pool poolB = new MockUniV3Pool(address(weth), address(usdc), 10_000);
        weth.mint(address(poolA), 100 ether);
        usdc.mint(address(poolA), 100 ether);
        weth.mint(address(poolB), 100 ether);
        usdc.mint(address(poolB), 100 ether);

        // 设定 poolA 当前 sqrtPriceX96 = 1.04 * 2^96（模拟巨鲸拉高价格后的待搬砖状态）
        uint160 initialSp = uint160((uint256(1) << 96) * 104 / 100);
        uint160 limitSp = uint160((uint256(1) << 96) * 102 / 100);
        poolA.setMockSqrtPriceX96(initialSp);

        // 纯 V3 逆序嵌套：step[0]=poolB, step[1]=poolA（zeroForOne=true -> guardType=1 GTE, stepIdx=1）
        bytes memory packedNested = bytes.concat(
            _packStep(address(poolB), 4, false, address(weth)),
            _packStep(address(poolA), 4, true, address(usdc))
        );
        uint256 v3Guard = (uint256(1) << 248) | (uint256(1) << 240) | uint256(limitSp);

        // 1. 价格尚未被抢跑（1.04 >= 1.02）：前置断言放行并正常盈利
        uint256 profit = executor.executeArbPackedGuarded(
            address(weth), packedNested, 1.07 ether, 0.01 ether, uint64(block.number + 2), v3Guard
        );
        require(profit > 0.05 ether, "guarded V3 arb should succeed when price valid");

        // 2. 模拟同行抢跑把 poolA 价格打回 1.00 * 2^96（< 1.02）：入口直接 Revert StateStale 且大幅省气
        poolA.setMockSqrtPriceX96(uint160(1 << 96));

        uint256 gasBeforeGuarded = gasleft();
        (bool okGuarded, bytes memory retGuarded) = address(executor).call(
            abi.encodeWithSelector(
                ArbExecutor.executeArbPackedGuarded.selector,
                address(weth),
                packedNested,
                1.07 ether,
                10 ether, // 强制使无保护路径也会在末跳失败
                uint64(block.number + 2),
                v3Guard
            )
        );
        uint256 gasGuarded = gasBeforeGuarded - gasleft();
        require(!okGuarded, "guarded call must revert when stale");
        require(
            retGuarded.length >= 4 && bytes4(retGuarded) == ArbExecutor.StateStale.selector,
            "expected StateStale selector"
        );

        uint256 gasBeforeFull = gasleft();
        (bool okFull,) = address(executor).call(
            abi.encodeWithSelector(
                ArbExecutor.executeArbPacked.selector,
                address(weth),
                packedNested,
                1.07 ether,
                10 ether,
                uint64(block.number + 2)
            )
        );
        uint256 gasFull = gasBeforeFull - gasleft();
        require(!okFull, "full call must revert on insufficient profit");
        require(gasGuarded * 2 < gasFull, "early abort must save >50% execution gas vs full revert");
    }

    function testExecuteArbPackedGuardedV2RatioPassesAndAbortsOnFrontrun() public {
        MockUniV2Pair v2 = new MockUniV2Pair(address(weth), address(usdc));
        weth.mint(address(v2), 100 ether);
        usdc.mint(address(v2), 108 ether);
        v2.sync();

        MockUniV3Pool v3 = new MockUniV3Pool(address(weth), address(usdc), 10_000);
        weth.mint(address(v3), 100 ether);
        usdc.mint(address(v3), 100 ether);

        // step[0]=v2 (zeroForOne=true, 要求 r1/r0 >= 105/100), step[1]=v3
        bytes memory packed = bytes.concat(
            _packStep(address(v2), 0, true, address(usdc)),
            _packStep(address(v3), 1, false, address(weth))
        );
        uint256 v2Guard =
            (uint256(3) << 248) | (uint256(0) << 240) | (uint256(105) << 120) | uint256(100);

        // 1. r1/r0 = 108/100 >= 105/100 -> 通过并盈利
        uint256 profit = executor.executeArbPackedGuarded(
            address(weth), packed, 1 ether, 0.01 ether, uint64(block.number + 2), v2Guard
        );
        require(profit > 0.01 ether, "guarded V2 arb should succeed when ratio >= 1.05");

        // 2. 模拟同行抢跑把 v2 储备打平到 105 WETH / 103 USDC (r1/r0 < 1.05) -> 立即 StateStale 早退
        weth.mint(address(v2), 10 ether);
        v2.sync();
        vm.expectRevert(ArbExecutor.StateStale.selector);
        executor.executeArbPackedGuarded(
            address(weth), packed, 1 ether, 0.01 ether, uint64(block.number + 2), v2Guard
        );
    }
}

/// @notice 遵循 Uniswap V4 Flash Accounting（unlock/swap/sync/settle/take + 净敞口归零校验）的测试 PoolManager
contract MockV4PoolManager is IPoolManager {
    bool private _unlocked;
    mapping(bytes32 => uint256) public poolRateBps;
    mapping(address => int256) public deltas;
    address[] private _touched;
    address private _syncedCurrency;
    uint256 private _syncedBalance;

    receive() external payable {}

    function setPoolRate(V4PoolKey calldata key, uint256 rateBps) external {
        bytes32 id = keccak256(abi.encode(key));
        poolRateBps[id] = rateBps;
    }

    function unlock(bytes calldata data) external override returns (bytes memory result) {
        require(!_unlocked, "V4: AlreadyUnlocked");
        _unlocked = true;
        delete _touched;
        result = ArbExecutor(payable(msg.sender)).unlockCallback(data);
        _unlocked = false;
        require(deltas[address(0)] == 0, "V4: native delta not settled");
        for (uint256 i = 0; i < _touched.length; i++) {
            require(deltas[_touched[i]] == 0, "V4: currency delta not settled");
        }
    }

    function swap(V4PoolKey memory key, V4SwapParams memory params, bytes calldata)
        external
        override
        returns (int256 swapDelta)
    {
        require(_unlocked, "V4: ManagerLocked");
        require(params.amountSpecified < 0, "V4Mock: exactIn only");
        bytes32 id = keccak256(abi.encode(key));
        uint256 rateBps = poolRateBps[id];
        require(rateBps > 0, "V4Mock: pool not initialized");

        uint256 amountIn = uint256(-params.amountSpecified);
        uint256 feeDenom = 1_000_000;
        uint256 amountInAfterFee = (amountIn * (feeDenom - key.fee)) / feeDenom;

        int128 a0;
        int128 a1;
        if (params.zeroForOne) {
            uint256 amountOut = (amountInAfterFee * rateBps) / 10_000;
            a0 = -int128(int256(amountIn));
            a1 = int128(int256(amountOut));
        } else {
            uint256 amountOut = (amountInAfterFee * 10_000) / rateBps;
            a0 = int128(int256(amountOut));
            a1 = -int128(int256(amountIn));
        }

        deltas[key.currency0] += int256(a0);
        deltas[key.currency1] += int256(a1);
        _touched.push(key.currency0);
        _touched.push(key.currency1);
        swapDelta = (int256(a0) << 128) | int256(uint256(uint128(a1)));
    }

    function sync(address currency) external override {
        require(_unlocked, "V4: ManagerLocked");
        _syncedCurrency = currency;
        _syncedBalance = IERC20(currency).balanceOf(address(this));
    }

    function settle() external payable override returns (uint256 paid) {
        require(_unlocked, "V4: ManagerLocked");
        if (msg.value > 0) {
            paid = msg.value;
            deltas[address(0)] += int256(paid);
        } else {
            address currency = _syncedCurrency;
            uint256 balNow = IERC20(currency).balanceOf(address(this));
            require(balNow >= _syncedBalance, "V4: settle underflow");
            paid = balNow - _syncedBalance;
            deltas[currency] += int256(paid);
            _syncedCurrency = address(0);
            _syncedBalance = 0;
        }
    }

    function take(address currency, address to, uint256 amount) external override {
        require(_unlocked, "V4: ManagerLocked");
        deltas[currency] -= int256(amount);
        if (currency == address(0)) {
            (bool ok,) = payable(to).call{value: amount}("");
            require(ok, "V4: native take failed");
        } else {
            require(IERC20(currency).transfer(to, amount), "V4: ERC20 take failed");
        }
    }
}

/// @notice 恶意测试池：伪造 V3 Flash Swap 回调而不实际转币（或只转极少粉尘），用于安全回归测试
contract EvilFakeV3Pool is IUniswapV3Pool {
    address public override token0;
    address public override token1;
    bool public sendDust;

    constructor(address _t0, address _t1, bool _sendDust) {
        token0 = _t0;
        token1 = _t1;
        sendDust = _sendDust;
    }

    function swap(
        address recipient,
        bool zeroForOne,
        int256 amountSpecified,
        uint160,
        bytes calldata data
    ) external override returns (int256 amount0, int256 amount1) {
        if (zeroForOne) {
            if (sendDust) {
                IERC20(token1).transfer(recipient, 1);
            }
            amount0 = amountSpecified;
            amount1 = -int256(100 ether);
            ArbExecutor(payable(msg.sender)).uniswapV3SwapCallback(amount0, amount1, data);
        } else {
            // 嵌套假池：不转任何币却声称吐出了 100 ether
            amount0 = -int256(100 ether);
            amount1 = amountSpecified;
        }
    }
}

/// @notice 恶意嵌套 V3 池：企图在回调里超额索要资金并篡改 data 偷走其他代币
contract EvilOverchargeNestedV3Pool is IUniswapV3Pool {
    address public override token0;
    address public override token1;
    address public stealToken;

    constructor(address _stealToken) {
        stealToken = _stealToken;
    }

    function swap(address, bool, int256, uint160, bytes calldata)
        external
        override
        returns (int256, int256)
    {
        // 企图在只被授权 1 wei 的情况下索要 5 ether 并传入伪造的 stealToken
        ArbExecutor(payable(msg.sender)).uniswapV3SwapCallback(
            int256(5 ether), -int256(5 ether), abi.encodePacked(stealToken)
        );
        return (-int256(5 ether), int256(5 ether));
    }
}

/// @notice 恶意首跳 V2 池：无视 executor 传入的 data，伪造“对本币种欠款”的回调，
///         用于回归验证 H-1（Flash 回调必须只接受与发起时完全一致的 callbackData）
contract EvilForgedDataV2Pool is IUniswapV2Pair {
    address public override token0;
    address public override token1;
    address internal immutable wethToken;

    constructor(address _weth, address _other) {
        wethToken = _weth;
        token0 = _weth;
        token1 = _other;
    }

    function getReserves() external pure override returns (uint112, uint112, uint32) {
        return (1e18, 1e18, 0);
    }

    function swap(uint256, uint256, address, bytes calldata) external override {
        // 伪造回调头：baseToken=WETH, nextTokenIn=WETH, amountOwed=10 ether, minProfit=0，且不附带任何剩余步
        bytes memory forged =
            abi.encodePacked(wethToken, wethToken, uint256(10 ether), uint256(0));
        ArbExecutor(payable(msg.sender)).uniswapV2Call(msg.sender, uint256(1 ether), 0, forged);
    }
}
