use alloy::eips::BlockId;
use alloy::primitives::{aliases::I24, aliases::U160, aliases::U24, U256};
use alloy::providers::Provider;
use anyhow::Result;

use crate::config::base_addresses::{
    AERODROME_CL_QUOTER_V2, PANCAKE_V3_QUOTER_V2, SUSHI_V3_QUOTER_V2, UNISWAP_V3_QUOTER_V2, WETH,
};
use crate::dex::DexProtocol;
use crate::intent::solver::estimate_value_in_weth;
use crate::math::v2::{get_amount_out, UNI_V2_FEE_BPS};
use crate::rpc::abi::{
    IAerodromeCLQuoterV2, IAerodromeV2Pool, IUniswapV2Pair, IUniswapV3QuoterV2,
};
use crate::rpc::store::PoolStore;
use crate::strategy::graph::SwapHop;
use crate::strategy::optimizer::ArbOpportunity;

/// 链上 QuoterV2 + 实时 Reserves 复核结果（免费 eth_call，包含真实跨 Tick 深度）
#[derive(Debug, Clone)]
pub struct VerifiedQuote {
    pub expected_out: U256,
    pub gross_profit_wei: U256,
    pub net_profit_wei: U256,
    pub total_ticks_crossed: u32,
    /// 本次所有跳统一锁定的链上区块号（避免多跳跨块读取不一致状态）
    pub verified_block: u64,
}

/// 通用逐跳链上复核（锁定在同一区块号执行，消除跨块状态失真）
///
/// 若 `block_number` 为 `None`，则先查询当前链上最新块高并锁定在该块上执行所有跳。
pub async fn verify_hops_onchain_at_block<P: Provider>(
    provider: &P,
    hops: &[SwapHop],
    amount_in: U256,
    block_number: Option<u64>,
) -> Result<(U256, u32, u64)> {
    let locked_block = match block_number {
        Some(b) => b,
        None => provider.get_block_number().await?,
    };
    let block_id = BlockId::number(locked_block);

    let aero_quoter = IAerodromeCLQuoterV2::new(AERODROME_CL_QUOTER_V2, provider);
    let mut current_amount = amount_in;
    let mut total_ticks_crossed = 0u32;

    for hop in hops {
        if current_amount.is_zero() {
            break;
        }
        match hop.protocol {
            DexProtocol::UniswapV2 => {
                let pair = IUniswapV2Pair::new(hop.pool_address, provider);
                let reserves = pair.getReserves().block(block_id).call().await?;
                let (r_in, r_out) = if hop.zero_for_one {
                    (U256::from(reserves.reserve0), U256::from(reserves.reserve1))
                } else {
                    (U256::from(reserves.reserve1), U256::from(reserves.reserve0))
                };
                current_amount = get_amount_out(current_amount, r_in, r_out, UNI_V2_FEE_BPS)?;
            }
            DexProtocol::UniswapV3 | DexProtocol::PancakeV3 | DexProtocol::SushiV3 => {
                let quoter_addr = match hop.protocol {
                    DexProtocol::PancakeV3 => PANCAKE_V3_QUOTER_V2,
                    DexProtocol::SushiV3 => SUSHI_V3_QUOTER_V2,
                    _ => UNISWAP_V3_QUOTER_V2,
                };
                let v3_quoter = IUniswapV3QuoterV2::new(quoter_addr, provider);
                let params = IUniswapV3QuoterV2::QuoteExactInputSingleParams {
                    tokenIn: hop.token_in,
                    tokenOut: hop.token_out,
                    amountIn: current_amount,
                    fee: U24::from(hop.fee_pips),
                    sqrtPriceLimitX96: U160::ZERO,
                };
                let res = v3_quoter
                    .quoteExactInputSingle(params)
                    .block(block_id)
                    .call()
                    .await?;
                current_amount = res.amountOut;
                total_ticks_crossed = total_ticks_crossed.saturating_add(res.initializedTicksCrossed);
            }
            DexProtocol::AerodromeV2 | DexProtocol::AerodromeStable => {
                let pool = IAerodromeV2Pool::new(hop.pool_address, provider);
                current_amount = pool
                    .getAmountOut(current_amount, hop.token_in)
                    .block(block_id)
                    .call()
                    .await?;
            }
            DexProtocol::AerodromeSlipstream => {
                let ts = I24::try_from(hop.tick_spacing)?;
                let params = IAerodromeCLQuoterV2::QuoteExactInputSingleParams {
                    tokenIn: hop.token_in,
                    tokenOut: hop.token_out,
                    amountIn: current_amount,
                    tickSpacing: ts,
                    sqrtPriceLimitX96: U160::ZERO,
                };
                let res = aero_quoter
                    .quoteExactInputSingle(params)
                    .block(block_id)
                    .call()
                    .await?;
                current_amount = res.amountOut;
                total_ticks_crossed = total_ticks_crossed.saturating_add(res.initializedTicksCrossed);
            }
        }
    }

    Ok((current_amount, total_ticks_crossed, locked_block))
}

/// 通用逐跳链上复核（同时服务于套利闭环与 UniswapX 用户意图路由，自动锁定当前最新块）
pub async fn verify_hops_onchain<P: Provider>(
    provider: &P,
    hops: &[SwapHop],
    amount_in: U256,
) -> Result<(U256, u32)> {
    let (out, ticks, _) = verify_hops_onchain_at_block(provider, hops, amount_in, None).await?;
    Ok((out, ticks))
}

/// 在指定区块（或当前最新块）上逐跳向 Base 链上核验套利闭环真实输出
///
/// 若传入了 `Some(block)` 但 HTTP 节点尚未同步到该块（常见于 WS 节点领先 HTTP 负载均衡节点），
/// 自动回退一次锁定当前最新块重试，避免偶发漏单。
pub async fn verify_opportunity_onchain_at_block<P: Provider>(
    provider: &P,
    store: Option<&PoolStore>,
    opp: &ArbOpportunity,
    block_number: Option<u64>,
) -> Result<VerifiedQuote> {
    let res = verify_hops_onchain_at_block(provider, &opp.hops, opp.amount_in, block_number).await;
    let (current_amount, total_ticks_crossed, verified_block) = match res {
        Ok(ok) => ok,
        Err(e) if block_number.is_some() => {
            let msg = e.to_string().to_lowercase();
            if msg.contains("header not found")
                || msg.contains("block not found")
                || msg.contains("unknown block")
                || msg.contains("missing trie node")
            {
                verify_hops_onchain_at_block(provider, &opp.hops, opp.amount_in, None).await?
            } else {
                return Err(e);
            }
        }
        Err(e) => return Err(e),
    };

    let gross_profit_token = current_amount.saturating_sub(opp.amount_in);
    let gross_profit_wei = if opp.base_token == WETH {
        gross_profit_token
    } else if let Some(s) = store {
        estimate_value_in_weth(s, opp.base_token, gross_profit_token)
    } else {
        gross_profit_token
    };
    let net_profit_wei = gross_profit_wei.saturating_sub(opp.estimated_gas_cost_wei);

    Ok(VerifiedQuote {
        expected_out: current_amount,
        gross_profit_wei,
        net_profit_wei,
        total_ticks_crossed,
        verified_block,
    })
}

/// 仅在触发 `[SHADOW HIT]` 时调用一次免费 `eth_call`，逐跳向 Base 链上核验套利闭环真实输出
pub async fn verify_opportunity_onchain<P: Provider>(
    provider: &P,
    opp: &ArbOpportunity,
) -> Result<VerifiedQuote> {
    verify_opportunity_onchain_at_block(provider, None, opp, None).await
}
