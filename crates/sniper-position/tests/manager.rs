//! Position manager tests against an in-memory mock executor.

use async_trait::async_trait;
use chrono::Utc;
use parking_lot::Mutex;
use solana_sdk::{pubkey::Pubkey, signature::Signature};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;

use sniper_core::{
    config::PositionConfig, curve, programs, BondingCurveState, Error, ExecutionResult, Pool,
    PoolType, Result,
};
use sniper_executor::{Executor, ExitQuote, Venue};
use sniper_position::{
    ExitReason, PositionEvent, PositionManager, PositionStatus, PositionStore, RestoreSummary,
};

/// Mock executor whose curve the test can move.
struct MockExec {
    curve: Mutex<BondingCurveState>,
    sells: Mutex<Vec<(u64, f64)>>,
    fail_sells: AtomicU32,
    /// After migration: Some((base, quote)) reserves of the PumpSwap pool.
    /// `None` with a complete curve = pool not created yet.
    amm: Mutex<Option<(u64, u64)>>,
    amm_sells: AtomicU32,
    /// Per-mint wallet balances for `token_balance`; `None` = RPC error.
    balances: Mutex<std::collections::HashMap<Pubkey, Option<u64>>>,
}

impl MockExec {
    fn new() -> Arc<Self> {
        let mut c = BondingCurveState::initial();
        c.real_sol_reserves = 50_000_000_000;
        Arc::new(Self {
            curve: Mutex::new(c),
            sells: Mutex::new(vec![]),
            fail_sells: AtomicU32::new(0),
            balances: Mutex::new(Default::default()),
            amm: Mutex::new(None),
            amm_sells: AtomicU32::new(0),
        })
    }

    /// Simulate other traders buying (`+`) or selling (`-`) SOL into the curve.
    fn flow(&self, lamports: i64) {
        let mut c = self.curve.lock();
        if lamports >= 0 {
            let tokens = c.buy_quote(lamports as u64, 0);
            c.virtual_sol_reserves += lamports as u64;
            c.virtual_token_reserves -= tokens;
        } else {
            let sol = (-lamports) as u64;
            // tokens needed to pull `sol` out: inverse of x*y=k
            let k = c.virtual_sol_reserves as u128 * c.virtual_token_reserves as u128;
            let new_sol = c.virtual_sol_reserves - sol;
            c.virtual_token_reserves = (k / new_sol as u128) as u64;
            c.virtual_sol_reserves = new_sol;
        }
    }

    fn sell_count(&self) -> usize {
        self.sells.lock().len()
    }
}

/// Constant-product sell with a 1.25% fee (stand-in for PumpSwap tiers).
fn amm_value(base: u64, quote: u64, tokens: u64) -> u64 {
    let gross = (quote as u128 * tokens as u128 / (base as u128 + tokens as u128)) as u64;
    gross - gross * 125 / 10_000
}

fn result(ok: bool, tokens: Option<u64>, lamports: u64) -> ExecutionResult {
    ExecutionResult {
        signature: Signature::new_unique(),
        success: ok,
        tokens_received: tokens,
        sol_spent_lamports: lamports,
        latency_ms: 1,
        error: (!ok).then(|| "mock failure".to_string()),
        confirmed_slot: ok.then_some(1),
    }
}

#[async_trait]
impl Executor for MockExec {
    async fn execute_buy(&self, _: &Pool, _: f64, _: f64) -> Result<ExecutionResult> {
        unimplemented!()
    }

