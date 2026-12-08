// SPDX-License-Identifier: MIT
pragma solidity ^0.8.28;

import {ArbExecutor} from "../src/ArbExecutor.sol";

interface Vm {
    function envUint(string calldata name) external view returns (uint256);
    function startBroadcast(uint256 privateKey) external;
    function stopBroadcast() external;
}

/// @notice Base 主网一键部署脚本：
/// forge script script/Deploy.s.sol:DeployArbExecutor --rpc-url $BASE_HTTP_RPC --broadcast
contract DeployArbExecutor {
    Vm internal constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function run() external returns (ArbExecutor deployed) {
        uint256 deployerKey = vm.envUint("PRIVATE_KEY");
        vm.startBroadcast(deployerKey);
        deployed = new ArbExecutor();
        vm.stopBroadcast();
    }
}
