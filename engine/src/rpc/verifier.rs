use alloy::eips::BlockId;
use alloy::primitives::{aliases::I24, aliases::U160, aliases::U24, Address, U256, U512};
use alloy::providers::Provider;
use anyhow::Result;

use crate::config::base_addresses::{
    AERODROME_CL_QUOTER_V2, PANCAKE_V3_QUOTER_V2, SUSHI_V3_QUOTER_V2, UNISWAP_V3_QUOTER_V2,
    UNISWAP_V4_QUOTER, WETH,
};
use crate::dex::{DexPool, DexProtocol, Pool};
use crate::intent::solver::estimate_value_in_weth;
use crate::math::v2::{get_amount_out, UNI_V2_FEE_BPS};
use crate::rpc::abi::{
    IAerodromeCLQuoterV2, IAerodromeV2Pool, IUniswapV2Pair, IUniswapV3QuoterV2, IUniswapV4Quoter,
};
use crate::rpc::store::PoolStore;
use crate::strategy::graph::SwapHop;
use crate::strategy::optimizer::ArbOpportunity;

/// 单跳离线 vs 链上复核偏差（以同一真实输入 `current_amount` 独立比对，屏蔽上游跳误差传导）
#[derive(Debug, Clone)]
pub struct HopVerifyDiff {
    pub hop_idx: usize,
    pub protocol: DexProtocol,
    pub pool_address: Address,
    pub offline_out: U256,
    pub onchain_out: U256,
    /// `(onchain_out - offline_out) / offline_out` 折算 bps（负值表示离线高估）
    pub diff_bps: i64,
    pub ticks_crossed: u32,
}

/// 链上 QuoterV2 + 实时 Reserves 复核结果（免费 eth_call，包含真实跨 Tick 深度与逐跳偏差诊断）
#[derive(Debug, Clone)]
pub struct VerifiedQuote {
    pub expected_out: U256,
    pub gross_profit_wei: U256,
    pub net_profit_wei: U256,
    pub total_ticks_crossed: u32,
    /// 本次所有跳统一锁定的链上区块号（避免多跳跨块读取不一致状态）
    pub verified_block: u64,
    /// 逐跳离线 vs 链上独立误差明细
    pub hop_diffs: Vec<HopVerifyDiff>,
}

/// 计算单跳链上输出相对离线估算的 bps 偏差（负值 = 离线高估，正值 = 离线保守）
pub fn compute_diff_bps(offline_out: U256, onchain_out: U256) -> i64 {
    if offline_out.is_zero() {
        return if onchain_out.is_zero() { 0 } else { 10_000 };
    }
    let bps_scale = U512::from(10_000u64);
    let denom = U512::from(offline_out);
    if onchain_out >= offline_out {
        let delta = U512::from(onchain_out - offline_out);
        let q = (delta * bps_scale) / denom;
        i64::try_from(q).unwrap_or(i64::MAX)
    } else {
        let delta = U512::from(offline_out - onchain_out);
        let q = (delta * bps_scale) / denom;
        let mag = i64::try_from(q).unwrap_or(i64::MAX);
        -mag
    }
}

/// 将逐跳偏差明细格式化为紧凑可读日志字符串（例如 `h0:UniV3(-151bps,t=2) | h1:UniV3(+0bps,t=0)`）
pub fn format_hop_diffs(diffs: &[HopVerifyDiff]) -> String {
    if diffs.is_empty() {
        return "n/a".to_string();
    }
    diffs
        .iter()
        .map(|d| {
            format!(
                "h{}:{:?}({:+}bps,t={}@{:#x})",
                d.hop_idx, d.protocol, d.diff_bps, d.ticks_crossed, d.pool_address
            )
        })
        .collect::<Vec<_>>()
        .join(" | ")
}