    async fn execute_sell(&self, _: &Pool, tokens: u64, slippage: f64) -> Result<ExecutionResult> {
        self.sells.lock().push((tokens, slippage));
        if self.fail_sells.load(Ordering::SeqCst) > 0 {
            self.fail_sells.fetch_sub(1, Ordering::SeqCst);
            return Ok(result(false, None, 0));
        }
        let c = *self.curve.lock();
        if c.complete {
            // Mirrors the real executor: route to PumpSwap, or fail if no pool yet.
            return Ok(match *self.amm.lock() {
                Some((b, q)) => {
                    self.amm_sells.fetch_add(1, Ordering::SeqCst);
                    result(true, None, amm_value(b, q, tokens))
                }
                None => result(false, None, 0),
            });
        }
        Ok(result(true, None, c.sell_quote(tokens, curve::DEFAULT_FEE_BPS)))
    }

    async fn quote_exit(&self, _: &Pool, tokens: u64) -> Result<ExitQuote> {
        let c = *self.curve.lock();
        if !c.complete {
            return Ok(ExitQuote {
                venue: Venue::BondingCurve,
                value_lamports: c.sell_quote(tokens, curve::DEFAULT_FEE_BPS),
            });
        }
        Ok(match *self.amm.lock() {
            Some((b, q)) => ExitQuote { venue: Venue::PumpSwap, value_lamports: amm_value(b, q, tokens) },
            None => ExitQuote { venue: Venue::AwaitingMigration, value_lamports: 0 },
        })
    }

    async fn token_balance(&self, pool: &Pool) -> Result<u64> {
        match self.balances.lock().get(&pool.token_mint) {
            Some(Some(b)) => Ok(*b),
            Some(None) => Err(Error::Rpc("mock rpc down".into())),
            None => Ok(0),
        }
    }

    async fn curve_state(&self, _: &Pool) -> Result<BondingCurveState> {
        Ok(*self.curve.lock())
    }

    async fn simulate(&self, _: &Pool, _: f64, _: f64) -> Result<()> {
        Err(Error::Unknown("n/a".into()))
    }

    fn name(&self) -> &'static str {
        "mock"
    }
}

fn pool() -> Pool {
    let curve = Pubkey::new_unique();
    Pool {
        address: curve,
        token_mint: Pubkey::new_unique(),
        quote_mint: *programs::WSOL_MINT,
        pool_type: PoolType::PumpFun,
        initial_liquidity_lamports: 0,
        token_reserve: 0,
        creation_slot: 0,
        created_at: Utc::now(),
        creator: None,
        bonding_curve: Some(curve),
        token_program: None,
        is_mayhem_mode: false,
    }
}

fn cfg() -> PositionConfig {
    PositionConfig {
        take_profit_pct: 50.0,
        stop_loss_pct: 20.0,
        trailing_stop_pct: 0.0,
        max_hold_secs: 0,
        poll_interval_ms: 100,
        sell_slippage: 0.25,
        max_sell_retries: 3,
        enabled: true,
        state_file: String::new(),
    }
}

/// Buy `sol` against the mock curve and open the position.
fn open(mgr: &PositionManager, exec: &MockExec, sol: u64) -> Pubkey {
    let tokens = exec.curve.lock().buy_quote(sol, curve::DEFAULT_FEE_BPS);
    exec.flow(sol as i64);
    let p = pool();
    let mint = p.token_mint;
    assert!(mgr.open(p, &result(true, Some(tokens), sol)));
    mint
}

#[tokio::test]
async fn ignores_failed_buys() {
    let exec = MockExec::new();
    let mgr = PositionManager::new(cfg(), exec.clone());
    assert!(!mgr.open(pool(), &result(false, Some(1), 1)));
    assert!(!mgr.open(pool(), &result(true, Some(0), 1)));
    assert_eq!(mgr.open_count(), 0);
}

