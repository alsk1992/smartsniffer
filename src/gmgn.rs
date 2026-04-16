//! Thin wrapper around the `gmgn-cli` binary.
//!
//! GMGN's docs explicitly say to shell out to the CLI rather than calling the
//! HTTP API directly — the CLI handles Ed25519 signature signing locally and
//! never exposes the private key. We respect that and just parse its `--raw`
//! JSON output.

use std::process::Stdio;

use anyhow::{anyhow, Context, Result};
use serde::de::DeserializeOwned;
use tokio::process::Command;
use tracing::{debug, warn};

use crate::types::{
    CliEnvelope, ConditionOrder, KlineCandle, KlinePage, OrderResponse, SmartMoneyPage,
    SmartMoneyTrade, TokenInfo, TokenSecurity,
};

/// Name of the binary on PATH. Override with `SMARTSNIFFER_GMGN_CLI` if needed.
fn cli_bin() -> String {
    std::env::var("SMARTSNIFFER_GMGN_CLI").unwrap_or_else(|_| "gmgn-cli".to_string())
}

async fn run_cli(args: &[&str]) -> Result<String> {
    debug!(?args, "running gmgn-cli");
    let output = Command::new(cli_bin())
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await
        .with_context(|| format!("failed to spawn gmgn-cli {:?}", args))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        return Err(anyhow!(
            "gmgn-cli {:?} exited {}: {}",
            args,
            output.status,
            stderr.trim()
        ));
    }

    let stdout = String::from_utf8(output.stdout).context("gmgn-cli stdout was not valid UTF-8")?;
    Ok(stdout)
}

/// Run a gmgn-cli sub-command and parse its JSON envelope.
async fn run_json<T: DeserializeOwned>(args: &[&str]) -> Result<T> {
    let stdout = run_cli(args).await?;
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return Err(anyhow!("gmgn-cli {:?} returned empty stdout", args));
    }
    let env: CliEnvelope<T> = serde_json::from_str(trimmed).with_context(|| {
        format!(
            "failed to parse gmgn-cli {:?} JSON (first 400 chars): {}",
            args,
            &trimmed.chars().take(400).collect::<String>()
        )
    })?;
    if let Some(code) = env.code {
        if code != 0 {
            warn!(code, msg = ?env.msg, "gmgn-cli non-zero response code");
        }
    }
    Ok(env.data)
}

/// Fetch the most recent smart-money trades.
pub async fn fetch_smart_money(chain: &str, limit: u32) -> Result<Vec<SmartMoneyTrade>> {
    let limit_s = limit.to_string();
    let args = [
        "track",
        "smartmoney",
        "--chain",
        chain,
        "--limit",
        &limit_s,
        "--raw",
    ];
    let page: SmartMoneyPage = run_json(&args).await?;
    Ok(page.list)
}

/// Fetch the most recent KOL trades.
pub async fn fetch_kol(chain: &str, limit: u32) -> Result<Vec<SmartMoneyTrade>> {
    let limit_s = limit.to_string();
    let args = [
        "track", "kol", "--chain", chain, "--limit", &limit_s, "--raw",
    ];
    let page: SmartMoneyPage = run_json(&args).await?;
    Ok(page.list)
}

/// Fetch token security data for a single mint.
pub async fn fetch_security(chain: &str, address: &str) -> Result<TokenSecurity> {
    let args = [
        "token",
        "security",
        "--chain",
        chain,
        "--address",
        address,
        "--raw",
    ];
    run_json(&args).await
}

/// Fetch token info (price, liquidity, dev, pool).
pub async fn fetch_token_info(chain: &str, address: &str) -> Result<TokenInfo> {
    let args = [
        "token",
        "info",
        "--chain",
        chain,
        "--address",
        address,
        "--raw",
    ];
    run_json(&args).await
}

/// Fetch kline candles for a mint over `[from, to]` at `resolution`.
pub async fn fetch_kline(
    chain: &str,
    address: &str,
    resolution: &str,
    from: i64,
    to: i64,
) -> Result<Vec<KlineCandle>> {
    let from_s = from.to_string();
    let to_s = to.to_string();
    let args = [
        "market",
        "kline",
        "--chain",
        chain,
        "--address",
        address,
        "--resolution",
        resolution,
        "--from",
        &from_s,
        "--to",
        &to_s,
        "--raw",
    ];
    let page: KlinePage = run_json(&args).await?;
    Ok(page.list)
}

/// Submit a buy swap with a condition-order ladder.
#[allow(clippy::too_many_arguments)]
pub async fn submit_buy(
    chain: &str,
    wallet: &str,
    input_token: &str,
    output_token: &str,
    amount_smallest: u64,
    slippage: f64,
    condition_orders: &[ConditionOrder],
    priority_fee_sol: f64,
    tip_fee_sol: f64,
) -> Result<OrderResponse> {
    let amount = amount_smallest.to_string();
    let slippage_s = format!("{:.4}", slippage);
    let conditions =
        serde_json::to_string(condition_orders).context("failed to serialise condition orders")?;
    let priority_fee = format!("{:.8}", priority_fee_sol);
    let tip_fee = format!("{:.8}", tip_fee_sol);

    let mut args: Vec<&str> = vec![
        "swap",
        "--chain",
        chain,
        "--from",
        wallet,
        "--input-token",
        input_token,
        "--output-token",
        output_token,
        "--amount",
        &amount,
        "--slippage",
        &slippage_s,
        "--anti-mev",
        "--sell-ratio-type",
        "hold_amount",
        "--condition-orders",
        &conditions,
        "--raw",
    ];

    if chain == "sol" {
        args.extend_from_slice(&["--priority-fee", &priority_fee, "--tip-fee", &tip_fee]);
    }

    run_json(&args).await
}

/// Poll an order's status.
#[allow(dead_code)]
pub async fn get_order(chain: &str, order_id: &str) -> Result<OrderResponse> {
    let args = [
        "order",
        "get",
        "--chain",
        chain,
        "--order-id",
        order_id,
        "--raw",
    ];
    run_json(&args).await
}

/// Probe whether `gmgn-cli` is installed.
pub async fn probe() -> Result<()> {
    let bin = cli_bin();
    match Command::new(&bin)
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
    {
        Ok(s) if s.success() => Ok(()),
        Ok(s) => Err(anyhow!("`{}` exited {}", bin, s)),
        Err(e) => Err(anyhow!(
            "`{}` not found on PATH ({}). Install with `npm install -g gmgn-cli`.",
            bin,
            e
        )),
    }
}