/// 通用逐跳链上复核（锁定在同一区块号执行，可选同步计算逐跳离线偏差）
///
/// 若 `block_number` 为 `None`，则先查询当前链上最新块高并锁定在该块上执行所有跳。
pub async fn verify_hops_onchain_at_block_with_diffs<P: Provider>(
    provider: &P,
    store: Option<&PoolStore>,
    hops: &[SwapHop],
    amount_in: U256,
    block_number: Option<u64>,
) -> Result<(U256, u32, u64, Vec<HopVerifyDiff>)> {
    let locked_block = match block_number {
        Some(b) => b,
        None => provider.get_block_number().await?,
    };
    let block_id = BlockId::number(locked_block);

    let aero_quoter = IAerodromeCLQuoterV2::new(AERODROME_CL_QUOTER_V2, provider);
    let mut current_amount = amount_in;
    let mut total_ticks_crossed = 0u32;
    let mut hop_diffs = Vec::with_capacity(hops.len());

    for (hop_idx, hop) in hops.iter().enumerate() {
        if current_amount.is_zero() {
            break;
        }
        let offline_hop_out = store
            .and_then(|s| s.get(&hop.pool_address))
            .and_then(|p| p.quote_out(hop.token_in, current_amount).ok());

        let (onchain_hop_out, hop_ticks) = match hop.protocol {
            DexProtocol::UniswapV2 => {
                let pair = IUniswapV2Pair::new(hop.pool_address, provider);
                let reserves = pair.getReserves().block(block_id).call().await?;
                let (r_in, r_out) = if hop.zero_for_one {
                    (U256::from(reserves.reserve0), U256::from(reserves.reserve1))
                } else {
                    (U256::from(reserves.reserve1), U256::from(reserves.reserve0))
                };
                (
                    get_amount_out(current_amount, r_in, r_out, UNI_V2_FEE_BPS)?,
                    0u32,
                )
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
                (res.amountOut, res.initializedTicksCrossed)
            }
            DexProtocol::AerodromeV2 | DexProtocol::AerodromeStable => {
                let pool = IAerodromeV2Pool::new(hop.pool_address, provider);
                let out = pool
                    .getAmountOut(current_amount, hop.token_in)
                    .block(block_id)
                    .call()
                    .await?;
                (out, 0u32)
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
                (res.amountOut, res.initializedTicksCrossed)
            }
            DexProtocol::UniswapV4 => {
                let v4_key = store
                    .and_then(|s| s.get(&hop.pool_address))
                    .and_then(|p| match p {
                        DexPool::UniswapV3(v3) => v3.v4_key,
                        _ => None,
                    })
                    .ok_or_else(|| {
                        anyhow::anyhow!("missing V4PoolKey in store for {:?}", hop.pool_address)
                    })?;
                let exact_in = u128::try_from(current_amount)
                    .map_err(|_| anyhow::anyhow!("V4 quote amount exceeds uint128"))?;
                let v4_quoter = IUniswapV4Quoter::new(UNISWAP_V4_QUOTER, provider);
                let params = IUniswapV4Quoter::QuoteExactSingleParams {
                    poolKey: IUniswapV4Quoter::PoolKey {
                        currency0: v4_key.currency0,
                        currency1: v4_key.currency1,
                        fee: U24::from(v4_key.fee),
                        tickSpacing: I24::try_from(v4_key.tick_spacing)?,
                        hooks: v4_key.hooks,
                    },
                    zeroForOne: hop.zero_for_one,
                    exactAmount: exact_in,
                    hookData: Default::default(),
                };
                let res = v4_quoter
                    .quoteExactInputSingle(params)
                    .block(block_id)
                    .call()
                    .await?;
                (res.amountOut, 0u32)
            }
        };

        if let Some(off_out) = offline_hop_out {
            hop_diffs.push(HopVerifyDiff {
                hop_idx,
                protocol: hop.protocol,
                pool_address: hop.pool_address,
                offline_out: off_out,
                onchain_out: onchain_hop_out,
                diff_bps: compute_diff_bps(off_out, onchain_hop_out),
                ticks_crossed: hop_ticks,
            });
        }

        current_amount = onchain_hop_out;
        total_ticks_crossed = total_ticks_crossed.saturating_add(hop_ticks);
    }

    Ok((current_amount, total_ticks_crossed, locked_block, hop_diffs))
}

