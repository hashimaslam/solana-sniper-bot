//! `sniper paper`: the real pipeline (listener, decoder, strategy, position
//! rules) against live mainnet, with [`PaperExecutor`] in place of the live
//! executor. Prints a report at the end.

use solana_client::nonblocking::rpc_client::RpcClient;
use solana_sdk::commitment_config::CommitmentConfig;
use solana_sdk::pubkey::Pubkey;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::watch;
use tracing::{info, warn};

use sniper_analyzer::StrategyAnalyzer;
use sniper_core::{config::parse_commitment, Config};
use sniper_decoder::{DecodedInstruction, Decoder, PumpFunDecoder};
use sniper_executor::{Executor, PaperExecutor, PaperJournal};
use sniper_listener::TransactionEvent;
use sniper_position::{manager::PositionStatus, PositionManager};

/// Funnel counters.
#[derive(Default)]
struct Stats {
    detected: AtomicUsize,
    approved: AtomicUsize,
    skipped_cap: AtomicUsize,
    rejections: Mutex<BTreeMap<String, usize>>,
}

/// Rejection reasons with numbers stripped so they group.
fn reason_key(r: &str) -> String {
    r.chars()
        .map(|c| if c.is_ascii_digit() || c == '.' { '#' } else { c })
        .collect::<String>()
        .split("##")
        .collect::<Vec<_>>()
        .join("#")
}

