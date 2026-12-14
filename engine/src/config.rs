use alloy::primitives::{address, Address, U256};
use anyhow::{Context, Result};
use std::collections::HashSet;
use std::str::FromStr;

/// Base Mainnet (Chain ID 8453) 官方核心合约与代币地址
pub mod base_addresses {
    use super::*;

    pub const CHAIN_ID: u64 = 8453;

    // 核心基础代币 + Base 高波动零税蓝筹/中盘活跃代币
    pub const WETH: Address = address!("4200000000000000000000000000000000000006");
    pub const USDC: Address = address!("833589fCD6eDb6E08f4c7C32D4f71b54bdA02913");
    pub const USDBC: Address = address!("d9aAEc86B65D86f6A7B5B1b0c42FFA531710b6CA");
    pub const CBBTC: Address = address!("cbB7C0000aB88B473b1f5aFd9ef808440eed33Bf");
    pub const AERO: Address = address!("940181a94A35A4569E4529A3CDfB74e38FD98631");
    pub const CBETH: Address = address!("2ae3f1ec739f50433278faa5667e7233bf0dec22");
    pub const WSTETH: Address = address!("c1CBa3fCea344f92D9239c08C0568f6F2F0ee452");
    pub const EURC: Address = address!("60a3E35Cc302bFA44Cb288Bc5a4F316Fdb1adb42");
    pub const VIRTUAL: Address = address!("0b3e328455c4059EEb9e3f84b5543F74E24e7E1b");
    pub const BRETT: Address = address!("532f27101965dd16442E59d40670FaF5eBB142E4");
    pub const DEGEN: Address = address!("4ed4E862860beD51a9570b96d89aF5E1B0Efefed");
    pub const TOSHI: Address = address!("AC1Bd2486aAf3B5C0fc3Fd868558b082a531B2B4");
    pub const MORPHO: Address = address!("BAa5CC21fd487B8Fcc2F632f3F4E8D37262a0842");
    pub const WELL: Address = address!("A88594D404727625A9437C3f886C7643872296AE");

    // 经链上实盘深度 + GoPlus 零税（0/0 tax, non-honeypot）验证的高活跃跨 DEX 长尾代币
    pub const VVV: Address = address!("acfE6019Ed1A7Dc6f7B508C02d1b04ec88cC21bf");
    pub const USOL: Address = address!("311935Cd80B76769bF2ecC9D8Ab7635b2139cf82");
    pub const ICNT: Address = address!("E0Cd4cAcDdcBF4f36e845407CE53E87717b6601D");
    pub const ELSA: Address = address!("29CC30f9D113B356Ce408667aa6433589CeCBDcA");
    pub const REPPO: Address = address!("Ff8104251E7761163faC3211eF5583FB3F8583d6");
    pub const CLANKER: Address = address!("1bc0c42215582d5A085795f4baDbaC3ff36d1Bcb");
    pub const NVDAC: Address = address!("b20000000000000000000078ee7ce2fe4908108c");
    pub const BNKR: Address = address!("22aF33FE49fD1Fa80c7149773dDe5890D3c76F3b");
    pub const KTA: Address = address!("c0634090F2Fe6c6d75e61Be2b949464aBB498973");

    // Uniswap V2 on Base
    pub const UNISWAP_V2_FACTORY: Address = address!("8909Dc15e40173Ff4699343b6eB8132c65e18eC6");
    pub const UNISWAP_V2_ROUTER02: Address = address!("4752ba5DBc23f44D87826276BF6Fd6b1C372aD24");

    // Uniswap V3 on Base
    pub const UNISWAP_V3_FACTORY: Address = address!("33128a8fC17869897dcE68Ed026d694621f6FDfD");
    pub const UNISWAP_V3_QUOTER_V2: Address = address!("3d4e44Eb1374240CE5F1B871ab261CD16335B76a");
    pub const UNISWAP_V3_SWAP_ROUTER02: Address =
        address!("2626664c2603336E57B271c5C0b26F421741e481");

