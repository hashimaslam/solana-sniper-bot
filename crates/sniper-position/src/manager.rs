//! Position tracking and the auto-sell loop.

use dashmap::DashMap;
use serde::{Deserialize, Serialize};
use solana_sdk::pubkey::Pubkey;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;
use tracing::{debug, error, info, warn};

use sniper_core::{config::PositionConfig, ExecutionResult, Pool, Result};
use sniper_executor::{Executor, Venue};

use crate::rules::{self, ExitReason, Mark};
use crate::store::{PositionRecord, PositionStore};

/// Lifecycle of a position.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PositionStatus {
    Open,
    /// A sell is in flight; skip it on other ticks.
    Closing,
    Closed,
    /// Sells kept failing; needs manual attention.
    Failed,
}

/// One open (or recently closed) position.
#[derive(Debug, Clone)]
pub struct Position {
    pub pool: Pool,
    pub token_amount: u64,
    pub cost_lamports: u64,
    pub opened_at: Instant,
    /// Wall-clock open time, so hold time survives a restart.
    pub opened_at_unix: i64,
    pub peak_value_lamports: u64,
    pub last_value_lamports: u64,
    pub status: PositionStatus,
    pub sell_attempts: u32,
    pub exit_reason: Option<ExitReason>,
    pub proceeds_lamports: Option<u64>,
    /// Where the position currently trades.
    pub venue: Venue,
}

impl Position {
    pub fn pnl_pct(&self) -> f64 {
        let v = self.proceeds_lamports.unwrap_or(self.last_value_lamports);
        rules::pct_change(self.cost_lamports, v)
    }

    fn to_record(&self) -> PositionRecord {
        PositionRecord {
            pool: self.pool.clone(),
            token_amount: self.token_amount,
            cost_lamports: self.cost_lamports,
            opened_at_unix: self.opened_at_unix,
            peak_value_lamports: self.peak_value_lamports,
            last_value_lamports: self.last_value_lamports,
            status: self.status,
            sell_attempts: self.sell_attempts,
            exit_reason: self.exit_reason,
        }
    }

    fn from_record(r: PositionRecord) -> Self {
        // Rebuild the monotonic open time from wall-clock age.
        let age = (chrono::Utc::now().timestamp() - r.opened_at_unix).max(0) as u64;
        let now = Instant::now();
        let opened_at = now.checked_sub(Duration::from_secs(age)).unwrap_or(now);
        Self {
            pool: r.pool,
            token_amount: r.token_amount,
            cost_lamports: r.cost_lamports,
            opened_at,
            opened_at_unix: r.opened_at_unix,
            peak_value_lamports: r.peak_value_lamports,
            last_value_lamports: r.last_value_lamports,
            status: r.status,
            sell_attempts: r.sell_attempts,
            exit_reason: r.exit_reason,
            proceeds_lamports: None,
            venue: Venue::BondingCurve, // re-detected on the first tick
        }
    }
}

/// What [`PositionManager::restore`] did with each saved position.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct RestoreSummary {
    /// Resumed with the on-chain balance.
    pub resumed: usize,
    /// Balance was zero: sold or moved while the bot was down. Dropped.
    pub already_closed: usize,
    /// Balance couldn't be read; resumed with the saved amount.
    pub unverified: usize,
    /// Previously failed; kept for manual attention, not traded.
    pub failed: usize,
}

/// Events emitted for logging / alerting.
#[derive(Debug, Clone)]
pub enum PositionEvent {
    Opened {
        mint: Pubkey,
        tokens: u64,
        cost_lamports: u64,
    },
    Closed {
        mint: Pubkey,
        reason: ExitReason,
        cost_lamports: u64,
        proceeds_lamports: u64,
    },
    /// Bonding curve completed and the position now trades on PumpSwap.
    Migrated { mint: Pubkey },
    SellFailed {
        mint: Pubkey,
        attempt: u32,
        error: String,
        gave_up: bool,
    },
}