pub async fn run(
    config: Config,
    duration: u64,
    sim_wallet: &str,
    report: Option<PathBuf>,
    max_buys: usize,
) -> anyhow::Result<()> {
    let rpc = Arc::new(RpcClient::new_with_commitment(
        config.rpc.endpoint.clone(),
        CommitmentConfig {
            commitment: parse_commitment(&config.rpc.commitment)?,
        },
    ));

    // The simulated buyer must be a plain SOL wallet that can afford the buy.
    let sim_wallet = Pubkey::from_str(sim_wallet)?;
    let acct = rpc.get_account(&sim_wallet).await?;
    let need = (config.strategy.max_buy_sol * 1e9) as u64 + 10_000_000;
    if acct.owner != solana_sdk::system_program::id() || acct.lamports < need {
        anyhow::bail!(
            "--sim-wallet must be a system account with at least {:.3} SOL (has {:.3} SOL, owner {})",
            need as f64 / 1e9,
            acct.lamports as f64 / 1e9,
            acct.owner
        );
    }

    println!("PAPER TRADING on mainnet: nothing is signed or sent.");
    println!(
        "  buy {} SOL per coin (strategy may size down), slippage {:.0}%",
        config.strategy.max_buy_sol,
        config.strategy.slippage * 100.0
    );
    println!(
        "  exits: take-profit +{}%, stop-loss -{}%, trailing {}%, max hold {}s",
        config.position.take_profit_pct,
        config.position.stop_loss_pct,
        config.position.trailing_stop_pct,
        config.position.max_hold_secs
    );
    println!("  running {}s, simulating buys as {}\n", duration, sim_wallet);

    let paper = Arc::new(PaperExecutor::new(rpc.clone(), sim_wallet, config.execution.clone()));
    let executor: Arc<dyn Executor> = paper.clone();
    let listener = crate::make_listener(&config);
    let decoder = Arc::new(PumpFunDecoder::new(rpc.clone()));
    let analyzer = Arc::new(StrategyAnalyzer::new(config.strategy.clone(), rpc.clone()));

    // Real position manager and rules; no state file (paper positions
    // must never be confused with real ones).
    let mut mgr = PositionManager::new(config.position.clone(), executor.clone());
    crate::spawn_position_logger(mgr.subscribe());
    let positions = Arc::new(mgr);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    tokio::spawn(positions.clone().run(shutdown_rx));

    let stats = Arc::new(Stats::default());
    let buys_started = Arc::new(AtomicUsize::new(0));
    let mut rx = listener.start().await?;
    let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_secs(duration);

    loop {
        let ev = tokio::select! {
            _ = tokio::time::sleep_until(deadline) => break,
            _ = tokio::signal::ctrl_c() => { println!("\nCtrl-C: stopping early"); break }
            ev = rx.recv() => match ev { Some(ev) => ev, None => break },
        };
        let TransactionEvent::Transaction(tx) = ev else { continue };
        let (decoder, analyzer, executor, positions, stats, buys_started) = (
            decoder.clone(),
            analyzer.clone(),
            executor.clone(),
            positions.clone(),
            stats.clone(),
            buys_started.clone(),
        );
        let slippage = config.strategy.slippage;
        tokio::spawn(async move {
            let Ok(ixs) = decoder.decode(&tx).await else { return };
            for ix in ixs {
                let DecodedInstruction::PoolCreation(event) = ix else { continue };
                let pool = event.pool;
                stats.detected.fetch_add(1, Ordering::Relaxed);
                let a = match analyzer.analyze(&pool).await {
                    Ok(a) => a,
                    Err(e) => {
                        *stats.rejections.lock().unwrap().entry(format!("analysis error: {}", e)).or_default() += 1;
                        continue;
                    }
                };
                if !a.should_snipe {
                    let why = a
                        .risk_factors
                        .iter()
                        .map(|r| r.description.clone())
                        .chain(a.reasons.iter().cloned())
                        .next()
                        .unwrap_or_else(|| "rejected".into());
                    *stats.rejections.lock().unwrap().entry(reason_key(&why)).or_default() += 1;
                    continue;
                }
                stats.approved.fetch_add(1, Ordering::Relaxed);
                if max_buys > 0 && buys_started.fetch_add(1, Ordering::SeqCst) >= max_buys {
                    stats.skipped_cap.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
                match executor.execute_buy(&pool, a.recommended_amount_sol, slippage).await {
                    Ok(r) if r.success => {
                        positions.open(pool, &r);
                    }
                    Ok(_) => {} // recorded in the journal
                    Err(e) => warn!(error = %e, "[paper] buy errored before simulation"),
                }
            }
        });
    }

    listener.stop().await?;
    let _ = shutdown_tx.send(true);
    // Let in-flight buys and sells finish so the journal is complete and no
    // position is counted as both open and closed.
    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    for _ in 0..40 {
        if !positions.positions().iter().any(|p| p.status == PositionStatus::Closing) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }

    // Mark still-open positions at the exit quote (unrealized).
    let mut open_marks = Vec::new();
    for p in positions.positions() {
        if p.status == PositionStatus::Open {
            let v = executor
                .quote_exit(&p.pool, p.token_amount)
                .await
                .map(|q| q.value_lamports)
                .unwrap_or(p.last_value_lamports);
            open_marks.push((p.pool.token_mint, p.cost_lamports, v, p.opened_at.elapsed().as_secs()));
        }
    }

    let journal = paper.journal();
    print_report(&stats, &journal, &positions, &open_marks, paper.tx_fee_lamports());
    if let Some(path) = report {
        let closed: Vec<_> = positions
            .positions()
            .into_iter()
            .map(|p| {
                serde_json::json!({
                    "mint": p.pool.token_mint.to_string(),
                    "status": format!("{:?}", p.status),
                    "cost_lamports": p.cost_lamports,
                    "proceeds_lamports": p.proceeds_lamports,
                    "last_value_lamports": p.last_value_lamports,
                    "peak_value_lamports": p.peak_value_lamports,
                    "exit_reason": p.exit_reason.map(|r| r.to_string()),
                    "held_secs": p.opened_at.elapsed().as_secs(),
                })
            })
            .collect();
        std::fs::write(
            &path,
            serde_json::to_string_pretty(&serde_json::json!({
                "journal": journal,
                "positions": closed,
            }))?,
        )?;
        println!("\nFull journal written to {}", path.display());
    }
    info!("Paper run finished");
    Ok(())
}

fn sol(l: i128) -> String {
    format!("{:+.4} SOL", l as f64 / 1e9)
}

fn pct(n: usize, d: usize) -> String {
    if d == 0 {
        "-".into()
    } else {
        format!("{:.0}%", 100.0 * n as f64 / d as f64)
    }
}

fn median(v: &mut [f64]) -> Option<f64> {
    if v.is_empty() {
        return None;
    }
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    Some(v[v.len() / 2])
}

fn print_report(
    stats: &Stats,
    j: &PaperJournal,
    positions: &PositionManager,
    open_marks: &[(Pubkey, u64, u64, u64)],
    tx_fee: u64,
) {
    let detected = stats.detected.load(Ordering::Relaxed);
    let approved = stats.approved.load(Ordering::Relaxed);
    let filled: Vec<_> = j.buys.iter().filter(|b| b.tokens.is_some()).collect();

    println!("\n================ PAPER TRADING REPORT ================");
    println!("Funnel");
    println!("  launches detected        {}", detected);
    println!("  approved by strategy     {} ({})", approved, pct(approved, detected));
    let rej = stats.rejections.lock().unwrap();
    for (why, n) in rej.iter() {
        println!("    rejected: {:<38} {}", why, n);
    }
    if stats.skipped_cap.load(Ordering::Relaxed) > 0 {
        println!("  skipped (--max-buys cap) {}", stats.skipped_cap.load(Ordering::Relaxed));
    }
    println!("  buys simulated           {}", j.buys.len());
    println!("  buys that would fill     {} ({})", filled.len(), pct(filled.len(), j.buys.len()));
    let mut errs: BTreeMap<String, usize> = BTreeMap::new();
    for b in j.buys.iter().filter(|b| b.tokens.is_none()) {
        *errs.entry(b.error.clone().unwrap_or_default().chars().take(90).collect()).or_default() += 1;
    }
    for (e, n) in &errs {
        println!("    failed: {:<70} {}", e, n);
    }

    if !filled.is_empty() {
        let mut lag: Vec<f64> = filled.iter().map(|b| b.sim_slot.saturating_sub(b.created_slot) as f64).collect();
        let mut entry: Vec<f64> = filled.iter().map(|b| b.entry_vs_launch_price).collect();
        let mut fill_err: Vec<f64> = filled
            .iter()
            .map(|b| (b.tokens.unwrap() as f64 / b.expected_tokens.max(1) as f64 - 1.0) * 100.0)
            .collect();
        let taxed = filled.iter().filter(|b| b.fee_bps > sniper_core::curve::DEFAULT_FEE_BPS).count();
        println!("\nEntry quality (filled buys)");
        println!("  slots after launch       median {:.0}, max {:.0}", median(&mut lag).unwrap(), lag.iter().cloned().fold(0.0, f64::max));
        println!(
            "  entry price vs launch    median {:.2}x, worst {:.2}x",
            median(&mut entry).unwrap(),
            entry.iter().cloned().fold(0.0, f64::max)
        );
        println!(
            "  fill vs our quote        median {:+.2}% (curve moved between quote and simulation)",
            median(&mut fill_err).unwrap()
        );
        println!("  priced with block 0 tax  {}", taxed);
    }

    // Realized: closed positions. Unrealized: open ones at the live quote.
    let all = positions.positions();
    let closed: Vec<_> = all.iter().filter(|p| p.status == PositionStatus::Closed).collect();
    let failed = all.iter().filter(|p| p.status == PositionStatus::Failed).count();
    let realized: i128 = closed
        .iter()
        .map(|p| p.proceeds_lamports.unwrap_or(0) as i128 - p.cost_lamports as i128)
        .sum();
    let unrealized: i128 = open_marks.iter().map(|(_, c, v, _)| *v as i128 - *c as i128).sum();
    let wins = closed.iter().filter(|p| p.proceeds_lamports.unwrap_or(0) > p.cost_lamports).count();
    let n_tx = (j.buys.iter().filter(|b| b.tokens.is_some()).count() + j.sells.iter().filter(|s| s.error.is_none()).count()) as i128;
    let fees = n_tx * tx_fee as i128;
    let deployed: u64 = filled.iter().map(|b| b.quote_in_lamports).sum();

    println!("\nPositions");
    let mut by_reason: BTreeMap<String, (usize, i128)> = BTreeMap::new();
    for p in &closed {
        let key = p
            .exit_reason
            .map(|r| r.to_string().split(' ').next().unwrap_or("").to_string())
            .unwrap_or_default();
        let e = by_reason.entry(key).or_default();
        e.0 += 1;
        e.1 += p.proceeds_lamports.unwrap_or(0) as i128 - p.cost_lamports as i128;
    }
    println!("  closed                   {} (wins {}, {})", closed.len(), wins, pct(wins, closed.len()));
    for (r, (n, pnl)) in &by_reason {
        println!("    {:<22} {:>3}   {}", r, n, sol(*pnl));
    }
    println!("  still open at end        {} (marked at live quote)", open_marks.len());
    if failed > 0 {
        println!("  failed (sell gave up)    {}", failed);
    }

    println!("\nP&L (SOL)");
    println!("  capital deployed         {:.4} SOL across {} buys", deployed as f64 / 1e9, filled.len());
    println!("  realized                 {}", sol(realized));
    println!("  unrealized (open)        {}", sol(unrealized));
    println!("  network fees             {}  ({} tx x {} lamports)", sol(-fees), n_tx, tx_fee);
    let net = realized + unrealized - fees;
    println!(
        "  NET                      {}  ({:+.1}% of capital)",
        sol(net),
        if deployed > 0 { 100.0 * net as f64 / deployed as f64 } else { 0.0 }
    );
    println!("  not included: Jito tips, token-account rent (~0.002 SOL per coin, refundable on close)");
    println!("======================================================");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejection_reasons_group_across_numbers() {
        assert_eq!(
            reason_key("Liquidity 0.0000 SOL below minimum 1.0000 SOL"),
            reason_key("Liquidity 0.5000 SOL below minimum 1.0000 SOL")
        );
        assert_eq!(reason_key("Pool age 75s exceeds max 60s"), reason_key("Pool age 90s exceeds max 60s"));
    }
}
