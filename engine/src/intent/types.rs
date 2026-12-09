use alloy::primitives::{Address, Bytes, U256};
use alloy::sol;
use alloy::sol_types::SolValue;
use anyhow::{bail, Context, Result};
use serde::Deserialize;

use crate::math::v3::{mul_div, mul_div_rounding_up};

/// UniswapX PriorityFeeLib 精度基准：1 milli-bps = 1e-7（10_000_000 = 100%）
pub const MPS: u64 = 10_000_000;

sol! {
    struct OrderInfo {
        address reactor;
        address swapper;
        uint256 nonce;
        uint256 deadline;
        address additionalValidationContract;
        bytes additionalValidationData;
    }

    struct PriorityInput {
        address token;
        uint256 amount;
        uint256 mpsPerPriorityFeeWei;
    }

    struct PriorityOutput {
        address token;
        uint256 amount;
        uint256 mpsPerPriorityFeeWei;
        address recipient;
    }

    /// UniswapX PriorityOrder Cosigner 附带的起拍目标块数据
    struct PriorityCosignerData {
        uint256 auctionTargetBlock;
    }

    /// Base 链 UniswapX PriorityOrder 标准 ABI 编码结构
    struct PriorityOrder {
        OrderInfo info;
        address cosigner;
        uint256 auctionStartBlock;
        uint256 baselinePriorityFeeWei;
        PriorityInput input;
        PriorityOutput[] outputs;
        bytes cosignerData;
        bytes cosignature;
    }
}

/// UniswapX `/v2/orders` API 返回结构
#[derive(Debug, Deserialize)]
pub struct UniswapXOrdersResponse {
    #[serde(default)]
    pub orders: Vec<UniswapXApiOrder>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UniswapXApiOrder {
    pub order_hash: String,
    #[serde(default)]
    pub order_status: String,
    #[serde(default)]
    pub chain_id: u64,
    pub encoded_order: String,
    pub signature: String,
    #[serde(default)]
    pub order_type: Option<String>,
}

/// 单条输出项（支持 UniswapX 标准多输出，如用户主输出 + 25bps 前端手续费输出）
#[derive(Debug, Clone)]
pub struct DecodedIntentOutput {
    pub amount: U256,
    pub mps_per_priority_fee_wei: U256,
    pub recipient: Address,
}

/// 解码并校验后的同币种输出用户兑换意图（支持单输出及含前端费的多输出订单）
#[derive(Debug, Clone)]
pub struct DecodedIntentOrder {
    pub order_hash: String,
    pub reactor: Address,
    pub swapper: Address,
    pub deadline: u64,
    pub auction_start_block: u64,
    pub baseline_priority_fee_wei: u128,
    pub input_token: Address,
    pub input_amount: U256,
    pub input_mps_per_priority_fee_wei: U256,
    pub output_token: Address,
    pub outputs: Vec<DecodedIntentOutput>,
    pub encoded_order: Bytes,
    pub signature: Bytes,
}

impl DecodedIntentOrder {
    /// 从 UniswapX API 单条订单解码 `PriorityOrder`（支持单输出及同币种多输出，如含 25bps 前端费）
    pub fn from_api_order(api: &UniswapXApiOrder) -> Result<Self> {
        let encoded_bytes = parse_hex_bytes(&api.encoded_order)
            .with_context(|| format!("invalid encodedOrder hex for {}", api.order_hash))?;
        let sig_bytes = parse_hex_bytes(&api.signature)
            .with_context(|| format!("invalid signature hex for {}", api.order_hash))?;

        let decoded = PriorityOrder::abi_decode(&encoded_bytes)
            .with_context(|| format!("failed to ABI-decode PriorityOrder {}", api.order_hash))?;

        if decoded.outputs.is_empty() {
            bail!("empty outputs in PriorityOrder");
        }

        let output_token = decoded.outputs[0].token;
        let mut outputs = Vec::with_capacity(decoded.outputs.len());
        for out in &decoded.outputs {
            if out.token != output_token {
                bail!(
                    "unsupported heterogeneous multi-token outputs ({:?} vs {:?})",
                    output_token,
                    out.token
                );
            }
            outputs.push(DecodedIntentOutput {
                amount: out.amount,
                mps_per_priority_fee_wei: out.mpsPerPriorityFeeWei,
                recipient: out.recipient,
            });
        }

        let deadline = u64::try_from(decoded.info.deadline).unwrap_or(u64::MAX);
        let raw_start_block = u64::try_from(decoded.auctionStartBlock).unwrap_or(0);
        // PriorityOrderLib: 当 cosigner != address(0) 且 cosignerData 携带非零 auctionTargetBlock 时，
        // 链上真实起拍块由 cosignerData.auctionTargetBlock 生效（常见于用户签名时 auctionStartBlock = 0）
        let cosigner_target_block =
            if !decoded.cosigner.is_zero() && !decoded.cosignerData.is_empty() {
                PriorityCosignerData::abi_decode(&decoded.cosignerData)
                    .ok()
                    .and_then(|cd| u64::try_from(cd.auctionTargetBlock).ok())
                    .unwrap_or(0)
            } else {
                0
            };
        let auction_start_block = if cosigner_target_block > 0 {
            cosigner_target_block.max(raw_start_block)
        } else {
            raw_start_block
        };
        let baseline_priority_fee_wei =
            u128::try_from(decoded.baselinePriorityFeeWei).unwrap_or(0);

        Ok(Self {
            order_hash: api.order_hash.clone(),
            reactor: decoded.info.reactor,
            swapper: decoded.info.swapper,
            deadline,
            auction_start_block,
            baseline_priority_fee_wei,
            input_token: decoded.input.token,
            input_amount: decoded.input.amount,
            input_mps_per_priority_fee_wei: decoded.input.mpsPerPriorityFeeWei,
            output_token,
            outputs,
            encoded_order: encoded_bytes,
            signature: sig_bytes,
        })
    }