/// Tracks positions and sells them according to [`PositionConfig`].
pub struct PositionManager {
    cfg: PositionConfig,
    executor: Arc<dyn Executor>,
    positions: DashMap<Pubkey, Position>,
    events: Option<mpsc::UnboundedSender<PositionEvent>>,
    store: Option<PositionStore>,
    /// Serialises writes from concurrent tasks (buys spawn independently).
    save_lock: Mutex<()>,
}

impl PositionManager {
    pub fn new(cfg: PositionConfig, executor: Arc<dyn Executor>) -> Self {
        Self {
            cfg,
            executor,
            positions: DashMap::new(),
            events: None,
            store: None,
            save_lock: Mutex::new(()),
        }
    }

    /// Persist positions to `store` on every state change.
    pub fn with_store(mut self, store: PositionStore) -> Self {
        self.store = Some(store);
        self
    }

    /// Write the current snapshot. Closed positions aren't kept on disk.
    fn persist(&self) {
        let Some(store) = &self.store else { return };
        let _guard = self.save_lock.lock().unwrap_or_else(|e| e.into_inner());
        let records: Vec<PositionRecord> = self
            .positions
            .iter()
            .filter(|p| p.status != PositionStatus::Closed)
            .map(|p| p.to_record())
            .collect();
        if let Err(e) = store.save(&records) {
            error!(error = %e, path = %store.path().display(), "Failed to persist positions");
        }
    }

    /// Load saved positions and reconcile each against the wallet's actual
    /// token balance before resuming it:
    /// - zero balance: it was sold or moved while we were down, so drop it
    ///   (avoids double-selling)
    /// - non-zero: resume with the real balance
    /// - unreadable: resume with the saved amount and warn
    ///
    /// `Closing` positions are reset to `Open`; if their sell had landed,
    /// the balance check catches it.
    pub async fn restore(&self) -> Result<RestoreSummary> {
        let Some(store) = &self.store else {
            return Ok(RestoreSummary::default());
        };
        let records = store.load()?;
        let mut summary = RestoreSummary::default();
        for rec in records {
            let mut pos = Position::from_record(rec);
            let mint = pos.pool.token_mint;
            // Positions an older version gave up on because the curve
            // completed are sellable on PumpSwap now: manage them again.
            if pos.status == PositionStatus::Failed
                && pos.exit_reason == Some(ExitReason::CurveComplete)
            {
                info!(mint = %mint, "Reopening position previously failed on curve completion");
                pos.status = PositionStatus::Open;
                pos.exit_reason = None;
            }
            if pos.status == PositionStatus::Failed {
                warn!(mint = %mint, reason = ?pos.exit_reason, "Restored failed position; needs manual attention");
                summary.failed += 1;
                self.positions.insert(mint, pos);
                continue;
            }
            match self.executor.token_balance(&pos.pool).await {
                Ok(0) => {
                    info!(mint = %mint, "Saved position has no tokens on-chain; treating as closed");
                    summary.already_closed += 1;
                    continue;
                }
                Ok(balance) => {
                    if balance != pos.token_amount {
                        warn!(mint = %mint, saved = pos.token_amount, onchain = balance, "Position size differs on-chain; using on-chain balance");
                    }
                    pos.token_amount = balance;
                    summary.resumed += 1;
                }
                Err(e) => {
                    warn!(mint = %mint, error = %e, "Could not verify balance; resuming with saved amount");
                    summary.unverified += 1;
                }
            }
            pos.status = PositionStatus::Open;
            pos.sell_attempts = 0;
            info!(mint = %mint, tokens = pos.token_amount, cost = pos.cost_lamports, "Position restored");
            self.positions.insert(mint, pos);
        }
        // Rewrite so dropped positions disappear from disk.
        self.persist();
        Ok(summary)
    }

