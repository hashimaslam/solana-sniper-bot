# Solana Sniper Bot

High-performance token sniping bot for Solana, specializing in pump.fun pool detection and instant execution.

## Architecture

```
┌─────────────────────────────────────────────────────────────────────────────┐
│                              Solana Sniper Bot                               │
├─────────────────────────────────────────────────────────────────────────────┤
│                                                                              │
│  ┌──────────────┐    ┌──────────────┐    ┌──────────────┐    ┌───────────┐ │
│  │   Listener   │───▶│   Decoder    │───▶│   Analyzer   │───▶│  Executor │ │
│  │  (Geyser/RPC)│    │ (SPL/Pump)   │    │  (Strategy)  │    │  (Snipe)  │ │
│  └──────────────┘    └──────────────┘    └──────────────┘    └───────────┘ │
│         │                   │                   │                   │       │
│         ▼                   ▼                   ▼                   ▼       │
│  ┌─────────────────────────────────────────────────────────────────────┐   │
│  │                         Shared State (DashMap)                       │   │
│  └─────────────────────────────────────────────────────────────────────┘   │
│                                      │                                       │
│                                      ▼                                       │
│  ┌─────────────────────────────────────────────────────────────────────┐   │
│  │                    Configuration & Wallet Manager                    │   │
│  └─────────────────────────────────────────────────────────────────────┘   │
│                                                                              │
└─────────────────────────────────────────────────────────────────────────────┘
```

## Components

| Crate | Purpose |
|-------|---------|
| `sniper-core` | Shared types, configuration, error handling |
| `sniper-listener` | Geyser gRPC / RPC WebSocket transaction streaming |
| `sniper-decoder` | SPL Token & pump.fun instruction parsing |
| `sniper-analyzer` | Strategy engine, pool scoring, buy decision |
| `sniper-executor` | Transaction building, signing, submission (RPC / Jito bundles) |
| `sniper-position` | Position tracking and auto-sell (TP / SL / trailing / timeout) |
| `sniper-cli` | CLI interface and orchestration |

## Features

- **Low latency detection**: Yellowstone Geyser gRPC stream with full transactions, so decoding needs no extra RPC round-trip (falls back to RPC `logsSubscribe`)
- **Pump.fun native**: Decodes bonding curve creation, buy, and sell, including v0 transactions with address lookup tables
- **Curve-accurate pricing**: Buy and sell sizes are quoted from live bonding curve reserves
- **Jito bundles**: Tip to a random Jito tip account; optionally race a normal RPC send
- **Auto-sell**: Take-profit, stop-loss, trailing stop, and max hold time, measured on what the position would actually sell for, on the bonding curve or, after migration, on PumpSwap
- **Configurable strategies**: Token age, liquidity thresholds, creator analysis

## Quick Start

```bash
# Build
cargo build --release

# Configure
cp config.example.toml config.toml
# Edit config.toml with your RPC, wallet, and strategy settings

# Run
./target/release/sniper validate     # check config, shows listener/sender/auto-sell
./target/release/sniper listen -d 60 # detect pools only
./target/release/sniper positions    # show saved positions
./target/release/sniper run --dry-run
./target/release/sniper run
```

Building compiles the Geyser protobufs with a vendored `protoc`, so you don't need `protoc` installed.

## Configuration

See `config.example.toml` for all options. Key settings:

- `rpc.endpoint`: Solana RPC URL (mainnet-beta)
- `geyser.endpoint`: Geyser gRPC endpoint (optional, faster)
- `wallet.keypair_path`: Path to wallet keypair JSON
- `strategy.max_buy_sol`: Maximum SOL per snipe
- `strategy.min_liquidity_sol`: Minimum pool liquidity to trigger
- `execution.jito_enabled` / `jito_tip_lamports`: Send buys and sells as Jito bundles
- `position.take_profit_pct` / `stop_loss_pct` / `trailing_stop_pct` / `max_hold_secs`: Auto-sell rules

### Auto-sell

Every tick (`position.poll_interval_ms`), each open position is re-priced as *what selling the whole bag into the curve returns right now*, so fees and price impact are already counted. Rules are checked in this order:

