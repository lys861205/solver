// SPDX-License-Identifier: MIT
pragma solidity ^0.8.28;

import {LiqExecutor} from "../src/LiqExecutor.sol";

interface Vm {
    function envUint(string calldata name) external view returns (uint256);
    function startBroadcast(uint256 privateKey) external;
    function stopBroadcast() external;
}

/// @notice Base 主网独立清算合约一键部署脚本：
/// forge script script/DeployLiq.s.sol:DeployLiqExecutor --rpc-url $BASE_HTTP_RPC --broadcast
contract DeployLiqExecutor {
    Vm internal constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function run() external returns (LiqExecutor deployed) {
        uint256 deployerKey = vm.envUint("PRIVATE_KEY");
        vm.startBroadcast(deployerKey);
        deployed = new LiqExecutor();
        vm.stopBroadcast();
    }
}