    // Aerodrome Finance on Base (V2 PoolFactory + Slipstream CLFactory + CL QuoterV2)
    pub const AERODROME_V2_FACTORY: Address = address!("420DD381b31aEf6683db6B902084cB0FFECe40Da");
    pub const AERODROME_CL_FACTORY: Address = address!("5e7BB104d84c7CB9B682AaC2F3d509f5F406809A");
    pub const AERODROME_CL_QUOTER_V2: Address =
        address!("254cF9E1E6e233aa1AC962CB9B05b2cfeAaE15b0");

    // PancakeSwap V3 on Base
    pub const PANCAKE_V3_FACTORY: Address = address!("0BFbCF9fa4f9C56B0F40a671Ad40E0805A091865");
    pub const PANCAKE_V3_QUOTER_V2: Address = address!("B048Bbc1Ee6b733FFfCFb9e9CeF7375518e25997");

    // SushiSwap V3 on Base
    pub const SUSHI_V3_FACTORY: Address = address!("c35DADB65012eC5796536bD9864eD8773aBc74C4");
    pub const SUSHI_V3_QUOTER_V2: Address = address!("b1E835Dc2785b52265711e17fCCb0fd018226a6e");

    // Uniswap V4 on Base (Official Singleton PoolManager + StateView + V4Quoter)
    pub const UNISWAP_V4_POOL_MANAGER: Address =
        address!("498581fF718922c3f8e6A244956aF099B2652b2b");
    pub const UNISWAP_V4_STATE_VIEW: Address =
        address!("a3c0c9b65bad0b08107aa264b0f3db444b867a71");
    pub const UNISWAP_V4_QUOTER: Address =
        address!("0d5e0f971ed27fbff6c2837bf31316121532048d");

    // UniswapX & Permit2 on Base
    pub const UNISWAPX_PRIORITY_ORDER_REACTOR: Address =
        address!("000000001Ec5656dcdB24D90DFa42742738De729");
    pub const PERMIT2: Address = address!("000000000022D473030F116dDEE9F6B43aC78BA3");

    // Base 官方基础设施合约（Multicall3 + OP Stack L1 GasPriceOracle）
    pub const MULTICALL3: Address = address!("cA11bde05977b3631167028862bE2a173976CA11");
    pub const GAS_PRICE_ORACLE: Address = address!("420000000000000000000000000000000000000F");

    // Base 官方借贷协议（引擎 C：零本金原子清算 Phase 1）
    pub const MORPHO_BLUE: Address = address!("BBBBBbbBBb9cC5e90e3b3Af64bdAF62C37EEFFCb");
    pub const AAVE_V3_POOL: Address = address!("A238Dd80C259a72e81d7e4664a9801593F98d1c5");
    pub const AAVE_V3_ORACLE: Address = address!("2Cc0Fc26eD4563A5ce5e8bdcfe1A2878676Ae156");
    pub const AAVE_V3_DATA_PROVIDER: Address = address!("2d8A3C5677189723C4cB8873CfC9C8976FDF38Ac");
    pub const SEAMLESS_POOL: Address = address!("8F44Fd754285aa6A2b8B9B97739B79746e0475a7");
    pub const SEAMLESS_ORACLE: Address = address!("FDd4e83890BCcd1fbF9b10d71a5cc0a738753b01");
    pub const SEAMLESS_DATA_PROVIDER: Address = address!("2A0979257105834789bC6b9E1B00446DFbA8dFBa");
}