/// 通用逐跳链上复核（向后兼容入口）
pub async fn verify_hops_onchain_at_block<P: Provider>(
    provider: &P,
    hops: &[SwapHop],
    amount_in: U256,
    block_number: Option<u64>,
) -> Result<(U256, u32, u64)> {
    let (out, ticks, blk, _) =
        verify_hops_onchain_at_block_with_diffs(provider, None, hops, amount_in, block_number)
            .await?;
    Ok((out, ticks, blk))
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

/// 在指定区块（或当前最新块）上逐跳向 Base 链上核验套利闭环真实输出与逐跳偏差
///
/// 若传入了 `Some(block)` 但 HTTP 节点尚未同步到该块（常见于 WS 节点领先 HTTP 负载均衡节点），
/// 自动回退一次锁定当前最新块重试，避免偶发漏单。
pub async fn verify_opportunity_onchain_at_block<P: Provider>(
    provider: &P,
    store: Option<&PoolStore>,
    opp: &ArbOpportunity,
    block_number: Option<u64>,
) -> Result<VerifiedQuote> {
    let res = verify_hops_onchain_at_block_with_diffs(
        provider,
        store,
        &opp.hops,
        opp.amount_in,
        block_number,
    )
    .await;
    let (current_amount, total_ticks_crossed, verified_block, hop_diffs) = match res {
        Ok(ok) => ok,
        Err(e) if block_number.is_some() => {
            let msg = e.to_string().to_lowercase();
            if msg.contains("header not found")
                || msg.contains("block not found")
                || msg.contains("unknown block")
                || msg.contains("missing trie node")
            {
                verify_hops_onchain_at_block_with_diffs(
                    provider,
                    store,
                    &opp.hops,
                    opp.amount_in,
                    None,
                )
                .await?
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
        hop_diffs,
    })
}

/// 仅在触发 `[SHADOW HIT]` 时调用一次免费 `eth_call`，逐跳向 Base 链上核验套利闭环真实输出
pub async fn verify_opportunity_onchain<P: Provider>(
    provider: &P,
    opp: &ArbOpportunity,
) -> Result<VerifiedQuote> {
    verify_opportunity_onchain_at_block(provider, None, opp, None).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::address;

    #[test]
    fn test_compute_diff_bps_and_formatting() {
        assert_eq!(
            compute_diff_bps(U256::from(10_000u64), U256::from(9_849u64)),
            -151
        );
        assert_eq!(
            compute_diff_bps(U256::from(10_000u64), U256::from(10_025u64)),
            25
        );
        assert_eq!(
            compute_diff_bps(U256::from(10_000u64), U256::from(10_000u64)),
            0
        );

        let diffs = vec![
            HopVerifyDiff {
                hop_idx: 0,
                protocol: DexProtocol::UniswapV3,
                pool_address: address!("0000000000000000000000000000000000000001"),
                offline_out: U256::from(10_000u64),
                onchain_out: U256::from(9_849u64),
                diff_bps: -151,
                ticks_crossed: 2,
            },
            HopVerifyDiff {
                hop_idx: 1,
                protocol: DexProtocol::AerodromeV2,
                pool_address: address!("0000000000000000000000000000000000000002"),
                offline_out: U256::from(10_000u64),
                onchain_out: U256::from(10_000u64),
                diff_bps: 0,
                ticks_crossed: 0,
            },
        ];
        let s = format_hop_diffs(&diffs);
        assert!(s.contains("h0:UniswapV3(-151bps,t=2@"));
        assert!(s.contains("h1:AerodromeV2(+0bps,t=0@"));
    }
}
