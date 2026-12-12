//! Read-only mainnet check of the pump.fun v3 and PumpSwap instruction builders.
//!
//! For a coin still on its bonding curve, builds a v3 buy and sell; for a
//! migrated coin, builds the PumpSwap `sell_v2` (with WSOL unwrap) and checks
//! the proceeds against our quote. Either way it runs on behalf of any
//! existing wallet and runs `simulateTransaction` with signature
//! verification off. No private key is used and nothing is sent; the
//! wallet only needs SOL (and tokens, for the sell) to get past the
//! runtime's balance checks.
//!
//! A correct account layout gets past account validation and fails on
//! funds; a wrong one fails with an Anchor account error (e.g. 2006
//! ConstraintSeeds, 3012 AccountNotInitialized).
//!
//! ```text
//! cargo run -p sniper-executor --example simulate_mainnet -- <MINT> <WALLET> [FEE_PAYER] [RPC_URL]
//! ```
//!
//! `FEE_PAYER` (any SOL-funded address) pays fees, so `WALLET` can be a token
//! holder with no SOL. Defaults to `WALLET`.

use solana_client::{nonblocking::rpc_client::RpcClient, rpc_config::RpcSimulateTransactionConfig};
use solana_sdk::{
    compute_budget::ComputeBudgetInstruction, message::Message, pubkey::Pubkey,
    transaction::Transaction,
};
use sniper_core::{programs, BondingCurveState, Pool, PoolType};
use sniper_executor::pump_fun::{self, build_buy_instruction, build_sell_instruction};
use std::str::FromStr;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let usage = "usage: simulate_mainnet <MINT> <WALLET> [RPC]";
    let mint = Pubkey::from_str(&args.next().expect(usage))?;
    let user = Pubkey::from_str(&args.next().expect(usage))?;
    let payer = match args.next() {
        Some(p) => Pubkey::from_str(&p)?,
        None => user,
    };
    let rpc_url = args.next().unwrap_or_else(|| "https://api.mainnet-beta.solana.com".into());
    let rpc = RpcClient::new(rpc_url);

    let mint_acct = rpc.get_account(&mint).await?;
    let curve_addr =
        Pubkey::find_program_address(&[b"bonding-curve", mint.as_ref()], &programs::PUMP_FUN_PROGRAM).0;
    let curve = BondingCurveState::from_account_data(&rpc.get_account(&curve_addr).await?.data)?;
    println!("mint owner: {}  curve complete: {}", mint_acct.owner, curve.complete);

    let pool = Pool {
        address: curve_addr,
        token_mint: mint,
        quote_mint: *programs::WSOL_MINT,
        pool_type: PoolType::PumpFun,
        initial_liquidity_lamports: 0,
        token_reserve: 0,
        creation_slot: 0,
        created_at: chrono::Utc::now(),
        creator: None,
        bonding_curve: Some(curve_addr),
        token_program: Some(mint_acct.owner),
        is_mayhem_mode: curve.is_mayhem_mode,
    };

    let ata = spl_associated_token_account::get_associated_token_address_with_program_id(
        &user, &mint, &mint_acct.owner,
    );
    let held: u64 = match rpc.get_token_account_balance(&ata).await {
        Ok(b) => b.amount.parse()?,
        Err(_) => 0,
    };
    println!("wallet {} holds {} tokens", user, held);
    let buyback = Pubkey::from_str(pump_fun::BUYBACK_FEE_RECIPIENTS[0])?;

    if curve.complete {
        return simulate_amm_sell(&rpc, &pool, &user, &payer, held, &buyback).await;
    }
    pump_fun::check_tradeable(&curve)?;
    let (quote_in, expected, min_out) = pump_fun::buy_params(&curve, 0.01, 0.2);
    println!("buy 0.01 SOL -> expect {} tokens (min {})", expected, min_out);

    let cases = [
        (
            "buy_exact_quote_in_v3",
            vec![
                ComputeBudgetInstruction::set_compute_unit_limit(300_000),
                spl_associated_token_account::instruction::create_associated_token_account_idempotent(
                    &user, &user, &mint, &mint_acct.owner,
                ),
                build_buy_instruction(&user, &pool, quote_in, min_out, buyback)?,
            ],
        ),
        (
            "sell_v3",
            vec![
                ComputeBudgetInstruction::set_compute_unit_limit(300_000),
                build_sell_instruction(&user, &pool, held.clamp(1, 1_000_000_000), 0, buyback)?,
            ],
        ),
    ];

    for (name, ixs) in cases {
        simulate(&rpc, name, &ixs, &payer, &[]).await?;
    }
    Ok(())
}

/// Simulate unsigned (sig_verify off) and print logs. Returns post-state of
/// `watch` accounts.
async fn simulate(
    rpc: &RpcClient,
    name: &str,
    ixs: &[solana_sdk::instruction::Instruction],
    payer: &Pubkey,
    watch: &[Pubkey],
) -> anyhow::Result<(Vec<Option<u64>>, Vec<String>)> {
    let bh = rpc.get_latest_blockhash().await?;
    let mut tx = Transaction::new_unsigned(Message::new(ixs, Some(payer)));
    tx.message.recent_blockhash = bh;
    let sim = rpc
        .simulate_transaction_with_config(
            &tx,
            RpcSimulateTransactionConfig {
                sig_verify: false,
                replace_recent_blockhash: true,
                accounts: (!watch.is_empty()).then(|| solana_client::rpc_config::RpcSimulateTransactionAccountsConfig {
                    encoding: Some(solana_account_decoder::UiAccountEncoding::Base64),
                    addresses: watch.iter().map(|k| k.to_string()).collect(),
                }),
                ..Default::default()
            },
        )
        .await?;
    println!("\n== {} -> err: {:?}", name, sim.value.err);
    let logs = sim.value.logs.unwrap_or_default();
    for l in logs.iter().filter(|l| !l.starts_with("Program data")).take(30) {
        println!("  {}", l);
    }
    let lamports = sim
        .value
        .accounts
        .unwrap_or_default()
        .into_iter()
        .map(|a| a.map(|a| a.lamports))
        .collect();
    Ok((lamports, logs))
}