    /// Receive [`PositionEvent`]s on the returned channel.
    pub fn subscribe(&mut self) -> mpsc::UnboundedReceiver<PositionEvent> {
        let (tx, rx) = mpsc::unbounded_channel();
        self.events = Some(tx);
        rx
    }

    fn emit(&self, ev: PositionEvent) {
        if let Some(tx) = &self.events {
            let _ = tx.send(ev);
        }
    }

    /// Register a filled buy. Ignored if the buy failed or got no tokens.
    pub fn open(&self, pool: Pool, buy: &ExecutionResult) -> bool {
        let tokens = match buy.tokens_received {
            Some(t) if buy.success && t > 0 => t,
            _ => return false,
        };
        let mint = pool.token_mint;
        let cost = buy.sol_spent_lamports;
        info!(mint = %mint, tokens, cost_lamports = cost, "Position opened");
        self.positions.insert(
            mint,
            Position {
                pool,
                token_amount: tokens,
                cost_lamports: cost,
                opened_at: Instant::now(),
                opened_at_unix: chrono::Utc::now().timestamp(),
                peak_value_lamports: cost,
                last_value_lamports: cost,
                status: PositionStatus::Open,
                sell_attempts: 0,
                exit_reason: None,
                proceeds_lamports: None,
                venue: Venue::BondingCurve,
            },
        );
        self.persist();
        self.emit(PositionEvent::Opened {
            mint,
            tokens,
            cost_lamports: cost,
        });
        true
    }

    /// Snapshot of all tracked positions.
    pub fn positions(&self) -> Vec<Position> {
        self.positions.iter().map(|p| p.value().clone()).collect()
    }

    pub fn get(&self, mint: &Pubkey) -> Option<Position> {
        self.positions.get(mint).map(|p| p.clone())
    }

    pub fn open_count(&self) -> usize {
        self.positions
            .iter()
            .filter(|p| matches!(p.status, PositionStatus::Open | PositionStatus::Closing))
            .count()
    }

    /// Run until `shutdown` flips to `true`. On shutdown, open positions are
    /// left as-is (not dumped), so a restart doesn't panic-sell.
    pub async fn run(self: Arc<Self>, mut shutdown: watch::Receiver<bool>) {
        let mut tick = tokio::time::interval(Duration::from_millis(self.cfg.poll_interval_ms));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        info!(
            tp = self.cfg.take_profit_pct,
            sl = self.cfg.stop_loss_pct,
            trail = self.cfg.trailing_stop_pct,
            max_hold = self.cfg.max_hold_secs,
            "Position manager started"
        );
        loop {
            tokio::select! {
                _ = tick.tick() => self.tick().await,
                r = shutdown.changed() => {
                    if r.is_err() || *shutdown.borrow() {
                        info!(open = self.open_count(), "Position manager stopping");
                        return;
                    }
                }
            }
        }
    }

    /// Evaluate every open position once. Public for tests and manual driving.
    pub async fn tick(&self) {
        let open: Vec<Pubkey> = self
            .positions
            .iter()
            .filter(|p| p.status == PositionStatus::Open)
            .map(|p| *p.key())
            .collect();

        // Re-price concurrently; each position is independent.
        let futs = open.into_iter().map(|mint| self.check(mint));
        futures::future::join_all(futs).await;
    }