#[tokio::test]
async fn holds_then_takes_profit() {
    let exec = MockExec::new();
    let mut mgr = PositionManager::new(cfg(), exec.clone());
    let mut events = mgr.subscribe();
    let mint = open(&mgr, &exec, 1_000_000_000);

    // Fresh position: round-trip fees put it slightly underwater, not at SL.
    mgr.tick().await;
    assert_eq!(exec.sell_count(), 0);
    assert!(mgr.get(&mint).unwrap().pnl_pct() < 0.0);

    // Big inflow pumps the price.
    exec.flow(40_000_000_000);
    mgr.tick().await;
    assert_eq!(exec.sell_count(), 1);
    let pos = mgr.get(&mint).unwrap();
    assert_eq!(pos.status, PositionStatus::Closed);
    assert!(matches!(pos.exit_reason, Some(ExitReason::TakeProfit { .. })));
    assert!(pos.pnl_pct() >= 50.0, "pnl {}", pos.pnl_pct());
    assert_eq!(exec.sells.lock()[0].1, 0.25, "uses sell_slippage");

    assert!(matches!(events.recv().await, Some(PositionEvent::Opened { .. })));
    assert!(matches!(events.recv().await, Some(PositionEvent::Closed { .. })));

    // Closed positions are never sold again.
    mgr.tick().await;
    assert_eq!(exec.sell_count(), 1);
}

#[tokio::test]
async fn stop_loss_on_dump() {
    let exec = MockExec::new();
    let mgr = PositionManager::new(cfg(), exec.clone());
    exec.flow(10_000_000_000); // some prior buys so there's SOL to dump
    let mint = open(&mgr, &exec, 1_000_000_000);
    exec.flow(-8_000_000_000);
    mgr.tick().await;
    let pos = mgr.get(&mint).unwrap();
    assert!(matches!(pos.exit_reason, Some(ExitReason::StopLoss { .. })), "{:?}", pos);
    assert!(pos.pnl_pct() <= -20.0);
}

#[tokio::test]
async fn trailing_stop_after_peak() {
    let exec = MockExec::new();
    let mut c = cfg();
    c.take_profit_pct = 1_000.0;
    c.trailing_stop_pct = 15.0;
    let mgr = PositionManager::new(c, exec.clone());
    let mint = open(&mgr, &exec, 1_000_000_000);

    exec.flow(20_000_000_000);
    mgr.tick().await;
    let peak = mgr.get(&mint).unwrap().peak_value_lamports;
    assert!(peak > 1_000_000_000);
    assert_eq!(exec.sell_count(), 0);

    exec.flow(-6_000_000_000);
    mgr.tick().await;
    let pos = mgr.get(&mint).unwrap();
    assert!(
        matches!(pos.exit_reason, Some(ExitReason::TrailingStop { .. })),
        "{:?}",
        pos
    );
    // Trailed out still in profit.
    assert!(pos.pnl_pct() > 0.0);
}

#[tokio::test(start_paused = true)]
async fn timeout_exit() {
    let exec = MockExec::new();
    let mut c = cfg();
    c.max_hold_secs = 30;
    let mgr = PositionManager::new(c, exec.clone());
    let mint = open(&mgr, &exec, 1_000_000_000);

    tokio::time::advance(Duration::from_secs(29)).await;
    mgr.tick().await;
    assert_eq!(exec.sell_count(), 0);

    tokio::time::advance(Duration::from_secs(1)).await;
    mgr.tick().await;
    assert_eq!(
        mgr.get(&mint).unwrap().exit_reason,
        Some(ExitReason::Timeout { held_secs: 30 })
    );
}

#[tokio::test]
async fn retries_then_gives_up() {
    let exec = MockExec::new();
    let mut mgr = PositionManager::new(cfg(), exec.clone());
    let mut events = mgr.subscribe();
    let mint = open(&mgr, &exec, 1_000_000_000);
    exec.fail_sells.store(10, Ordering::SeqCst);
    exec.flow(40_000_000_000);

    for _ in 0..5 {
        mgr.tick().await;
    }
    // max_sell_retries = 3 -> exactly 3 attempts, then Failed.
    assert_eq!(exec.sell_count(), 3);
    assert_eq!(mgr.get(&mint).unwrap().status, PositionStatus::Failed);

    let _opened = events.recv().await;
    for i in 1..=3 {
        match events.recv().await {
            Some(PositionEvent::SellFailed { attempt, gave_up, .. }) => {
                assert_eq!(attempt, i);
                assert_eq!(gave_up, i == 3);
            }
            other => panic!("unexpected {:?}", other),
        }
    }
}