async fn simulate_amm_sell(
    rpc: &RpcClient,
    pool: &Pool,
    user: &Pubkey,
    payer: &Pubkey,
    held: u64,
    buyback: &Pubkey,
) -> anyhow::Result<()> {
    use sniper_core::amm::{AmmFeeTiers, AmmPoolState, AmmReserves};
    use sniper_executor::pump_amm;

    let pool_addr = pump_amm::canonical_pool(&pool.token_mint);
    let state = AmmPoolState::from_account_data(&rpc.get_account(&pool_addr).await?.data)?;
    let vault = |k| async move {
        let d = rpc.get_account(&k).await?.data;
        anyhow::Ok(u64::from_le_bytes(d[64..72].try_into()?))
    };
    let mint_d = rpc.get_account(&pool.token_mint).await?.data;
    let market = pump_fun::AmmMarket {
        address: pool_addr,
        state,
        reserves: AmmReserves {
            base: vault(state.pool_base_token_account).await?,
            quote_vault: vault(state.pool_quote_token_account).await?,
            virtual_quote_reserves: state.virtual_quote_reserves,
            base_supply: u64::from_le_bytes(mint_d[36..44].try_into()?),
        },
        tiers: AmmFeeTiers::from_account_data(&rpc.get_account(&pump_amm::amm_fee_config()).await?.data)?,
    };
    let amount = held.clamp(1, 1_000_000_000_000);
    let q = market.sell(amount);
    println!(
        "PumpSwap pool {}  fees {:?}  mcap {:.1} SOL\nsell {} tokens -> expect {} lamports net",
        pool_addr,
        market.fees(),
        market.reserves.market_cap() as f64 / 1e9,
        amount,
        q.net
    );
    // Measure proceeds on the WSOL account itself (don't close it), so the
    // wallet's pre-existing WSOL doesn't distort the comparison.
    let wsol_ata = spl_associated_token_account::get_associated_token_address(user, &programs::WSOL_MINT);
    let before = rpc.get_account(&wsol_ata).await.map(|a| a.lamports).unwrap_or(0);
    let existed = before > 0;
    let ixs = [
        vec![ComputeBudgetInstruction::set_compute_unit_limit(300_000)],
        pump_amm::sell_v2_with_unwrap(user, &pool_addr, &state, &pool.token_program(), amount, 0, buyback, false)?,
    ]
    .concat();
    let (after, logs) = simulate(rpc, "PumpSwap sell_v2", &ixs, payer, &[wsol_ata]).await?;
    let mut got = None;
    if let Some(Some(after)) = after.first() {
        // A newly created WSOL ATA also holds its rent-exempt reserve.
        let rent = if existed { 0 } else { 2_039_280 };
        got = Some(*after as i128 - before as i128 - rent);
        println!("\nWSOL received: {} lamports (pre-read quote {})", got.unwrap(), q.net);
    }
    // The pool may trade between our reads and the simulation, so re-quote
    // on the exact reserves the program priced against (from SellEvent).
    if let Some(ev) = sell_event(&logs) {
        let r = AmmReserves {
            base: ev.0,
            quote_vault: ev.1,
            virtual_quote_reserves: ev.2,
            base_supply: market.reserves.base_supply,
        };
        let m2 = pump_fun::AmmMarket { reserves: r, ..market.clone() };
        let q2 = m2.sell(amount);
        println!(
            "re-quote on executed reserves: {} lamports, program paid {} (diff {})",
            q2.net,
            ev.3,
            ev.3 as i128 - q2.net as i128
        );
        if let Some(g) = got {
            println!("WSOL received vs program's user_quote_amount_out: diff {}", g - ev.3 as i128);
        }
    }
    Ok(())
}

/// Pull (pool_base, pool_quote, virtual_quote_reserves, user_quote_amount_out)
/// out of a PumpSwap `SellEvent` emitted via self-CPI.
fn sell_event(logs: &[String]) -> Option<(u64, u64, i128, u64)> {
    use base64::Engine;
    const EVENT_IX: [u8; 8] = [0xe4, 0x45, 0xa5, 0x2e, 0x51, 0xcb, 0x9a, 0x1d];
    const SELL_EVENT: [u8; 8] = [62, 47, 55, 10, 165, 3, 220, 42];
    for l in logs {
        let Some(b64) = l.strip_prefix("Program data: ") else { continue };
        let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(b64) else { continue };
        // Event CPI data appears either with the 8-byte CPI prefix or bare.
        let body = if raw.starts_with(&EVENT_IX) { &raw[8..] } else { &raw[..] };
        if !body.starts_with(&SELL_EVENT) {
            continue;
        }
        let e = &body[8..];
        let u = |i: usize| u64::from_le_bytes(e[i * 8..i * 8 + 8].try_into().unwrap());
        // timestamp, base_in, min_out, user_base, user_quote, pool_base(5), pool_quote(6), ...
        // user_quote_amount_out is field 13; then 7 pubkeys, 6 u64, then i128 vqr.
        let o = 14 * 8 + 7 * 32 + 6 * 8;
        let vqr = i128::from_le_bytes(e[o..o + 16].try_into().unwrap());
        return Some((u(5), u(6), vqr, u(13)));
    }
    None
}
