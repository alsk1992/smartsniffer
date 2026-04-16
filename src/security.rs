//! Pre-buy safety filter. Uses `/v1/token/security` for core checks and
//! `/v1/token/info` for developer-history heuristics.

use crate::config::Security;
use crate::types::{TokenInfo, TokenSecurity};

#[derive(Debug, Clone)]
pub enum Verdict {
    Pass,
    Reject { reason: String },
}

/// Run all the on-chain safety checks. Returns the first rejection reason found.
pub fn screen(
    sec: &TokenSecurity,
    info: Option<&TokenInfo>,
    chain: &str,
    cfg: &Security,
) -> Verdict {
    if sec.is_honeypot.eq_ignore_ascii_case("yes") {
        return reject("honeypot");
    }
    if sec.is_wash_trading {
        return reject("wash_trading");
    }
    if sec.rug_ratio > cfg.max_rug_ratio {
        return reject(format!(
            "rug_ratio {:.3} > {}",
            sec.rug_ratio, cfg.max_rug_ratio
        ));
    }
    if sec.top_10_holder_rate > cfg.max_top10_holder_rate {
        return reject(format!(
            "top10_holder_rate {:.3} > {}",
            sec.top_10_holder_rate, cfg.max_top10_holder_rate
        ));
    }
    if sec.bundler_rate > cfg.max_bundler_rate {
        return reject(format!(
            "bundler_rate {:.3} > {}",
            sec.bundler_rate, cfg.max_bundler_rate
        ));
    }
    if chain == "sol" && (sec.renounced_mint != 1 || sec.renounced_freeze_account != 1) {
        return reject("sol: mint or freeze authority not renounced");
    }

    if let Some(info) = info {
        if cfg.max_creator_open_count > 0
            && info.dev.creator_open_count > cfg.max_creator_open_count
        {
            return reject(format!(
                "creator has launched {} prior tokens (> {})",
                info.dev.creator_open_count, cfg.max_creator_open_count
            ));
        }
    }

    Verdict::Pass
}

/// `true` iff the developer has a prior all-time-high winner token (signals credibility).
pub fn dev_has_prior_winner(info: &TokenInfo) -> bool {
    info.dev
        .ath_token_info
        .as_ref()
        .map(|a| !a.ath_token.is_empty())
        .unwrap_or(false)
}

fn reject(reason: impl Into<String>) -> Verdict {
    Verdict::Reject {
        reason: reason.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{DevAthToken, DevInfo};

    fn cfg() -> Security {
        Security {
            max_rug_ratio: 0.3,
            max_top10_holder_rate: 0.8,
            max_bundler_rate: 0.4,
            max_creator_open_count: 50,
        }
    }

    fn good_sol() -> TokenSecurity {
        TokenSecurity {
            address: "MINT".into(),
            is_honeypot: "".into(),
            rug_ratio: 0.05,
            top_10_holder_rate: 0.25,
            bundler_rate: 0.10,
            is_wash_trading: false,
            renounced_mint: 1,
            renounced_freeze_account: 1,
        }
    }

    #[test]
    fn clean_token_passes() {
        assert!(matches!(
            screen(&good_sol(), None, "sol", &cfg()),
            Verdict::Pass
        ));
    }

    #[test]
    fn rejects_wash() {
        let mut t = good_sol();
        t.is_wash_trading = true;
        assert!(matches!(
            screen(&t, None, "sol", &cfg()),
            Verdict::Reject { .. }
        ));
    }

    #[test]
    fn rejects_high_rug_ratio() {
        let mut t = good_sol();
        t.rug_ratio = 0.5;
        assert!(matches!(
            screen(&t, None, "sol", &cfg()),
            Verdict::Reject { .. }
        ));
    }

    #[test]
    fn rejects_unrenounced_sol() {
        let mut t = good_sol();
        t.renounced_mint = 0;
        assert!(matches!(
            screen(&t, None, "sol", &cfg()),
            Verdict::Reject { .. }
        ));
    }

    #[test]
    fn evm_chain_skips_renounce_check() {
        let mut t = good_sol();
        t.renounced_mint = 0;
        t.renounced_freeze_account = 0;
        assert!(matches!(screen(&t, None, "bsc", &cfg()), Verdict::Pass));
    }

    #[test]
    fn rejects_serial_launcher() {
        let info = TokenInfo {
            dev: DevInfo {
                creator_open_count: 75,
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(matches!(
            screen(&good_sol(), Some(&info), "sol", &cfg()),
            Verdict::Reject { .. }
        ));
    }

    #[test]
    fn prior_winner_detected() {
        let info = TokenInfo {
            dev: DevInfo {
                ath_token_info: Some(DevAthToken {
                    ath_token: "PRIOR".into(),
                    ath_mc: "1000000".into(),
                    symbol: "WIN".into(),
                }),
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(dev_has_prior_winner(&info));
    }
}
