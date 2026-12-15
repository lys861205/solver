# Base Triple-Engine MEV / Intent / Liquidation Solver (Rust + Foundry)

一套以**零本金、极致低 Gas、7×24 无人值守**为目标、部署在 **Base 链（Chain ID 8453）** 的三引擎链上求解器系统：

- **引擎 A（DEX 事后原子搬砖）**：主 WS + 可选 Base 200ms Flashblocks 预确认流 + 冗余 WS 竞速监听全所流动性事件，本地维护精确 V2 / Solidly Stable / V3 跨 Tick / V4 内存状态机；微秒级搜索多本位币（`WETH / USDC / cbBTC / AERO`）2~4 跳闭环，支持**单笔合批（`executeBatchArbPacked`）**与零本金 Flash Swap 原子套利。
- **引擎 B（UniswapX 用户意图吃单）**：轮询 Base 链 UniswapX `PriorityOrder` 开放订单流，复用本地 `PoolStore` 求解 1~2 跳最优兑付路由并针对 `mpsPerPriorityFeeWei` 曲线二分出价，通过 `PriorityOrderReactor` 的 `reactorCallback` 零本金吃单留存盈余（支持 ERC20 与原生 ETH 输出）。
- **引擎 C（借贷协议零本金原子清算）**：覆盖 Base 链 **Morpho Blue、Aave V3、Seamless**，增量追踪借款仓位与健康因子，通过独立清算合约 `LiqExecutor.sol` 利用闪电贷/回调零本金完成抵押品扣押与 DEX 变现。

### 支持的 DEX 与借贷协议

| 类别 | 支持协议 |
| :--- | :--- |
| **DEX（引擎 A / B / C 变现）** | Uniswap V2 / V3 / V4、Aerodrome V2（Volatile & Stable）/ Slipstream CL、PancakeSwap V3、SushiSwap V3 |
| **Intent（引擎 B）** | UniswapX `PriorityOrderReactor`（Base） |
| **Lending（引擎 C）** | Morpho Blue、Aave V3、Seamless |

---

## 核心工程特性

- **零盲窗冷启动 & 状态自愈**：先建 WS 订阅缓冲日志，再锚定单一区块 Multicall3 全量拉快照并重放增量日志；运行期支持动态长尾池发现、V3/V4 越界 Tick 热补拉、Aerodrome CL 动态费率事件驱动刷新与同块漂移池定点自愈。
- **全口径 Gas 精算与自适应 PGA 竞价**：实时跟踪 Base L2 BaseFee 与 OP Stack `GasPriceOracle` L1 Data Fee；按协议与省气路径精算 `gas_used`，严格校验盈亏平衡，并支持按池子竞争胜率自适应调节 Bribe 比例。
- **极致低 Gas 原子合约**：41B/跳紧凑位打包 Calldata、EIP-1153 瞬态存储防伪装回调锁、纯 V3/CL 逆序嵌套 Flash Swap、V3→V2 直连省中转、入口前置状态断言（`executeArbPackedGuarded` 被抢跑时 ~26k Gas 早退）、利润自动归集冷钱包与沉淀 WETH 自动解包补气。
- **超低延迟执行架构**：支持可选本地进程内 `revm`（`< 1ms` 热内存模拟 + `prestateTracer` 每块增量同步）、多 EOA 热钱包并发池（消除单钱包 Nonce 队头阻塞）与多 RPC 节点并发广播。
- **7×24 风控与可观测性**：UTC 日内净亏损止损（重启从 JSONL 账本自动恢复）、全局连续失败熔断、单池毒池隔离（智能区分正常 MEV 竞争失败与异常错误）、Prometheus `/metrics` & `/healthz`、Telegram 双向交互 Bot 与本地单页 Owner 管理面板。

---

## 目录结构