#[tokio::test]
async fn retry_succeeds_after_transient_failure() {
    let exec = MockExec::new();
    let mgr = PositionManager::new(cfg(), exec.clone());
    let mint = open(&mgr, &exec, 1_000_000_000);
    exec.fail_sells.store(1, Ordering::SeqCst);
    exec.flow(40_000_000_000);
    mgr.tick().await;
    assert_eq!(mgr.get(&mint).unwrap().status, PositionStatus::Open);
    mgr.tick().await;
    assert_eq!(mgr.get(&mint).unwrap().status, PositionStatus::Closed);
    assert_eq!(exec.sell_count(), 2);
}

#[tokio::test]
async fn holds_through_migration_then_sells_on_pumpswap() {
    let exec = MockExec::new();
    let mut mgr = PositionManager::new(cfg(), exec.clone());
    let mut events = mgr.subscribe();
    let mint = open(&mgr, &exec, 1_000_000_000);
    let tokens = mgr.get(&mint).unwrap().token_amount;
    let _opened = events.recv().await;

    // Curve completes; pool not created yet: hold, no sell attempts, not failed.
    exec.curve.lock().complete = true;
    for _ in 0..3 {
        mgr.tick().await;
    }
    assert_eq!(exec.sell_count(), 0);
    let p = mgr.get(&mint).unwrap();
    assert_eq!(p.status, PositionStatus::Open);
    assert_eq!(p.venue, Venue::BondingCurve);

    // Pool appears at a price where the position is flat: managed, not sold.
    *exec.amm.lock() = Some((tokens * 100, 100_000_000_000));
    mgr.tick().await;
    assert_eq!(mgr.get(&mint).unwrap().venue, Venue::PumpSwap);
    assert!(matches!(events.recv().await, Some(PositionEvent::Migrated { .. })));
    assert_eq!(exec.sell_count(), 0);

    // Price on PumpSwap doubles+: take profit fires and the sell goes to the AMM.
    *exec.amm.lock() = Some((tokens * 100, 400_000_000_000));
    mgr.tick().await;
    let p = mgr.get(&mint).unwrap();
    assert_eq!(p.status, PositionStatus::Closed);
    assert!(matches!(p.exit_reason, Some(ExitReason::TakeProfit { .. })), "{:?}", p);
    assert_eq!(exec.amm_sells.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn stop_loss_on_pumpswap() {
    let exec = MockExec::new();
    let mgr = PositionManager::new(cfg(), exec.clone());
    let mint = open(&mgr, &exec, 1_000_000_000);
    let tokens = mgr.get(&mint).unwrap().token_amount;
    exec.curve.lock().complete = true;
    // Pool opens well below our cost.
    *exec.amm.lock() = Some((tokens * 100, 50_000_000_000));
    mgr.tick().await;
    let p = mgr.get(&mint).unwrap();
    assert!(matches!(p.exit_reason, Some(ExitReason::StopLoss { .. })), "{:?}", p);
    assert_eq!(exec.amm_sells.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn manual_close() {
    let exec = MockExec::new();
    let mgr = PositionManager::new(cfg(), exec.clone());
    let mint = open(&mgr, &exec, 1_000_000_000);
    mgr.close(&mint).await.unwrap();
    assert_eq!(mgr.get(&mint).unwrap().exit_reason, Some(ExitReason::Manual));
}

#[tokio::test(start_paused = true)]
async fn run_loop_sells_and_shuts_down() {
    let exec = MockExec::new();
    let mgr = Arc::new(PositionManager::new(cfg(), exec.clone()));
    let mint = open(&mgr, &exec, 1_000_000_000);
    let (stop_tx, stop_rx) = watch::channel(false);
    let handle = tokio::spawn(mgr.clone().run(stop_rx));

    tokio::time::sleep(Duration::from_millis(350)).await;
    assert_eq!(exec.sell_count(), 0);
    exec.flow(40_000_000_000);
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert_eq!(mgr.get(&mint).unwrap().status, PositionStatus::Closed);

    stop_tx.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(1), handle)
        .await
        .expect("run() exits on shutdown")
        .unwrap();
}

// ---------- persistence ----------

fn store(name: &str) -> PositionStore {
    let path = std::env::temp_dir()
        .join(format!("sniper-mgr-{}-{}", name, std::process::id()))
        .join("positions.json");
    let _ = std::fs::remove_file(&path);
    PositionStore::new(path)
}

#[tokio::test]
async fn persists_open_and_drops_closed() {
    let st = store("persist");
    let exec = MockExec::new();
    let mgr = PositionManager::new(cfg(), exec.clone()).with_store(st.clone());
    let a = open(&mgr, &exec, 1_000_000_000);
    let b = open(&mgr, &exec, 500_000_000);
    let saved = st.load().unwrap();
    assert_eq!(saved.len(), 2);

    mgr.close(&a).await.unwrap();
    let saved = st.load().unwrap();
    assert_eq!(saved.len(), 1, "closed positions leave the file");
    assert_eq!(saved[0].pool.token_mint, b);
    assert_eq!(saved[0].status, PositionStatus::Open);
}

#[tokio::test]
async fn peak_is_persisted_for_trailing_stop() {
    let st = store("peak");
    let exec = MockExec::new();
    let mut c = cfg();
    c.take_profit_pct = 1_000.0;
    let mgr = PositionManager::new(c, exec.clone()).with_store(st.clone());
    let mint = open(&mgr, &exec, 1_000_000_000);
    exec.flow(20_000_000_000);
    mgr.tick().await;
    let peak = mgr.get(&mint).unwrap().peak_value_lamports;
    assert_eq!(st.load().unwrap()[0].peak_value_lamports, peak);
}

#[tokio::test]
async fn restore_reconciles_against_chain() {
    let st = store("restore");
    let exec = MockExec::new();
    let (held, sold, unknown, failed);
    {
        let mut c = cfg();
        c.max_sell_retries = 1;
        let mgr = PositionManager::new(c, exec.clone()).with_store(st.clone());
        held = open(&mgr, &exec, 1_000_000_000);
        sold = open(&mgr, &exec, 1_000_000_000);
        unknown = open(&mgr, &exec, 1_000_000_000);
        failed = open(&mgr, &exec, 1_000_000_000);
        // Make `failed` give up after one failed sell.
        exec.fail_sells.store(1, Ordering::SeqCst);
        mgr.close(&failed).await.unwrap();
        assert_eq!(mgr.get(&failed).unwrap().status, PositionStatus::Failed);
        // Process "crashes" here: mgr dropped without closing anything else.
    }
    assert_eq!(st.load().unwrap().len(), 4);

    {
        let mut b = exec.balances.lock();
        b.insert(held, Some(777)); // partially sold elsewhere
        b.insert(sold, Some(0)); // sold while we were down
        b.insert(unknown, None); // RPC error
    }

    let mgr2 = PositionManager::new(cfg(), exec.clone()).with_store(st.clone());
    let summary = mgr2.restore().await.unwrap();
    assert_eq!(
        summary,
        RestoreSummary { resumed: 1, already_closed: 1, unverified: 1, failed: 1 }
    );
    assert_eq!(mgr2.get(&held).unwrap().token_amount, 777, "uses on-chain balance");
    assert!(mgr2.get(&sold).is_none(), "zero balance is not resumed");
    assert_eq!(mgr2.get(&unknown).unwrap().status, PositionStatus::Open);
    assert_eq!(mgr2.get(&failed).unwrap().status, PositionStatus::Failed);
    assert_eq!(mgr2.open_count(), 2);
    // The file is rewritten without the sold position.
    assert_eq!(st.load().unwrap().len(), 3);

    // Failed positions are never auto-sold after restore.
    exec.flow(40_000_000_000);
    let before = exec.sell_count();
    mgr2.tick().await;
    let sold_now: Vec<_> = exec.sells.lock()[before..].to_vec();
    assert_eq!(sold_now.len(), 2, "only the two open positions hit TP");
}

#[tokio::test]
async fn closing_position_is_reopened_on_restore() {
    // Simulate a crash between "Closing" being written and the sell landing.
    let st = store("closing");
    let exec = MockExec::new();
    let mgr = PositionManager::new(cfg(), exec.clone()).with_store(st.clone());
    let mint = open(&mgr, &exec, 1_000_000_000);
    let mut recs = st.load().unwrap();
    recs[0].status = PositionStatus::Closing;
    st.save(&recs).unwrap();
    exec.balances.lock().insert(mint, Some(recs[0].token_amount));

    let mgr2 = PositionManager::new(cfg(), exec.clone()).with_store(st.clone());
    mgr2.restore().await.unwrap();
    let p = mgr2.get(&mint).unwrap();
    assert_eq!(p.status, PositionStatus::Open);
    assert_eq!(p.sell_attempts, 0);
}

#[tokio::test(start_paused = true)]
async fn hold_time_survives_restart() {
    let st = store("holdtime");
    let exec = MockExec::new();
    let mgr = PositionManager::new(cfg(), exec.clone()).with_store(st.clone());
    let mint = open(&mgr, &exec, 1_000_000_000);
    // Pretend it was opened 10 minutes ago.
    let mut recs = st.load().unwrap();
    recs[0].opened_at_unix -= 600;
    st.save(&recs).unwrap();
    exec.balances.lock().insert(mint, Some(recs[0].token_amount));

    let mut c = cfg();
    c.max_hold_secs = 300;
    let mgr2 = PositionManager::new(c, exec.clone()).with_store(st.clone());
    mgr2.restore().await.unwrap();
    mgr2.tick().await;
    assert!(matches!(
        mgr2.get(&mint).unwrap().exit_reason,
        Some(ExitReason::Timeout { held_secs }) if held_secs >= 600
    ));
}

#[tokio::test]
async fn no_store_means_no_restore() {
    let exec = MockExec::new();
    let mgr = PositionManager::new(cfg(), exec.clone());
    assert_eq!(mgr.restore().await.unwrap(), RestoreSummary::default());
}

#[tokio::test]
async fn legacy_curve_complete_failure_is_reopened_on_restore() {
    let st = store("legacy");
    let exec = MockExec::new();
    let mgr = PositionManager::new(cfg(), exec.clone()).with_store(st.clone());
    let mint = open(&mgr, &exec, 1_000_000_000);
    let mut recs = st.load().unwrap();
    recs[0].status = PositionStatus::Failed;
    recs[0].exit_reason = Some(ExitReason::CurveComplete);
    st.save(&recs).unwrap();
    // And it still parses from the on-disk JSON form older versions wrote.
    let raw = std::fs::read_to_string(st.path()).unwrap();
    assert!(raw.contains("\"curve_complete\""), "{}", raw);
    exec.balances.lock().insert(mint, Some(recs[0].token_amount));

    let mgr2 = PositionManager::new(cfg(), exec.clone()).with_store(st.clone());
    let s = mgr2.restore().await.unwrap();
    assert_eq!(s.resumed, 1);
    assert_eq!(s.failed, 0);
    let p = mgr2.get(&mint).unwrap();
    assert_eq!(p.status, PositionStatus::Open);
    assert_eq!(p.exit_reason, None);
}