    /// 是否存在随 priorityFee 动态缩放价格的斜率参数
    pub fn has_priority_fee_scaling(&self) -> bool {
        !self.input_mps_per_priority_fee_wei.is_zero()
            || self
                .outputs
                .iter()
                .any(|o| !o.mps_per_priority_fee_wei.is_zero())
    }

    /// 根据出价的 `priority_fee_wei` 计算该意图单在链上实际生效的 `(输入量, 需支付的总最小输出量)`
    ///
    /// 遵循 UniswapX `PriorityFeeLib`:
    /// - 超出 `baseline_priority_fee_wei` 的部分 `excess` 会按 `mpsPerPriorityFeeWei` 改善用户价格：
    ///   - Exact-Out 单：`input_amount` 向下缩放（用户付更少）
    ///   - Exact-In 单：每个 `output.amount` 独立向上缩放后求和（含用户输出与前端手续费输出）
    pub fn effective_amounts(&self, priority_fee_wei: u128) -> Result<(U256, U256)> {
        let excess = U256::from(priority_fee_wei.saturating_sub(self.baseline_priority_fee_wei));
        let mps = U256::from(MPS);

        let eff_in = if !excess.is_zero() && !self.input_mps_per_priority_fee_wei.is_zero() {
            let scale_add = excess.saturating_mul(self.input_mps_per_priority_fee_wei);
            mul_div(self.input_amount, mps, mps.saturating_add(scale_add))?
        } else {
            self.input_amount
        };

        let mut total_eff_out = U256::ZERO;
        for out in &self.outputs {
            let scaled = if !excess.is_zero() && !out.mps_per_priority_fee_wei.is_zero() {
                let scale_add = excess.saturating_mul(out.mps_per_priority_fee_wei);
                mul_div_rounding_up(out.amount, mps.saturating_add(scale_add), mps)?
            } else {
                out.amount
            };
            total_eff_out = total_eff_out.saturating_add(scaled);
        }

        Ok((eff_in, total_eff_out))
    }
}

fn parse_hex_bytes(hex_str: &str) -> Result<Bytes> {
    let trimmed = hex_str.trim().strip_prefix("0x").unwrap_or(hex_str.trim());
    let raw = alloy::hex::decode(trimmed).context("hex decode failed")?;
    Ok(Bytes::from(raw))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::base_addresses::{UNISWAPX_PRIORITY_ORDER_REACTOR, USDC, WETH};
    use alloy::primitives::address;

    #[test]
    fn test_priority_order_abi_roundtrip_and_scaling() {
        let swapper = address!("1111111111111111111111111111111111111111");
        let order = PriorityOrder {
            info: OrderInfo {
                reactor: UNISWAPX_PRIORITY_ORDER_REACTOR,
                swapper,
                nonce: U256::from(42u64),
                deadline: U256::from(2_000_000_000u64),
                additionalValidationContract: Address::ZERO,
                additionalValidationData: Bytes::new(),
            },
            cosigner: Address::ZERO,
            auctionStartBlock: U256::from(66_000_000u64),
            baselinePriorityFeeWei: U256::from(1_000_000u64), // 0.001 gwei
            input: PriorityInput {
                token: WETH,
                amount: U256::from(1_000_000_000_000_000_000u128), // 1 WETH
                mpsPerPriorityFeeWei: U256::ZERO,
            },
            outputs: vec![PriorityOutput {
                token: USDC,
                amount: U256::from(3_000_000_000u128), // 3000 USDC
                mpsPerPriorityFeeWei: U256::from(10u64),
                recipient: swapper,
            }],
            cosignerData: Bytes::new(),
            cosignature: Bytes::new(),
        };

        let encoded = format!("0x{}", alloy::hex::encode(order.abi_encode()));
        let api_order = UniswapXApiOrder {
            order_hash: "0xabc123".to_string(),
            order_status: "open".to_string(),
            chain_id: 8453,
            encoded_order: encoded,
            signature: "0xdeadbeef".to_string(),
            order_type: Some("Priority".to_string()),
        };

        let decoded = DecodedIntentOrder::from_api_order(&api_order).unwrap();
        assert_eq!(decoded.input_token, WETH);
        assert_eq!(decoded.output_token, USDC);
        assert_eq!(decoded.deadline, 2_000_000_000);

        // 出价等于 baseline：不增加额外输出要求
        let (in_base, out_base) = decoded.effective_amounts(1_000_000).unwrap();
        assert_eq!(in_base, U256::from(1_000_000_000_000_000_000u128));
        assert_eq!(out_base, U256::from(3_000_000_000u128));

        // 超出 baseline 100_000 wei，mps = 10 => scale_add = 1_000_000 (即 +10%) => 3300 USDC
        let (_, out_high) = decoded.effective_amounts(1_100_000).unwrap();
        assert_eq!(out_high, U256::from(3_300_000_000u128));
    }

    #[test]
    fn test_priority_order_multi_output_interface_fee_decoding_and_scaling() {
        let swapper = address!("1111111111111111111111111111111111111111");
        let fee_collector = address!("2222222222222222222222222222222222222222");
        let order = PriorityOrder {
            info: OrderInfo {
                reactor: UNISWAPX_PRIORITY_ORDER_REACTOR,
                swapper,
                nonce: U256::from(43u64),
                deadline: U256::from(2_000_000_000u64),
                additionalValidationContract: Address::ZERO,
                additionalValidationData: Bytes::new(),
            },
            cosigner: Address::ZERO,
            auctionStartBlock: U256::from(66_000_000u64),
            baselinePriorityFeeWei: U256::from(1_000_000u64),
            input: PriorityInput {
                token: WETH,
                amount: U256::from(1_000_000_000_000_000_000u128),
                mpsPerPriorityFeeWei: U256::ZERO,
            },
            outputs: vec![
                PriorityOutput {
                    token: USDC,
                    amount: U256::from(3_000_000_000u128), // 用户主输出 3000 USDC
                    mpsPerPriorityFeeWei: U256::from(10u64),
                    recipient: swapper,
                },
                PriorityOutput {
                    token: USDC,
                    amount: U256::from(7_500_000u128), // 前端 25bps 费 7.5 USDC（不随 priority fee 缩放）
                    mpsPerPriorityFeeWei: U256::ZERO,
                    recipient: fee_collector,
                },
            ],
            cosignerData: Bytes::new(),
            cosignature: Bytes::new(),
        };

        let api_order = UniswapXApiOrder {
            order_hash: "0xmulti".to_string(),
            order_status: "open".to_string(),
            chain_id: 8453,
            encoded_order: format!("0x{}", alloy::hex::encode(order.abi_encode())),
            signature: "0xdeadbeef".to_string(),
            order_type: Some("Priority".to_string()),
        };

        let decoded = DecodedIntentOrder::from_api_order(&api_order).unwrap();
        assert_eq!(decoded.outputs.len(), 2);

        // baseline 时总输出 = 3000 + 7.5 = 3007.5 USDC
        let (_, out_base) = decoded.effective_amounts(1_000_000).unwrap();
        assert_eq!(out_base, U256::from(3_007_500_000u128));

        // +100_000 wei 时：用户部分 +10% (3300)，前端费不变 (7.5) => 3307.5 USDC
        let (_, out_high) = decoded.effective_amounts(1_100_000).unwrap();
        assert_eq!(out_high, U256::from(3_307_500_000u128));
    }

    #[test]
    fn test_priority_order_cosigner_data_overrides_auction_start_block() {
        let swapper = address!("1111111111111111111111111111111111111111");
        let cosigner = address!("3333333333333333333333333333333333333333");
        let cosigner_data = PriorityCosignerData {
            auctionTargetBlock: U256::from(28_500_123u64),
        }
        .abi_encode();

        let order = PriorityOrder {
            info: OrderInfo {
                reactor: UNISWAPX_PRIORITY_ORDER_REACTOR,
                swapper,
                nonce: U256::from(99u64),
                deadline: U256::from(2_000_000_000u64),
                additionalValidationContract: Address::ZERO,
                additionalValidationData: Bytes::new(),
            },
            cosigner,
            auctionStartBlock: U256::ZERO, // 用户签名为 0，由 cosignerData 指定真实起拍块
            baselinePriorityFeeWei: U256::from(1_000_000u64),
            input: PriorityInput {
                token: WETH,
                amount: U256::from(1_000_000_000_000_000_000u128),
                mpsPerPriorityFeeWei: U256::ZERO,
            },
            outputs: vec![PriorityOutput {
                token: USDC,
                amount: U256::from(3_000_000_000u128),
                mpsPerPriorityFeeWei: U256::from(10u64),
                recipient: swapper,
            }],
            cosignerData: Bytes::from(cosigner_data),
            cosignature: Bytes::from_static(&[0xaa, 0xbb]),
        };

        let api_order = UniswapXApiOrder {
            order_hash: "0xcosign".to_string(),
            order_status: "open".to_string(),
            chain_id: 8453,
            encoded_order: format!("0x{}", alloy::hex::encode(order.abi_encode())),
            signature: "0xdeadbeef".to_string(),
            order_type: Some("Priority".to_string()),
        };

        let decoded = DecodedIntentOrder::from_api_order(&api_order).unwrap();
        assert_eq!(decoded.auction_start_block, 28_500_123u64);
    }
}