#[derive(Debug, Clone)]
pub struct AppConfig {
    pub chain_id: u64,
    pub http_rpc_url: String,
    pub ws_rpc_url: String,
    /// 可选额外冗余 WS RPC 列表（逗号分隔 `EXTRA_WS_RPCS`），与主 WS 并行竞速取最快 200ms 日志
    pub extra_ws_rpc_urls: Vec<String>,
    /// 可选 Base 200ms Flashblocks 兼容 WebSocket 预确认流地址（`FLASHBLOCKS_WS_URL`，留空关闭）
    pub flashblocks_ws_url: Option<String>,
    /// 可选多节点并发广播 RPC 列表（逗号分隔 `BROADCAST_RPCS`，实盘时与主 HTTP RPC 并行直达 Sequencer）
    pub broadcast_rpc_urls: Vec<String>,
    /// 是否开启动态链上活跃池/长尾代币自动发现（默认 true，打破 14 个硬编码蓝筹限制）
    pub dynamic_discovery_enabled: bool,
    /// 动态池发现回溯区块数（默认 1500 块，Base 200ms 节奏约 5 分钟活跃窗口）
    pub dynamic_discovery_lookback_blocks: u64,
    /// 动态发现最多额外纳入的活跃池子数（默认 120）
    pub dynamic_max_pools: usize,
    /// 可选手动追加关注的代币地址列表（逗号分隔 `EXTRA_TOKENS`，自动与 WETH/USDC 配对扫描全所及 V4）
    pub extra_tokens: Vec<Address>,
    /// 可选代币黑名单（逗号分隔 `TOKEN_BLACKLIST`，排除已知含税/异常代币）
    pub token_blacklist: HashSet<Address>,
    pub shadow_mode: bool,
    pub min_profit_wei: U256,
    pub estimated_gas_units: u64,
    pub executor_address: Option<Address>,
    pub private_key: Option<String>,
    /// 可选多热钱包并发池额外私钥列表（逗号分隔 `EXTRA_PRIVATE_KEYS`，需 Owner 先在合约 `setAllowedOperator` 授权）
    pub extra_private_keys: Vec<String>,
    pub max_priority_fee_wei: u128,
    /// 允许执行的最大基础 BaseFee（默认 5 gwei，仅拦截异常拥堵，不封顶毛利驱动的 Priority Fee）
    pub max_base_fee_wei: U256,
    /// DEX 套利基准竞价比例（bps，默认 8000 = 80%）
    pub profit_bribe_bps: u64,
    /// 是否启用按池子胜率/抢跑反馈的自适应竞价（默认 true：竞争 Revert +10%，成功成交 -3.5%）
    pub adaptive_bidding: bool,
    /// 自适应竞价最高比例上限（bps，默认 9000 = 90%）
    pub max_bribe_bps: u64,
    /// 合约级 `maxBlockNumber` 相对当前块的偏移（Base 每 2 秒封 1 个 L2 块、内含 10 个 200ms Flashblock；默认 2 块）
    pub max_block_offset: u64,
    /// 启用合约入口前置价格/储备状态断言（`executeArbPackedGuarded`，被抢跑时 ~26k gas 早退省 80%+ Revert Gas；默认 true）
    pub enable_state_guard: bool,
    /// 闭环最大跳数（2~4，默认 3；设为 4 会显著增加运行期闭环数量与 CPU 开销）
    pub max_cycle_hops: u32,
    /// 运行期重新发现新池并入图周期（秒，0 表示禁用；启用后定时做一次零盲窗全量重订阅）
    pub pool_rediscover_secs: u64,
    /// UniswapX PriorityOrder 专属高竞争竞价比例（bps，默认 8800 = 88%，与 DEX 套利解耦）
    pub intent_bribe_bps: u64,
    /// 实盘 DEX 套利跳过远程 `eth_call` 预模拟直接本地签名并发广播（默认 false；仅影响 DEX 套利，不影响 UniswapX 意图单）
    pub skip_preflight_sim: bool,
    /// 启用本地进程内 `revm` (< 1ms) 热内存模拟与每块 `prestateTracer` 增量状态同步（需节点支持 `debug_traceBlockByNumber`）
    pub enable_local_revm: bool,
    /// 可选独立 Trace/本地节点 HTTP RPC（留空则复用 `BASE_HTTP_RPC`）
    pub trace_http_rpc_url: Option<String>,
    /// 同块 WS 日志自适应静默排空窗口（ms，默认 8ms，适配 Base 200ms 出块节奏：连续静默满该时长即刻求解）
    pub block_drain_quiet_ms: u64,
    /// 同块 WS 日志最大等待上限（ms，默认 25ms：高负载区块防止无限续期）
    pub block_drain_max_ms: u64,
    pub enable_intents: bool,
    pub uniswapx_api_url: String,
    pub intent_poll_interval_ms: u64,
    /// 日内最大允许净亏损止损线（UTC 自然日，wei，0 表示不限制，默认 0.01 ETH）
    pub max_daily_loss_wei: U256,
    /// 同池子防抖冷却（ms，默认 50；in-flight 池锁已防止同池并发，过大的防抖会漏掉跨块连续机会）
    pub pool_debounce_ms: u64,
    /// 热钱包自动 Gas 补充触发水位（wei，0 表示禁用独立补气交易；默认 0.005 ETH，高于 0.002 ETH 停机线）
    pub auto_gas_refill_trigger_wei: U256,
    /// Aerodrome Slipstream 动态费率 Multicall3 刷新周期（秒，默认 15s；设 0 禁用）
    pub aero_fee_refresh_secs: u64,
    /// JSONL 交易与复盘日志落盘路径（默认 ./data/trades.jsonl；设为空禁用）
    pub journal_path: Option<String>,
    /// 可选 Prometheus `/metrics` & `/healthz` 绑定地址（如 127.0.0.1:9090）
    pub metrics_bind_addr: Option<String>,
    /// 可选 Telegram 告警 Bot Token / Chat ID 与通用 Webhook URL
    pub telegram_bot_token: Option<String>,
    pub telegram_chat_id: Option<String>,
    pub alert_webhook_url: Option<String>,
    // 引擎 C：零本金原子清算引擎（Morpho Blue + Aave V3 + Seamless）
    pub enable_liquidations: bool,
    pub liq_shadow_mode: bool,
    pub liq_executor_address: Option<Address>,
    pub liq_min_profit_wei: U256,
    pub liq_bribe_bps: u64,
    pub liq_estimated_gas_units: u64,
    pub liq_poll_interval_ms: u64,
    pub liq_lookback_blocks: u64,
    pub liq_enable_morpho: bool,
    pub liq_enable_aave_v3: bool,
    pub liq_enable_seamless: bool,
}