```text
solver/
├── .env.example                    # 完整环境变量配置模板
├── dex-solver.service              # Linux systemd 7×24 守护服务模板
├── owner-panel.html                # Owner 本地单页管理面板（多热钱包/归集/补气/提现）
├── engine/                         # Rust 链下三引擎求解器
│   ├── Cargo.toml
│   ├── data/trades.jsonl           # JSONL 实盘交易与复盘账本
│   └── src/
│       ├── config.rs               # Base 主网官方合约/代币地址与环境变量解析
│       ├── math/                   # V2（含闭式最优解）、Solidly Stable、V3 跨 Tick 256-bit 数学库
│       ├── dex/                    # 统一 Pool Trait 与 V2 / V3 / CL / V4 内存状态机
│       ├── rpc/                    # ABI、动态池发现与快照、零盲窗 WS、Flashblocks、PoolStore、Quoter 复核
│       ├── strategy/               # 多本位币套利图（2~4 跳）、SpotRateTable 快筛、网格/三分寻优、Shadow 统计
│       ├── intent/                 # UniswapX PriorityOrder 轮询解码与路由/出价求解
│       ├── liquidation/            # 引擎 C：Morpho / Aave V3 / Seamless 仓位追踪、清算规划与执行
│       ├── sim/                    # 本地进程内 revm HotMemDb、模拟执行与 prestateTracer 增量同步
│       ├── exec/                   # 合约编码、动态 PGA、多 EOA 并发签名广播、RiskGuard、TxTracker 与 Revert 归因
│       ├── ops/                    # JSONL 账本、Prometheus 指标、Webhook/TG 告警、Telegram 交互 Bot
│       └── main.rs                 # 三引擎并发主循环与优雅停机
└── contracts/                      # Foundry 链上原子执行合约
    ├── foundry.toml
    ├── src/
    │   ├── ArbExecutor.sol         # 引擎 A/B：零本金 Flash Swap 套利 & UniswapX 吃单合约
    │   └── LiqExecutor.sol         # 引擎 C：零本金原子清算合约（Morpho / Aave V3 / Seamless）
    ├── test/
    │   ├── ArbExecutor.t.sol       # ArbExecutor 离线单测与安全攻击测试（39 项）
    │   ├── ArbExecutorFork.t.sol   # Base 主网 Fork 集成测试（需公网 RPC）
    │   └── LiqExecutor.t.sol       # LiqExecutor 离线单测（5 项）
    └── script/
        ├── Deploy.s.sol            # ArbExecutor 一键部署脚本
        └── DeployLiq.s.sol         # LiqExecutor 一键部署脚本
```

---

## 快速开始与离线测试（0 网络、0 花费）

项目内置完整的离线单测（含在本地 `revm` 中加载真实编译后的 `ArbExecutor` 字节码执行端到端套利的测试），无需公网 RPC 即可验证核心逻辑：

```bash
# 1. Rust 链下引擎全部离线单元测试（86 项，自动跳过 1 项需公网的 smoke test）
cd engine && cargo test --offline

# 2. Foundry 智能合约全部离线单元测试（44 项，跳过需公网的 Fork 测试）
cd ../contracts && forge test --no-match-path test/ArbExecutorFork.t.sol --gas-report

# 3. （可选）有 Base RPC 时运行主网 Fork 测试
# BASE_HTTP_RPC=https://mainnet.base.org forge test --match-path test/ArbExecutorFork.t.sol -vv
```

---

## Shadow Mode 影子模式验证（强烈建议先跑 24~48 小时）

```bash
cp .env.example .env
# 保持 SHADOW_MODE=true（以及 LIQ_SHADOW_MODE=true）
# 建议在 .env 中填入低延迟 Base HTTP/WS RPC（如 Alchemy / QuickNode / 本地 op-reth）
cd engine && cargo run --release
```

影子模式下引擎连接真实 Base 行情，完整执行建图、寻优、QuoterV2 逐跳比对、B+1 块存活率统计及可选合约 `eth_call` 预模拟，**不会发送任何链上交易**。

---

## 主网部署与灰度上线指南

### 1. 部署链上执行合约

准备一个**全新的独立热钱包**并仅转入少量 ETH（如 `0.005~0.01 ETH` 作为部署与灰度 Gas）：

```bash
export BASE_HTTP_RPC=https://mainnet.base.org
export PRIVATE_KEY=0x你的部署钱包私钥

cd contracts

# 部署引擎 A/B 合约（ArbExecutor）
forge script script/Deploy.s.sol:DeployArbExecutor \
  --rpc-url $BASE_HTTP_RPC \
  --broadcast

# （可选）如需启用引擎 C 清算，部署独立清算合约（LiqExecutor）
forge script script/DeployLiq.s.sol:DeployLiqExecutor \
  --rpc-url $BASE_HTTP_RPC \
  --broadcast
```

将输出的合约地址分别填入 `.env` 的 `ARB_EXECUTOR_ADDRESS`（及可选 `LIQ_EXECUTOR_ADDRESS`）。

### 2. 使用 Owner 管理面板配置安全参数

直接在浏览器打开项目根目录的 [owner-panel.html](./owner-panel.html)，连接部署钱包（Owner），可可视化完成：
- **Owner / Operator 权限分离**：将冷钱包设为 Owner，热钱包设为 Operator，或通过 `setAllowedOperator` 授权 `EXTRA_PRIVATE_KEYS` 多热钱包并发池。
- **利润自动归集**：配置 `profitRecipient` 为冷钱包地址，每笔盈利后合约自动直转利润，合约零余额留存。
- **热钱包 Gas 自动补充**：通过 `setGasRefillConfig` 设置目标水位、上限与冷却时间，热钱包余额不足时由合约自动解包沉淀 WETH 补气。
- **批量提现**：一键提取合约内残留 ERC20 或 ETH。

也可以通过 Foundry `cast` 命令行手动提取利润：