    async fn check(&self, mint: Pubkey) {
        let Some(pos) = self.get(&mint) else { return };

        let quote = match self.executor.quote_exit(&pos.pool, pos.token_amount).await {
            Ok(q) => q,
            Err(e) => {
                debug!(mint = %mint, error = %e, "Failed to price position, will retry");
                return;
            }
        };

        match quote.venue {
            Venue::AwaitingMigration => {
                // Nothing can trade it until the pool exists; hold and re-check.
                debug!(mint = %mint, "Curve complete, waiting for PumpSwap pool");
                return;
            }
            Venue::PumpSwap if pos.venue != Venue::PumpSwap => {
                info!(mint = %mint, "Position migrated to PumpSwap; managing it there");
                if let Some(mut p) = self.positions.get_mut(&mint) {
                    p.venue = Venue::PumpSwap;
                }
                self.emit(PositionEvent::Migrated { mint });
            }
            _ => {}
        }

        let value = quote.value_lamports;
        let peak = pos.peak_value_lamports.max(value);
        let held_secs = pos.opened_at.elapsed().as_secs();

        if let Some(mut p) = self.positions.get_mut(&mint) {
            p.last_value_lamports = value;
            p.peak_value_lamports = peak;
        }
        // The peak drives the trailing stop, so it must survive a restart.
        if peak > pos.peak_value_lamports {
            self.persist();
        }

        let mark = Mark {
            cost_lamports: pos.cost_lamports,
            value_lamports: value,
            peak_value_lamports: peak,
            held_secs,
        };
        debug!(
            mint = %mint,
            value,
            pnl_pct = rules::pct_change(pos.cost_lamports, value),
            held_secs,
            "Position marked"
        );

        if let Some(reason) = rules::evaluate(&self.cfg, &mark) {
            self.sell(&mint, reason).await;
        }
    }

    /// Close a position now, regardless of rules.
    pub async fn close(&self, mint: &Pubkey) -> Result<()> {
        if self.get(mint).is_some() {
            self.sell(mint, ExitReason::Manual).await;
        }
        Ok(())
    }

    async fn sell(&self, mint: &Pubkey, reason: ExitReason) {
        // Claim the position so concurrent ticks don't double-sell.
        let pos = {
            let Some(mut p) = self.positions.get_mut(mint) else { return };
            if p.status != PositionStatus::Open {
                return;
            }
            p.status = PositionStatus::Closing;
            p.sell_attempts += 1;
            p.clone()
        };
        // Record Closing before sending, so a crash mid-sell is reconciled on restart.
        self.persist();

        info!(mint = %mint, %reason, attempt = pos.sell_attempts, "Selling position");
        let result = self
            .executor
            .execute_sell(&pos.pool, pos.token_amount, self.cfg.sell_slippage)
            .await;

        let err = match result {
            Ok(r) if r.success => {
                self.finish(
                    mint,
                    reason,
                    Some(r.sol_spent_lamports),
                    PositionStatus::Closed,
                );
                return;
            }
            Ok(r) => r.error.unwrap_or_else(|| "unknown sell failure".to_string()),
            Err(e) => e.to_string(),
        };

        let gave_up = pos.sell_attempts >= self.cfg.max_sell_retries.max(1);
        error!(mint = %mint, attempt = pos.sell_attempts, gave_up, error = %err, "Sell failed");
        if let Some(mut p) = self.positions.get_mut(mint) {
            p.status = if gave_up {
                PositionStatus::Failed
            } else {
                PositionStatus::Open // retry on the next tick
            };
        }
        self.persist();
        self.emit(PositionEvent::SellFailed {
            mint: *mint,
            attempt: pos.sell_attempts,
            error: err,
            gave_up,
        });
    }

    fn finish(
        &self,
        mint: &Pubkey,
        reason: ExitReason,
        proceeds: Option<u64>,
        status: PositionStatus,
    ) {
        let cost = {
            let Some(mut p) = self.positions.get_mut(mint) else { return };
            p.status = status;
            p.exit_reason = Some(reason);
            p.proceeds_lamports = proceeds;
            p.cost_lamports
        };
        self.persist();
        if let Some(proceeds) = proceeds {
            info!(
                mint = %mint,
                %reason,
                cost_lamports = cost,
                proceeds_lamports = proceeds,
                pnl_pct = rules::pct_change(cost, proceeds),
                "Position closed"
            );
            self.emit(PositionEvent::Closed {
                mint: *mint,
                reason,
                cost_lamports: cost,
                proceeds_lamports: proceeds,
            });
        }
    }
}