1. **Stop-loss**: value ≤ cost × (1 − `stop_loss_pct`/100)
2. **Trailing stop**: once the position has been in profit, value falls `trailing_stop_pct`% from its peak
3. **Take-profit**: value ≥ cost × (1 + `take_profit_pct`/100)
4. **Timeout**: held for `max_hold_secs`

Failed sells are retried up to `max_sell_retries` times. Open positions are **not** sold on shutdown.

**After migration:** when a bonding curve completes, the position is held until its PumpSwap pool exists, then managed there with the same rules. It's priced from the pool's reserves and fee tier and sold with PumpSwap `sell_v2`.

### Restarts

Positions are saved to `position.state_file` (default `positions.json`) on every change, written atomically. On startup, each saved position is checked against the wallet's on-chain token balance before it's resumed:

| On-chain balance | Action |
|---|---|
| > 0 | Resume with the real balance (handles partial sells done by hand) |
| 0 | Treat as closed and drop it, so it's never sold twice |
| unreadable | Resume with the saved amount and log a warning |

Hold time and the trailing-stop peak carry over. A position that was mid-sell when the bot stopped goes back to open; the balance check catches a sell that landed. Positions marked failed are kept but never traded automatically.

`sniper positions` prints the state file without touching the network.

## Paper trading on mainnet

```bash
sniper -c config.toml paper -d 600 --sim-wallet <ANY_SOL_FUNDED_ADDRESS> --report paper.json
```

Runs the real pipeline on live launches: listener, decoder, strategy, and position rules. Nothing is signed or sent, and no keypair is needed.

- **Buys:** the exact live-bot transaction, run through mainnet `simulateTransaction` as `--sim-wallet` (it only has to hold SOL). The fill is what the simulation delivered, so fees, slippage limits and the block 0 tax are all real.
- **Sells:** filled at the exit quote when a rule fires. Our own simulated buy is applied to the live curve first, because it never landed on-chain.
- **Report:** detection → approval → fill funnel, entry lag and price vs launch, exits by reason, realized/unrealized P&L and network fees. `--report` saves every fill as JSON.

Not modelled: Jito tips, token-account rent, and the price impact of our own sells on other traders.

## Listener choice: RPC vs Geyser

Measured against public mainnet RPC (`sniper listen`), 2026-12-12:

| | RPC WebSocket (`logsSubscribe`) |
|---|---|
| Launches detected | 25–47 per minute, all verified on-chain |
| Detection lag after the create lands | median 4–19 slots (≈2–8 s), p90 19–30, max 48–209 |
| Connection | the public endpoint closes the socket every ~20–60 s; the bot reconnects in 250 ms |

So the RPC listener is fine for **testing and watching**, but it **can't snipe**: the creation slot (and the block 0 tax window) is long gone by the time a launch is seen. For live sniping configure `[geyser]`, which streams the full transaction with no fetch. `sniper listen` prints the lag distribution and warns when the median is a slot or more.

## Checking against mainnet (read-only)

```bash
# Simulate a buy and sell of <MINT> as <WALLET>; nothing is signed or sent.
# FEE_PAYER (optional) is any SOL-funded address, so WALLET can be a holder with no SOL.
cargo run -p sniper-executor --example simulate_mainnet -- <MINT> <WALLET> [FEE_PAYER] [RPC_URL]
```

A correct account layout gets past Anchor's account validation; a wrong one fails with an account error such as 2006 (ConstraintSeeds) or 3012 (AccountNotInitialized).

## Safety

⚠️ **This is experimental software for educational purposes.**

- Never use with funds you cannot afford to lose
- Always test on devnet first
- Sniping carries high risk of rug pulls and failed trades
- Trades use pump.fun's v3 instructions (`buy_exact_quote_in_v3`, `sell_v3`), checked against the official IDL and a real mainnet `sell_v3`, and simulated on mainnet (see below). Only SOL-paired, non-cashback coins are traded; others are skipped
- Bonding-curve fees are 1.25% (0.95% protocol + 0.30% creator, the current single tier), plus pump.fun's **block 0 tax** (read live, 1% when this was written) when buying in a coin's creation slot. PumpSwap fees use the live market-cap tiers

## License

MIT