```bash
# 提取 WETH（Base WETH: 0x4200000000000000000000000000000000000006）
cast send $ARB_EXECUTOR_ADDRESS \
  "withdrawToken(address,address)" \
  0x4200000000000000000000000000000000000006 \
  0x你的冷钱包地址 \
  --rpc-url $BASE_HTTP_RPC \
  --private-key $PRIVATE_KEY
```

### 3. 小额实盘灰度启动

1. 保持 `SHADOW_MODE=true`，填入 `ARB_EXECUTOR_ADDRESS` 和 `PRIVATE_KEY`，观察 `[SHADOW] eth_call simulation PASSED` 日志确认合约调用完全畅通。
2. 确认无误后将 `.env` 中 `SHADOW_MODE=false`（清算引擎独立由 `ENABLE_LIQUIDATIONS` 与 `LIQ_SHADOW_MODE` 控制），重启引擎即可实盘运行。

---

## 核心环境变量速查

完整说明与默认值见 [.env.example](./.env.example)：

| 分组 | 常用变量 | 说明 |
| :--- | :--- | :--- |
| **节点与行情** | `BASE_HTTP_RPC`, `BASE_WS_RPC`, `EXTRA_WS_RPCS`, `FLASHBLOCKS_WS_URL`, `BROADCAST_RPCS` | 主 RPC、冗余 WS 竞速、200ms Flashblocks 流与多节点并发广播 |
| **策略与池发现** | `DYNAMIC_DISCOVERY_ENABLED`, `MAX_CYCLE_HOPS`, `POOL_REDISCOVER_SECS`, `BLOCK_DRAIN_QUIET_MS` | 动态长尾池发现、最大跳数（2~4）、定时重订阅与同块排空窗口 |
| **实盘与竞价** | `SHADOW_MODE`, `MIN_PROFIT_WEI`, `PROFIT_BRIBE_BPS`, `ADAPTIVE_BIDDING`, `MAX_BRIBE_BPS`, `MAX_PRIORITY_FEE_WEI`, `MAX_BASE_FEE_WEI`, `EXTRA_PRIVATE_KEYS` | 影子/实盘切换、净利底线、自适应 PGA 竞价与多热钱包并发池 |
| **模拟与加速** | `ENABLE_LOCAL_REVM`, `TRACE_HTTP_RPC`, `SKIP_PREFLIGHT_SIM`, `ENABLE_STATE_GUARD` | 本地 `revm` `<1ms` 模拟、实盘跳过远程预模拟、合约入口状态断言 |
| **引擎 B（意图）** | `ENABLE_INTENTS`, `UNISWAPX_API_URL`, `INTENT_POLL_INTERVAL_MS`, `INTENT_BRIBE_BPS` | UniswapX `PriorityOrder` 开关、轮询间隔与专属竞价比例 |
| **引擎 C（清算）** | `ENABLE_LIQUIDATIONS`, `LIQ_SHADOW_MODE`, `LIQ_EXECUTOR_ADDRESS`, `LIQ_MIN_PROFIT_WEI`, `LIQ_BRIBE_BPS` | Morpho / Aave V3 / Seamless 清算开关与独立参数 |
| **风控与运维** | `MAX_DAILY_LOSS_WEI`, `AUTO_GAS_REFILL_TRIGGER_WEI`, `JOURNAL_PATH`, `METRICS_BIND_ADDR`, `TELEGRAM_BOT_TOKEN`, `TELEGRAM_CHAT_ID`, `ALERT_WEBHOOK_URL` | UTC 日内止损、自动补气、JSONL 账本、Prometheus 监控与告警/Bot |

---

## 生产部署与 7×24 运维

### 1. systemd 守护运行（Linux）

项目已提供 [dex-solver.service](./dex-solver.service) 模板，支持自动重启、加载 `.env` 与 15s 优雅停机排空在途交易：

```bash
# 先编译 release 二进制
cd engine && cargo build --release

# 修改 dex-solver.service 中的 YOUR_USER 与路径后安装启动
sudo cp ../dex-solver.service /etc/systemd/system/dex-solver.service
sudo systemctl daemon-reload
sudo systemctl enable --now dex-solver
journalctl -u dex-solver -f
```

### 2. Prometheus 监控 & Telegram 交互指令

- **Prometheus**：在 `.env` 配置 `METRICS_BIND_ADDR=127.0.0.1:9090` 后暴露 `/metrics` 与 `/healthz`。
- **Telegram 双向 Bot**：配置 `TELEGRAM_BOT_TOKEN` 与 `TELEGRAM_CHAT_ID` 后（严格校验 `chat_id` 白名单），可直接在 Telegram 中发送：
  - `/status`：查看区块高度、池子数量、运行/暂停状态
  - `/balance`：查看热钱包 ETH 余额与合约沉淀资产
  - `/liq`：查看清算引擎 C 的 Morpho / Aave V3 / Seamless 监控快照
  - `/pause` / `/resume`：远程暂停或恢复实盘发单
  - `/refill`：手动触发合约 `refillOperatorGas()` 为热钱包补气