impl AppConfig {
    pub fn from_env() -> Result<Self> {
        let _ = dotenvy::dotenv();

        let http_rpc_url = std::env::var("BASE_HTTP_RPC")
            .unwrap_or_else(|_| "https://base-rpc.publicnode.com".to_string());
        let ws_rpc_url = std::env::var("BASE_WS_RPC")
            .unwrap_or_else(|_| "wss://base-rpc.publicnode.com".to_string());
        let shadow_mode = std::env::var("SHADOW_MODE")
            .unwrap_or_else(|_| "true".to_string())
            .parse::<bool>()
            .context("invalid SHADOW_MODE boolean")?;
        let min_profit_str =
            std::env::var("MIN_PROFIT_WEI").unwrap_or_else(|_| "500000000000000".to_string());
        let min_profit_wei =
            U256::from_str_radix(&min_profit_str, 10).context("invalid MIN_PROFIT_WEI")?;
        let estimated_gas_units = std::env::var("ESTIMATED_GAS_UNITS")
            .unwrap_or_else(|_| "220000".to_string())
            .parse::<u64>()
            .context("invalid ESTIMATED_GAS_UNITS")?;

        let executor_address = match std::env::var("ARB_EXECUTOR_ADDRESS") {
            Ok(s) if !s.trim().is_empty() => {
                Some(Address::from_str(s.trim()).context("invalid ARB_EXECUTOR_ADDRESS")?)
            }
            _ => None,
        };

        let private_key = std::env::var("PRIVATE_KEY")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let extra_private_keys: Vec<String> = std::env::var("EXTRA_PRIVATE_KEYS")
            .unwrap_or_default()
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty() && private_key.as_deref() != Some(s.as_str()))
            .collect();

