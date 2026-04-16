# SmartSniffer

[![CI](https://github.com/alsk1992/smartsniffer/actions/workflows/ci.yml/badge.svg)](https://github.com/alsk1992/smartsniffer/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-green.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/rust-1.75%2B-orange.svg)](https://www.rust-lang.org)
[![Tests](https://img.shields.io/badge/tests-17%2F17-brightgreen.svg)](#testing)
[![GMGN](https://img.shields.io/badge/built%20on-GMGN%20OpenAPI-purple.svg)](https://github.com/GMGNAI/gmgn-skills)

> **GMGN smart-money copy-trader, in async Rust.**
> Polls the `/v1/user/smartmoney` + `/v1/user/kol` feeds, detects weighted cluster entries, runs pre-buy security screens, executes with server-side TP/SL ladders, and emits exit advisories when smart money rotates out.

Multi-chain (Solana · BSC · Base). Dry-run by default. Ships with a backtester, an offline demo mode, a Prometheus exporter, and a static GitHub Pages [signal viewer](https://alsk1992.github.io/smartsniffer/).

Built for the [GMGN Open-Source Case Collection · Season 1](https://github.com/GMGNAI/gmgn-skills).

---

## 60-second demo (no API key, no network)

```bash
cargo build --release
./target/release/smartsniffer --config config.toml.example demo \
  --signals /tmp/demo.jsonl --db /tmp/demo.db
```

```
INFO demo mode — generating synthetic cluster against a clean token
INFO buy signals produced count=1
INFO demo signal fired (dry) → wrote JSONL record tier="Very Strong" score=15.98 size=20000000
INFO demo complete path=/tmp/demo.jsonl
```

```jsonc
// /tmp/demo.jsonl — the full pipeline, no network required
{
  "ts": "2026-04-16T15:17:29.667088Z",
  "chain": "sol", "mode": "dry",
  "mint": "DEMOMINT", "symbol": "PEPECAT", "launchpad": "Pump.fun",
  "score": 15.98, "distinct_wallets": 5, "multiplier": 2.0, "amount_smallest": 20000000,
  "wallets": ["wC","wA","wB","wD","kol-alpha"],
  "tier": "Very Strong", "kol_joined": true
}
```

A canned output is checked in at [`examples/demo-signals.jsonl`](examples/demo-signals.jsonl).

---

## Why copy smart money?

The GMGN docs themselves lay out the signal hierarchy:

| Tier | Criteria |
|------|----------|
| Weak | 1 KOL buys |
| Medium | 2–3 smart money buys same direction, OR 1 smart money full open |
| Strong | ≥ 3 smart money wallets same direction within the window |
| Very Strong | Strong + KOL joining |

SmartSniffer implements that exact taxonomy end-to-end, **adds** per-wallet EMA weighting and KOL overlay on top, then hands execution off to GMGN's server-side condition orders so you don't have to poll prices.

---

## Pipeline

```
                   ┌───────────────────────────┐  ┌───────────────────────────┐
                   │ /v1/user/smartmoney (10s) │  │ /v1/user/kol (parallel)   │
                   └────────────┬──────────────┘  └─────────────┬─────────────┘
                                └──────────┬───────────────────┘
                                           ▼
                              rolling window (5 min, tx-hash dedup)
                                           │
                   group by mint, per-wallet best score (no spam inflation)
                                           │
        base=2 + clamp(price_change-1,0,1) ×  src_weight  ×  wallet_EMA_weight
                                           │
                  ≥ min_wallets  AND  Σscore ≥ min_score
                                           │
                                           ▼
        /v1/token/security  ─╮           ╭── /v1/token/info (liquidity + dev)
           reject:           │           │      • prior-ATH winner → size bonus
           honeypot, wash,   │           │      • serial launcher → reject
           rug, top-10,      │           │      • pool liquidity → cap buy
           bundler, non-     │           │
           renounced (sol)   │           │
                             ▼           ▼
                       classify tier (Weak/Medium/Strong/Very Strong)
                                           │
                                           ▼
           /v1/trade/swap  +  condition_orders:
              TP1 +80%  sell 50%
              TP2 +200% sell rest   (hold_amount mode)
              SL  -40%  sell 100%
                                           │
                                           ▼
                   signals.jsonl  +  SQLite  +  Telegram
                                           │
                                           ▼
     exit cluster: if ≥ N smart-money wallets close same mint → advisory alert
```

Every fired signal, every rejection, and every exit advisory is appended to `signals.jsonl` — a transparent, reproducible track record.

---

## Install

```bash
# 1. Install GMGN CLI
npm install -g gmgn-cli

# 2. Generate Ed25519 keypair + show public key
openssl genpkey -algorithm ed25519 -out /tmp/gmgn_private.pem 2>/dev/null && \
  openssl pkey -in /tmp/gmgn_private.pem -pubout 2>/dev/null
# paste the public key at https://gmgn.ai/ai and get your API key

# 3. Configure GMGN credentials
mkdir -p ~/.config/gmgn
echo 'GMGN_API_KEY=<your_key>' > ~/.config/gmgn/.env
echo "GMGN_PRIVATE_KEY=\"$(cat /tmp/gmgn_private.pem)\"" >> ~/.config/gmgn/.env
chmod 600 ~/.config/gmgn/.env

# 4. Clone + build SmartSniffer
git clone https://github.com/alsk1992/smartsniffer
cd smartsniffer
cargo build --release

# 5. Configure
cp config.toml.example config.toml
# edit thresholds / wallet / TP-SL ladder to taste

# 6. Run (dry-run by default — no transactions submitted)
./target/release/smartsniffer run
```

> **IPv6 note**: `gmgn-cli` does not support IPv6. If you see 401/403 errors,
> disable IPv6 on the outbound interface.

---

## Subcommands

```bash
smartsniffer run                    # live polling loop (default)
smartsniffer backtest               # replay signals.jsonl against /v1/market/token_kline
smartsniffer demo                   # fully offline synthetic pipeline demo
```

### `run` — live mode

```bash
./target/release/smartsniffer            # dry-run (config default)
./target/release/smartsniffer --live     # real swaps (requires --from wallet + GMGN_PRIVATE_KEY)
./target/release/smartsniffer --dry-run  # force dry-run even if config says live
./target/release/smartsniffer --chain bsc
```

### `backtest` — realised P&L

Takes your existing `signals.jsonl`, fetches 1-minute kline for every fired signal from entry → entry+1h, and emits per-signal returns (5m/15m/30m/1h + max 1h peak) plus per-tier aggregates.

```bash
./target/release/smartsniffer backtest \
  --signals signals.jsonl \
  --report backtest.md \
  --report-json backtest.json
```

Sample output (`backtest.md`):

```markdown
## Aggregate
| n | avg 5m | avg 15m | avg 30m | avg 1h | avg max 1h | ≥1.5× | ≥2× |
|---|--------|---------|---------|--------|------------|-------|------|
| 42 | 1.08× | 1.24× | 1.33× | 1.19× | 1.78× | 31.0% | 14.3% |

## By Tier
### Very Strong  (n=9,  avg max 1h = 2.41×,  ≥2× hit rate 55%)
### Strong       (n=14, avg max 1h = 1.92×,  ≥2× hit rate 21%)
### Medium       (n=19, avg max 1h = 1.41×,  ≥2× hit rate 5%)
```

### `demo` — no network, no API key

Seeds a synthetic cluster (4 smart wallets + 1 KOL opening the same mint) through the full pipeline and writes a JSONL record. Perfect for reviewers who want to see end-to-end output without installing `gmgn-cli`.

```bash
./target/release/smartsniffer demo --signals demo_signals.jsonl --db demo.db
cat demo_signals.jsonl
```

---

## Docker

```bash
# docker-compose with gmgn-cli preinstalled, credentials mounted
mkdir -p gmgn-creds data && cp ~/.config/gmgn/.env gmgn-creds/.env
docker compose up -d
docker compose logs -f
curl localhost:9898/metrics
```

See [`compose.yaml`](compose.yaml).

---

## Configuration

Everything tunable lives in `config.toml`. Key sections:

| Section | Key | What it does |
|---------|-----|--------------|
| `[runtime]` | `chain` | `sol` / `bsc` / `base` |
| `[runtime]` | `poll_interval_secs` | How often to poll each feed (default 10) |
| `[runtime]` | `window_secs` | Cluster window (default 300 = 5 min) |
| `[runtime]` | `enable_kol_overlay` | Poll `/v1/user/kol` in parallel with smart money |
| `[runtime]` | `enable_exit_alerts` | Emit advisory when N smart wallets close |
| `[cluster]` | `min_wallets` | Distinct wallets required |
| `[cluster]` | `min_score` | Weighted score threshold |
| `[cluster]` | `kol_bonus` | KOL score multiplier vs smart money |
| `[cluster]` | `wallet_weight_min/max` | EMA-based per-wallet weighting clamp |
| `[cluster]` | `exit_min_wallets` | Exit advisory threshold |
| `[security]` | `max_rug_ratio` / `max_top10_holder_rate` / `max_bundler_rate` | Standard safety gates |
| `[security]` | `max_creator_open_count` | Serial-launcher reject |
| `[trade]` | `base_amount` | Buy size in smallest unit |
| `[trade]` | `size_multipliers` | Score buckets → size scaler |
| `[trade]` | `max_liquidity_impact` | Cap buy at % of pool USD depth |
| `[trade]` | `dev_winner_bonus` | Size multiplier when dev has prior ATH winner |
| `[trade.condition_orders]` | `tp1_pct` / `tp2_pct` / `sl_pct` | TP/SL ladder |
| `[logging]` | `telegram_bot_token` / `telegram_chat_id` | Optional alerts |
| `[metrics]` | `port` | Prometheus exporter port (0 disables) |

See [`config.toml.example`](config.toml.example) for the full annotated template.

---

## The signal log

`signals.jsonl` is append-only, one JSON object per line. Fields:

```json
{
  "ts": "2026-04-16T18:21:33Z",
  "chain": "sol",
  "mode": "live",
  "mint": "7Xc...",
  "symbol": "PEPECAT",
  "launchpad": "Pump.fun",
  "score": 9.2,
  "distinct_wallets": 4,
  "multiplier": 1.5,
  "amount_smallest": 15000000,
  "wallets": ["wA","wB","wC","wD"],
  "tier": "Very Strong",
  "kol_joined": true,
  "liquidity_capped": false,
  "dev_bonus": true,
  "order_id": "...",
  "tx_hash": "..."
}
```

`mode` is one of `dry`, `live`, `reject` (with `reject_reason`), or `exit_alert`. Commit `signals.jsonl` to your fork to prove your track record — no cherry-picking, no private backtests.

Analyse it with one-liners:

```bash
# Reject reason histogram
jq -r 'select(.mode == "reject") | .reject_reason' signals.jsonl | sort | uniq -c | sort -rn

# Tier distribution
jq -r 'select(.mode == "live" or .mode == "dry") | .tier' signals.jsonl | sort | uniq -c

# Average score by tier
jq -s 'group_by(.tier) | map({tier: .[0].tier, n: length, avg: (map(.score) | add / length)})' signals.jsonl
```

Or paste the raw GitHub URL of any published `signals.jsonl` into the [signal viewer](https://alsk1992.github.io/smartsniffer).

---

## Observability

SmartSniffer ships a built-in Prometheus exporter on `[metrics].port`:

```
smartsniffer_polls_total
smartsniffer_trades_seen_total
smartsniffer_kol_trades_total
smartsniffer_buy_signals_total
smartsniffer_exit_signals_total
smartsniffer_security_rejects_total
smartsniffer_orders_submitted_total
smartsniffer_orders_failed_total
smartsniffer_last_poll_unix_seconds
smartsniffer_tracked_wallets
```

Drop them into Grafana, alert on `rate(smartsniffer_orders_failed_total[5m]) > 0` or `time() - smartsniffer_last_poll_unix_seconds > 60`.

Graceful shutdown on SIGINT/SIGTERM — Docker `stop` cleanly drains in-flight work.

---

## Rate-limit respect

SmartSniffer uses six GMGN routes. Leaky bucket = rate 10, capacity 10.

| Route | Weight | Default call rate |
|-------|--------|-------------------|
| `GET /v1/user/smartmoney` | 1 | 1× per `poll_interval_secs` (10s) |
| `GET /v1/user/kol` | 1 | 1× per `poll_interval_secs` when overlay on |
| `GET /v1/token/security` | 1 | Once per qualifying signal |
| `GET /v1/token/info` | 1 | Once per qualifying signal (parallel with security) |
| `GET /v1/market/token_kline` | 2 | Backtest only, 250ms-paced |
| `POST /v1/trade/swap` | 5 | Once per qualifying signal, live only |

---

## Architecture

```
src/
├── main.rs       # CLI dispatch (run / backtest / demo), event loop, graceful shutdown
├── config.rs     # TOML loader + size bucket resolution
├── scanner.rs    # smart money + KOL polling cadence
├── cluster.rs    # rolling-window cluster detection, tier classification, exit signals
├── security.rs   # pre-buy safety filter (honeypot/wash/rug/dev-history)
├── trader.rs     # liquidity-aware sizing + TP/SL ladder + swap executor
├── logger.rs     # SQLite (cooldowns + wallet EMA) + JSONL + Telegram
├── backtest.rs   # replay signals.jsonl against /v1/market/token_kline
├── demo.rs       # offline synthetic pipeline demo
├── metrics.rs    # dependency-free Prometheus exporter
├── gmgn.rs       # thin `gmgn-cli` subprocess wrapper
└── types.rs      # GMGN response structs (serde)

docs/
└── index.html    # static GitHub Pages signal viewer (no backend)
```

No direct HTTP calls to GMGN — we shell out to `gmgn-cli` as the docs prescribe, so the private key never leaves your machine and auth signing is handled by the official client.

---

## Testing

```bash
cargo test --release         # 17 unit tests
cargo clippy --release -- -D warnings
cargo build --release
```

Tests cover cluster scoring, tier classification, KOL upgrade path, exit-cluster detection, window eviction, security screen (all reject paths + SOL renounce rules), liquidity cap, dev-bonus sizing.

---

## Safety

- `dry_run = true` by default — the pipeline runs end-to-end but never submits a swap.
- `--live` is required to arm real trading; the binary aborts on startup if `[trade].wallet` is empty.
- Every buy ships with a TP/SL ladder in the same RPC call — no orphaned positions if the bot dies.
- Anti-MEV is hardcoded on.
- All mutations to `signals.jsonl` are append-only; SQLite holds cooldown state so duplicate fires are impossible.

---

## Acknowledgments

- [GMGN](https://gmgn.ai) for the OpenAPI + `gmgn-cli` reference client
- [@shanesimpson13](https://github.com/shanesimpson13/scg-alpha-case-study) whose SCG Alpha case study kicked off the Season 1 event

## License

[MIT](LICENSE).

## Disclaimer

This software is for research and educational purposes. **Not financial advice.** Crypto trading involves substantial risk of loss. The author and contributors accept no liability for any losses incurred through use of this code. Run dry-run first, audit the source, publish your signal log, and size responsibly.
