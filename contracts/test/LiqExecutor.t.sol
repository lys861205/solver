// SPDX-License-Identifier: MIT
pragma solidity ^0.8.28;

import {LiqExecutor, MorphoMarketParams} from "../src/LiqExecutor.sol";

contract MockERC20 {
    string public name;
    uint8 public decimals;
    mapping(address => uint256) public balanceOf;
    mapping(address => mapping(address => uint256)) public allowance;

    constructor(string memory _name, uint8 _decimals) {
        name = _name;
        decimals = _decimals;
    }

    function mint(address to, uint256 amount) external {
        balanceOf[to] += amount;
    }

    function approve(address spender, uint256 amount) external returns (bool) {
        allowance[msg.sender][spender] = amount;
        return true;
    }

    function transfer(address to, uint256 amount) external returns (bool) {
        require(balanceOf[msg.sender] >= amount, "bal");
        balanceOf[msg.sender] -= amount;
        balanceOf[to] += amount;
        return true;
    }

    function transferFrom(address from, address to, uint256 amount) external returns (bool) {
        require(balanceOf[from] >= amount, "bal");
        uint256 allowed = allowance[from][msg.sender];
        require(allowed >= amount, "allow");
        if (allowed != type(uint256).max) {
            allowance[from][msg.sender] = allowed - amount;
        }
        balanceOf[from] -= amount;
        balanceOf[to] += amount;
        return true;
    }
}

contract MockUniV2Pair {
    MockERC20 public token0;
    MockERC20 public token1;
    uint112 public reserve0;
    uint112 public reserve1;

    constructor(MockERC20 _t0, MockERC20 _t1) {
        token0 = _t0;
        token1 = _t1;
    }

    function sync() external {
        reserve0 = uint112(token0.balanceOf(address(this)));
        reserve1 = uint112(token1.balanceOf(address(this)));
    }

    function getReserves() external view returns (uint112, uint112, uint32) {
        return (reserve0, reserve1, 0);
    }

    function swap(uint256 amount0Out, uint256 amount1Out, address to, bytes calldata) external {
        if (amount0Out > 0) token0.transfer(to, amount0Out);
        if (amount1Out > 0) token1.transfer(to, amount1Out);
        reserve0 = uint112(token0.balanceOf(address(this)));
        reserve1 = uint112(token1.balanceOf(address(this)));
    }
}

contract MockMorpho {
    uint256 public nextSeizedAssets;
    uint256 public nextRepaidAssets;
    uint256 public flashLoanCalls;

    function configureLiquidation(uint256 seized, uint256 repaid) external {
        nextSeizedAssets = seized;
        nextRepaidAssets = repaid;
    }

    function liquidate(
        MorphoMarketParams calldata marketParams,
        address,
        uint256,
        uint256,
        bytes calldata data
    ) external returns (uint256, uint256) {
        MockERC20(marketParams.collateralToken).transfer(msg.sender, nextSeizedAssets);
        LiqExecutor(payable(msg.sender)).onMorphoLiquidate(nextRepaidAssets, data);
        MockERC20(marketParams.loanToken).transferFrom(msg.sender, address(this), nextRepaidAssets);
        return (nextSeizedAssets, nextRepaidAssets);
    }

    function flashLoan(address token, uint256 assets, bytes calldata data) external {
        flashLoanCalls++;
        MockERC20(token).transfer(msg.sender, assets);
        LiqExecutor(payable(msg.sender)).onMorphoFlashLoan(assets, data);
        MockERC20(token).transferFrom(msg.sender, address(this), assets);
    }
}

contract MockAaveV3Pool {
    uint256 public healthFactor = 0.9e18;
    uint256 public actualDebtCap = type(uint256).max;
    uint256 public bonusBps = 10500; // 105% (5% bonus)
    // price ratio: collateral = debt * colPerDebtNum / colPerDebtDen
    uint256 public colPerDebtNum = 1;
    uint256 public colPerDebtDen = 3000;

    function setHealthFactor(uint256 hf) external {
        healthFactor = hf;
    }

    function setActualDebtCap(uint256 cap) external {
        actualDebtCap = cap;
    }

    function getUserAccountData(address)
        external
        view
        returns (uint256, uint256, uint256, uint256, uint256, uint256)
    {
        return (0, 0, 0, 0, 0, healthFactor);
    }

    function liquidationCall(
        address collateralAsset,
        address debtAsset,
        address,
        uint256 debtToCover,
        bool
    ) external {
        uint256 used = debtToCover > actualDebtCap ? actualDebtCap : debtToCover;
        MockERC20(debtAsset).transferFrom(msg.sender, address(this), used);
        // seizedCollateral = used * bonusBps / 10000 * colPerDebtNum / colPerDebtDen
        uint256 seized = (used * bonusBps * colPerDebtNum) / (10000 * colPerDebtDen);
        MockERC20(collateralAsset).transfer(msg.sender, seized);
    }
}