        let broadcast_rpc_urls: Vec<String> = std::env::var("BROADCAST_RPCS")
            .unwrap_or_default()
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty() && s != &http_rpc_url)
            .collect();

        let extra_ws_rpc_urls: Vec<String> = std::env::var("EXTRA_WS_RPCS")
            .unwrap_or_default()
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty() && s != &ws_rpc_url)
            .collect();

        let flashblocks_ws_url = std::env::var("FLASHBLOCKS_WS_URL")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let dynamic_discovery_enabled = std::env::var("DYNAMIC_DISCOVERY_ENABLED")
            .unwrap_or_else(|_| "true".to_string())
            .parse::<bool>()
            .context("invalid DYNAMIC_DISCOVERY_ENABLED boolean")?;

        let dynamic_discovery_lookback_blocks = std::env::var("DYNAMIC_DISCOVERY_LOOKBACK_BLOCKS")
            .unwrap_or_else(|_| "1500".to_string())
            .parse::<u64>()
            .context("invalid DYNAMIC_DISCOVERY_LOOKBACK_BLOCKS")?
            .clamp(50, 20_000);

        let dynamic_max_pools = std::env::var("DYNAMIC_MAX_POOLS")
            .unwrap_or_else(|_| "120".to_string())
            .parse::<usize>()
            .context("invalid DYNAMIC_MAX_POOLS")?
            .clamp(0, 500);

        let mut extra_tokens = Vec::new();
        for tok in std::env::var("EXTRA_TOKENS").unwrap_or_default().split(',') {
            let t = tok.trim();
            if !t.is_empty() {
                let addr = Address::from_str(t)
                    .with_context(|| format!("invalid EXTRA_TOKENS address: {}", t))?;
                if !addr.is_zero() && !extra_tokens.contains(&addr) {
                    extra_tokens.push(addr);
                }
            }
        }

        let mut token_blacklist = HashSet::new();
        for tok in std::env::var("TOKEN_BLACKLIST")
            .unwrap_or_default()
            .split(',')
        {
            let t = tok.trim();
            if !t.is_empty() {
                let addr = Address::from_str(t)
                    .with_context(|| format!("invalid TOKEN_BLACKLIST address: {}", t))?;
                token_blacklist.insert(addr);
            }
        }

        let max_priority_fee_wei = std::env::var("MAX_PRIORITY_FEE_WEI")
            .unwrap_or_else(|_| "500000000000".to_string()) // 默认 500 gwei，避免大额暴利单被低上限锁死（仍受毛利盈亏平衡严格封顶）
            .parse::<u128>()
            .context("invalid MAX_PRIORITY_FEE_WEI")?;

        let max_base_fee_str =
            std::env::var("MAX_BASE_FEE_WEI").unwrap_or_else(|_| "5000000000".to_string()); // 5 gwei
        let max_base_fee_wei =
            U256::from_str_radix(&max_base_fee_str, 10).context("invalid MAX_BASE_FEE_WEI")?;

        let profit_bribe_bps = std::env::var("PROFIT_BRIBE_BPS")
            .unwrap_or_else(|_| "8000".to_string())
            .parse::<u64>()
            .context("invalid PROFIT_BRIBE_BPS")?
            .min(9_500);

        let adaptive_bidding = std::env::var("ADAPTIVE_BIDDING")
            .unwrap_or_else(|_| "true".to_string())
            .parse::<bool>()
            .context("invalid ADAPTIVE_BIDDING boolean")?;

        let max_bribe_bps = std::env::var("MAX_BRIBE_BPS")
            .unwrap_or_else(|_| "9000".to_string())
            .parse::<u64>()
            .context("invalid MAX_BRIBE_BPS")?
            .clamp(profit_bribe_bps, 9_500);

        let max_block_offset = std::env::var("MAX_BLOCK_OFFSET")
            .unwrap_or_else(|_| "2".to_string())
            .parse::<u64>()
            .context("invalid MAX_BLOCK_OFFSET")?
            .clamp(1, 12);

        let enable_state_guard = std::env::var("ENABLE_STATE_GUARD")
            .unwrap_or_else(|_| "true".to_string())
            .parse::<bool>()
            .context("invalid ENABLE_STATE_GUARD boolean")?;

        let max_cycle_hops = std::env::var("MAX_CYCLE_HOPS")
            .unwrap_or_else(|_| "3".to_string())
            .parse::<u32>()
            .context("invalid MAX_CYCLE_HOPS")?
            .clamp(2, 4);

        let pool_rediscover_secs = match std::env::var("POOL_REDISCOVER_SECS") {
            Ok(v) if !v.trim().is_empty() => v
                .trim()
                .parse::<u64>()
                .context("invalid POOL_REDISCOVER_SECS")?,
            _ => {
                if dynamic_discovery_enabled {
                    300
                } else {
                    0
                }
            }
        };

        let intent_bribe_bps = std::env::var("INTENT_BRIBE_BPS")
            .unwrap_or_else(|_| "8800".to_string())
            .parse::<u64>()
            .context("invalid INTENT_BRIBE_BPS")?
            .min(9_800);

        let skip_preflight_sim = std::env::var("SKIP_PREFLIGHT_SIM")
            .unwrap_or_else(|_| "false".to_string())
            .parse::<bool>()
            .context("invalid SKIP_PREFLIGHT_SIM boolean")?;

        let enable_local_revm = std::env::var("ENABLE_LOCAL_REVM")
            .unwrap_or_else(|_| "false".to_string())
            .parse::<bool>()
            .context("invalid ENABLE_LOCAL_REVM boolean")?;

        let trace_http_rpc_url = std::env::var("TRACE_HTTP_RPC")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let block_drain_quiet_ms = std::env::var("BLOCK_DRAIN_QUIET_MS")
            .unwrap_or_else(|_| "8".to_string())
            .parse::<u64>()
            .context("invalid BLOCK_DRAIN_QUIET_MS")?;

        let block_drain_max_ms = std::env::var("BLOCK_DRAIN_MAX_MS")
            .unwrap_or_else(|_| "25".to_string())
            .parse::<u64>()
            .context("invalid BLOCK_DRAIN_MAX_MS")?
            .max(block_drain_quiet_ms);

        let enable_intents = std::env::var("ENABLE_INTENTS")
            .unwrap_or_else(|_| "true".to_string())
            .parse::<bool>()
            .context("invalid ENABLE_INTENTS boolean")?;
        let uniswapx_api_url = std::env::var("UNISWAPX_API_URL")
            .unwrap_or_else(|_| "https://api.uniswap.org/v2/orders".to_string());
        let intent_poll_interval_ms = std::env::var("INTENT_POLL_INTERVAL_MS")
            .unwrap_or_else(|_| "400".to_string())
            .parse::<u64>()
            .context("invalid INTENT_POLL_INTERVAL_MS")?;

        let max_daily_loss_str = std::env::var("MAX_DAILY_LOSS_WEI")
            .unwrap_or_else(|_| "10000000000000000".to_string()); // 默认 0.01 ETH
        let max_daily_loss_wei =
            U256::from_str_radix(&max_daily_loss_str, 10).context("invalid MAX_DAILY_LOSS_WEI")?;

        let pool_debounce_ms = std::env::var("POOL_DEBOUNCE_MS")
            .unwrap_or_else(|_| "50".to_string())
            .parse::<u64>()
            .context("invalid POOL_DEBOUNCE_MS")?;

        let auto_refill_str = std::env::var("AUTO_GAS_REFILL_TRIGGER_WEI")
            .unwrap_or_else(|_| "5000000000000000".to_string()); // 默认 0.005 ETH
        let auto_gas_refill_trigger_wei = U256::from_str_radix(&auto_refill_str, 10)
            .context("invalid AUTO_GAS_REFILL_TRIGGER_WEI")?;

        let aero_fee_refresh_secs = std::env::var("AERO_FEE_REFRESH_SECS")
            .unwrap_or_else(|_| "10".to_string())
            .parse::<u64>()
            .context("invalid AERO_FEE_REFRESH_SECS")?;

        let journal_path = match std::env::var("JOURNAL_PATH") {
            Ok(s) => {
                let t = s.trim().to_string();
                if t.is_empty() { None } else { Some(t) }
            }
            Err(_) => Some("./data/trades.jsonl".to_string()),
        };

        let metrics_bind_addr = std::env::var("METRICS_BIND_ADDR")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let telegram_bot_token = std::env::var("TELEGRAM_BOT_TOKEN")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let telegram_chat_id = std::env::var("TELEGRAM_CHAT_ID")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let alert_webhook_url = std::env::var("ALERT_WEBHOOK_URL")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let enable_liquidations = std::env::var("ENABLE_LIQUIDATIONS")
            .unwrap_or_else(|_| "false".to_string())
            .parse::<bool>()
            .context("invalid ENABLE_LIQUIDATIONS boolean")?;
        let liq_shadow_mode = std::env::var("LIQ_SHADOW_MODE")
            .unwrap_or_else(|_| "true".to_string())
            .parse::<bool>()
            .context("invalid LIQ_SHADOW_MODE boolean")?;
        let liq_executor_address = std::env::var("LIQ_EXECUTOR_ADDRESS")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(|s| Address::from_str(s.trim()))
            .transpose()
            .context("invalid LIQ_EXECUTOR_ADDRESS")?;
        let liq_min_profit_wei = U256::from_str(
            &std::env::var("LIQ_MIN_PROFIT_WEI")
                .unwrap_or_else(|_| "500000000000000".to_string()),
        )
        .context("invalid LIQ_MIN_PROFIT_WEI")?;
        let liq_bribe_bps = std::env::var("LIQ_BRIBE_BPS")
            .unwrap_or_else(|_| "7500".to_string())
            .parse::<u64>()
            .context("invalid LIQ_BRIBE_BPS")?
            .min(9_500);
        let liq_estimated_gas_units = std::env::var("LIQ_ESTIMATED_GAS_UNITS")
            .unwrap_or_else(|_| "380000".to_string())
            .parse::<u64>()
            .context("invalid LIQ_ESTIMATED_GAS_UNITS")?;
        let liq_poll_interval_ms = std::env::var("LIQ_POLL_INTERVAL_MS")
            .unwrap_or_else(|_| "2000".to_string())
            .parse::<u64>()
            .context("invalid LIQ_POLL_INTERVAL_MS")?
            .max(200);
        let liq_lookback_blocks = std::env::var("LIQ_LOOKBACK_BLOCKS")
            .unwrap_or_else(|_| "10000".to_string())
            .parse::<u64>()
            .context("invalid LIQ_LOOKBACK_BLOCKS")?;
        let liq_enable_morpho = std::env::var("LIQ_ENABLE_MORPHO")
            .unwrap_or_else(|_| "true".to_string())
            .parse::<bool>()
            .context("invalid LIQ_ENABLE_MORPHO boolean")?;
        let liq_enable_aave_v3 = std::env::var("LIQ_ENABLE_AAVE_V3")
            .unwrap_or_else(|_| "true".to_string())
            .parse::<bool>()
            .context("invalid LIQ_ENABLE_AAVE_V3 boolean")?;
        let liq_enable_seamless = std::env::var("LIQ_ENABLE_SEAMLESS")
            .unwrap_or_else(|_| "true".to_string())
            .parse::<bool>()
            .context("invalid LIQ_ENABLE_SEAMLESS boolean")?;

        Ok(Self {
            chain_id: base_addresses::CHAIN_ID,
            http_rpc_url,
            ws_rpc_url,
            extra_ws_rpc_urls,
            flashblocks_ws_url,
            broadcast_rpc_urls,
            dynamic_discovery_enabled,
            dynamic_discovery_lookback_blocks,
            dynamic_max_pools,
            extra_tokens,
            token_blacklist,
            shadow_mode,
            min_profit_wei,
            estimated_gas_units,
            executor_address,
            private_key,
            extra_private_keys,
            max_priority_fee_wei,
            max_base_fee_wei,
            profit_bribe_bps,
            adaptive_bidding,
            max_bribe_bps,
            max_block_offset,
            enable_state_guard,
            max_cycle_hops,
            pool_rediscover_secs,
            intent_bribe_bps,
            skip_preflight_sim,
            enable_local_revm,
            trace_http_rpc_url,
            block_drain_quiet_ms,
            block_drain_max_ms,
            enable_intents,
            uniswapx_api_url,
            intent_poll_interval_ms,
            max_daily_loss_wei,
            pool_debounce_ms,
            auto_gas_refill_trigger_wei,
            aero_fee_refresh_secs,
            journal_path,
            metrics_bind_addr,
            telegram_bot_token,
            telegram_chat_id,
            alert_webhook_url,
            enable_liquidations,
            liq_shadow_mode,
            liq_executor_address,
            liq_min_profit_wei,
            liq_bribe_bps,
            liq_estimated_gas_units,
            liq_poll_interval_ms,
            liq_lookback_blocks,
            liq_enable_morpho,
            liq_enable_aave_v3,
            liq_enable_seamless,
        })
    }
}
