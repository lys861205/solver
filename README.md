# Base DEX Arbitrage & UniswapX Intent Solver (Rust + Foundry)

一套以**最低成本**为目标、部署在 **Base 链** 的双引擎 MEV/Solver 系统：
- **引擎 A（事后原子搬砖）**：WebSocket 实时监听 Uniswap V2/V3 的 `Sync`/`Swap`/`Mint`/`Burn` 事件，在本地内存维护精确 V3 跨 Tick 深度镜像，微秒级搜索 2~3 跳闭环价差并通过 Flash Swap 零本金搬砖。
- **引擎 B（UniswapX 用户意图吃单）**：轮询 Base 链 UniswapX `PriorityOrder` 公开订单流，复用本地池子状态机计算 1~2 跳最优兑付路由，通过 `PriorityOrderReactor` 的 `reactorCallback` 零本金吃单留存盈余。
- **零试错 Gas 成本**：内置 **Shadow Mode（影子模式）**、`QuoterV2` 实时复核、`eth_call` 发单前预模拟与连续失败熔断风控。

---

## 目录结构

```text
solver/
├── .env.example
├── engine/                       # Rust 链下套利引擎
│   ├── Cargo.toml
│   └── src/
│       ├── config.rs             # Base 主网官方地址与环境变量
│       ├── math/                 # Uniswap V2 & V3 256-bit 离线精确数学库
│       ├── dex/                  # 统一 Pool Trait 与 V2/V3 内存状态机
│       ├── rpc/                  # ABI、白名单初始加载、WS 事件订阅与断线自愈
│       ├── strategy/             # Token 图（2/3 跳）、三分搜索寻优、Shadow 统计
│       ├── exec/                 # eth_call 预模拟、EIP-1559 发单、风控熔断器
│       └── main.rs               # 事件驱动主循环
└── contracts/                    # Foundry 链上原子套利合约
    ├── foundry.toml
    ├── src/ArbExecutor.sol       # 零本金 Flash Swap 原子套利合约
    ├── test/ArbExecutor.t.sol    # 端到端单元测试与安全校验
    └── script/Deploy.s.sol       # Base 一键部署脚本
```

---

## 运行与灰度上线指南

### 1. 运行全部离线测试（0 网络、0 花费）
```bash
# Rust 引擎单元测试（15 项）
cd engine && cargo test --offline

# Foundry 智能合约测试（5 项）
cd ../contracts && forge test --gas-report
```

### 2. Shadow Mode 影子模式验证（强烈建议先跑 24~48 小时）
```bash
cp .env.example .env
# 保持 SHADOW_MODE=true，建议在 .env 中填入免费的 Alchemy / QuickNode Base RPC
cd engine && cargo run
```
此时引擎连接 Base 真实行情，只计算机会与利润统计，**不会发送任何链上交易**。

### 3. Base 主网部署 `ArbExecutor.sol`
准备一个**全新的独立热钱包**并仅转入少量 ETH（如 `0.005~0.01 ETH` 作为部署与灰度 Gas）：
```bash
export BASE_HTTP_RPC=https://mainnet.base.org
export PRIVATE_KEY=0x你的热钱包私钥

cd contracts
forge script script/Deploy.s.sol:DeployArbExecutor \
  --rpc-url $BASE_HTTP_RPC \
  --broadcast
```
记录输出的合约地址，填入 `.env` 的 `ARB_EXECUTOR_ADDRESS`。

### 4. 小额实盘灰度启动
1. 先保持 `SHADOW_MODE=true` + 填入 `ARB_EXECUTOR_ADDRESS` 和 `PRIVATE_KEY`，观察 `[SHADOW] eth_call simulation PASSED` 日志确认合约调用完全畅通。
2. 确认无误后将 `.env` 中 `SHADOW_MODE=false`，重启引擎即可开始实盘自动套利。

### 5. 提取合约利润到冷钱包
```bash
# 提取 WETH（Base WETH: 0x4200000000000000000000000000000000000006）
cast send $ARB_EXECUTOR_ADDRESS \
  "withdrawToken(address,address)" \
  0x4200000000000000000000000000000000000006 \
  0x你的冷钱包地址 \
  --rpc-url $BASE_HTTP_RPC \
  --private-key $PRIVATE_KEY
```

---

## 后续收益扩展建议
若希望显著提升 Base 链上的套利命中率，推荐按以下顺序迭代：
1. **接入 Base 龙头 DEX（Aerodrome）**：在 `engine/src/dex/` 中为 `DexPool` 新增 `AerodromeVolatile` / `AerodromeCL` 分支，并在 `ArbExecutor.sol` 新增对应协议 ID，即可一键开启 `Uniswap ↔ Aerodrome` 跨所套利。
2. **扩充白名单代币池**：在 `engine/src/rpc/loader.rs` 的 `default_base_token_pairs()` 中加入经过验证无转账税的活跃代币对（如 `AERO`、`VIRTUAL`、`BRETT` 等）。
