// SPDX-License-Identifier: MIT
pragma solidity ^0.8.28;

import {
    ArbExecutor,
    IERC20,
    IReactor,
    IUniswapV2Pair,
    IUniswapV3Pool,
    InputToken,
    OrderInfo,
    OutputToken,
    ResolvedOrder,
    SignedOrder
} from "../src/ArbExecutor.sol";

interface Vm {
    function prank(address) external;
    function roll(uint256) external;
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

    constructor(address _t0, address _t1, uint256 _rateBps) {
        token0 = _t0;
        token1 = _t1;
        rateBps = _rateBps;
    }

    function swap(
        address recipient,
        bool zeroForOne,
        int256 amountSpecified,
        uint160,
        bytes calldata data
    ) external override returns (int256 amount0, int256 amount1) {
        require(amountSpecified > 0, "V3: exactIn only");
        uint256 amountIn = uint256(amountSpecified);
        // 0.05% fee
        uint256 amountInAfterFee = (amountIn * 9995) / 10_000;

        if (zeroForOne) {
            uint256 amountOut = (amountInAfterFee * rateBps) / 10_000;
            IERC20(token1).transfer(recipient, amountOut);
            amount0 = int256(amountIn);
            amount1 = -int256(amountOut);
            uint256 balBefore = IERC20(token0).balanceOf(address(this));
            ArbExecutor(payable(msg.sender)).uniswapV3SwapCallback(amount0, amount1, data);
            require(IERC20(token0).balanceOf(address(this)) >= balBefore + amountIn, "V3: IIA");
        } else {
            uint256 amountOut = (amountInAfterFee * 10_000) / rateBps;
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
            minProfit: 0.01 ether
        });
        batch[1] = ArbExecutor.PackedArbParams({
            baseToken: address(usdc),
            packedSteps: bytes.concat(
                _packStep(address(v2b), 0, true, address(cbbtc)),
                _packStep(address(v3b), 1, false, address(usdc))
            ),
            amountIn: 1 ether,
            minProfit: 0.01 ether
        });

        uint256[] memory profits = executor.executeBatchArbPacked(batch, uint64(block.number + 2));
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
            minProfit: 0.01 ether
        });
        batch[1] = ArbExecutor.PackedArbParams({
            baseToken: address(usdc),
            packedSteps: bytes.concat(
                _packStep(address(v2b), 0, true, address(cbbtc)),
                _packStep(address(v3b), 1, false, address(usdc))
            ),
            amountIn: 1 ether,
            minProfit: 0.01 ether
        });

        // 闭环 1 失败但被 try/catch 隔离，闭环 0 大肉单照常成交落袋
        uint256[] memory profits = executor.executeBatchArbPacked(batch, uint64(block.number + 2));
        require(profits[0] > 0.05 ether, "item 0 should succeed despite item 1 revert");
        require(profits[1] == 0, "item 1 should return 0 on isolated revert");
        require(weth.balanceOf(address(executor)) == profits[0], "executor WETH mismatch");

        // 若批内所有条目全部失败，整笔交易必须 Revert（避免白烧 Gas）
        ArbExecutor.PackedArbParams[] memory allFail = new ArbExecutor.PackedArbParams[](1);
        allFail[0] = batch[1];
        vm.expectRevert(abi.encodeWithSelector(ArbExecutor.InsufficientProfit.selector, 0, 1));
        executor.executeBatchArbPacked(allFail, uint64(block.number + 2));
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
