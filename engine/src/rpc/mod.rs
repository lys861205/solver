pub mod abi;
pub mod flashblocks;
pub mod loader;
pub mod store;
pub mod subscriber;
pub mod verifier;

use std::net::{IpAddr, Ipv4Addr};
use std::time::Duration;

use alloy::rpc::client::RpcClient;
use alloy::transports::http::Http;
use anyhow::{Context, Result};

/// 脱敏 RPC URL 中的路径密钥或查询参数（防止 Alchemy/QuickNode API Key 明文落盘日志）
pub fn redact_rpc_url(url: &str) -> String {
    let trimmed = url.trim();
    let Some(scheme_end) = trimmed.find("://") else {
        return trimmed.to_string();
    };
    let rest = &trimmed[scheme_end + 3..];
    let host_end = rest.find(['/', '?']).unwrap_or(rest.len());
    let base = &trimmed[..scheme_end + 3 + host_end];
    if host_end < rest.len() {
        format!("{}/***", base)
    } else {
        base.to_string()
    }
}

/// 构造兼容 macOS TUN/代理环境的 HTTP RPC Client：
/// - 强制 TLS 1.2，避免 rustls 0.23 后量子大包 ClientHello 分片导致代理/SNI 嗅探断连
/// - 强制 IPv4，避开 macOS TUN/Fake-IP 下的 IPv6 黑洞
/// - 默认禁用系统代理（兼容 TUN 透明代理），如需显式代理可设置 `RPC_PROXY`
pub fn build_http_rpc_client(rpc_url: &str) -> Result<RpcClient> {
    let url = rpc_url.parse().context("invalid HTTP RPC URL")?;
    let timeout_secs = std::env::var("HTTP_RPC_TIMEOUT_SECS")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(30)
        .clamp(5, 120);
    let mut builder = reqwest::Client::builder()
        .http1_only()
        .tcp_nodelay(true)
        .pool_max_idle_per_host(16)
        .pool_idle_timeout(Duration::from_secs(90))
        .tls_version_max(reqwest::tls::Version::TLS_1_2)
        .local_address(IpAddr::V4(Ipv4Addr::UNSPECIFIED))
        .timeout(Duration::from_secs(timeout_secs));

    if let Ok(proxy_url) = std::env::var("RPC_PROXY") {
        let trimmed = proxy_url.trim();
        if !trimmed.is_empty() {
            builder = builder
                .proxy(reqwest::Proxy::all(trimmed).context("invalid RPC_PROXY url")?);
        } else {
            builder = builder.no_proxy();
        }
    } else {
        builder = builder.no_proxy();
    }

    let client = builder
        .build()
        .context("failed to build HTTP RPC reqwest client")?;
    let transport = Http::with_client(client, url);
    Ok(RpcClient::new(transport, false))
}