contract LiqExecutorTest {
    LiqExecutor internal exec;
    MockERC20 internal weth;
    MockERC20 internal usdc;
    MockUniV2Pair internal pair;
    MockMorpho internal morpho;
    MockAaveV3Pool internal aave;

    function setUp() public {
        exec = new LiqExecutor();
        weth = new MockERC20("WETH", 18);
        usdc = new MockERC20("USDC", 18); // 18 dec for clean math in unit test

        // DEX price: 1 WETH = 3000 USDC (deep liquidity: 1000 WETH / 3,000,000 USDC)
        pair = new MockUniV2Pair(weth, usdc);
        weth.mint(address(pair), 1000e18);
        usdc.mint(address(pair), 3_000_000e18);
        pair.sync();

        morpho = new MockMorpho();
        aave = new MockAaveV3Pool();

        exec.setMorphoBlue(address(morpho));
        exec.setAllowedLendingPool(address(aave), true);

        // Seed Morpho & Aave vaults
        weth.mint(address(morpho), 100e18);
        usdc.mint(address(morpho), 500_000e18);
        weth.mint(address(aave), 100e18);
    }

    function _packV2Step(address pool, bool zeroForOne, address tokenOut)
        internal
        pure
        returns (bytes memory)
    {
        uint8 flags = zeroForOne ? 1 : 0; // protocol = 0 (UniV2)
        return abi.encodePacked(pool, flags, tokenOut);
    }

    function testMorphoNativeLiquidationProfitAndSweep() public {
        address coldWallet = address(0xC01D);
        exec.setProfitRecipient(coldWallet);

        // Seize 1.05 WETH (~3137 USDC after V2 fee/slippage), repay 3000 USDC -> ~137 USDC profit
        morpho.configureLiquidation(1.05e18, 3000e18);

        MorphoMarketParams memory mp = MorphoMarketParams({
            loanToken: address(usdc),
            collateralToken: address(weth),
            oracle: address(0x1111),
            irm: address(0x2222),
            lltv: 0.86e18
        });

        bytes memory steps = _packV2Step(address(pair), true, address(usdc));
        uint256 profit = exec.executeMorphoLiquidation(
            mp, address(0xB0B), 1.05e18, 0, steps, 100e18, uint64(block.number + 2)
        );

        require(profit > 130e18, "expected >130 USDC profit");
        require(usdc.balanceOf(coldWallet) == profit, "profit swept to cold wallet");
        require(usdc.balanceOf(address(exec)) == 0, "executor keeps zero balance");
        require(usdc.allowance(address(exec), address(morpho)) == 0, "no residual allowance");
    }

    function testAaveV3FlashLiquidationViaMorphoZeroFee() public {
        // Borrow 3000 USDC from Morpho (0 fee), liquidate Aave (5% bonus => 1.05 WETH), sell on V2
        bytes memory steps = _packV2Step(address(pair), true, address(usdc));
        uint256 profit = exec.executeAaveV3Liquidation(
            address(aave),
            address(weth),
            address(usdc),
            address(0xB0B),
            3000e18,
            steps,
            100e18,
            uint64(block.number + 2)
        );

        require(profit > 130e18, "expected >130 USDC profit");
        require(usdc.balanceOf(address(exec)) == profit, "profit in executor");
        require(morpho.flashLoanCalls() == 1, "used morpho flashloan");
        require(usdc.allowance(address(exec), address(aave)) == 0, "aave allowance zero");
        require(usdc.allowance(address(exec), address(morpho)) == 0, "morpho allowance zero");
    }

    function testAaveV3PartialDebtConsumptionClearsAllowance() public {
        // Flashloan 3000 USDC, but Aave only takes 2000 USDC (close factor / debt cap)
        aave.setActualDebtCap(2000e18);
        bytes memory steps = _packV2Step(address(pair), true, address(usdc));

        uint256 profit = exec.executeAaveV3Liquidation(
            address(aave),
            address(weth),
            address(usdc),
            address(0xB0B),
            3000e18,
            steps,
            50e18,
            0
        );

        require(profit > 80e18, "expected >80 USDC profit on 2000 debt");
        require(usdc.allowance(address(exec), address(aave)) == 0, "residual aave allowance cleared");
    }

    function testAaveV3EarlyRevertWhenHealthySkipsFlashLoan() public {
        aave.setHealthFactor(1.05e18);
        bytes memory steps = _packV2Step(address(pair), true, address(usdc));

        bool reverted;
        try exec.executeAaveV3Liquidation(
            address(aave),
            address(weth),
            address(usdc),
            address(0xB0B),
            3000e18,
            steps,
            1e18,
            0
        ) {
            reverted = false;
        } catch {
            reverted = true;
        }

        require(reverted, "should revert when healthy");
        require(morpho.flashLoanCalls() == 0, "must skip flashloan on healthy position");
    }

    function testUnauthorizedCallbackReverts() public {
        bool reverted;
        try exec.onMorphoLiquidate(100e18, "") {
            reverted = false;
        } catch {
            reverted = true;
        }
        require(reverted, "external onMorphoLiquidate must revert");

        try exec.onMorphoFlashLoan(100e18, "") {
            reverted = false;
        } catch {
            reverted = true;
        }
        require(reverted, "external onMorphoFlashLoan must revert");
    }
}
