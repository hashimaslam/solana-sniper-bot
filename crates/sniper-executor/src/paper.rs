//! Paper trading: run the real bot against live mainnet without trading.
//!
//! [`PaperExecutor`] is an [`Executor`] that never signs or sends:
//!
//! - **Buys** build the exact transaction the live executor would (compute
//!   budget, ATA create, `buy_exact_quote_in_v3` with the live fee and block 0
//!   tax) and run it through mainnet `simulateTransaction` on behalf of a
//!   SOL-funded `sim_wallet`. The fill is the token balance the simulation
//!   leaves in that wallet's ATA, so slippage limits, fees and the curve state
//!   at that moment are all real. No private key is involved: signature
//!   verification is off.
//! - **Sells** can't be simulated, because the simulated buy never happened
//!   on-chain and nobody holds the tokens. They are filled at the exit quote
//!   at the moment the rule fires (the curve and PumpSwap models were checked
//!   against mainnet to the lamport).
//! - **Our own buy is applied to the live curve** before pricing (see
//!   [`BondingCurveState::with_phantom_buy`]). Without it, every coin whose
//!   other buyers sell out reads as worth ~0 to us, when in reality our SOL
//!   would still be in the curve. After migration our SOL is part of the
//!   pool the program built, so PumpSwap quotes are used as-is.
//! - **Prices and balances** come from live mainnet (curve and pool reads),
//!   and token balances from a local ledger of paper fills.
//!
//! Every fill is recorded in a [`PaperJournal`] for the end-of-run report.

use async_trait::async_trait;
use solana_account_decoder::UiAccountEncoding;
use solana_client::nonblocking::rpc_client::RpcClient;
use solana_client::rpc_config::{RpcSimulateTransactionAccountsConfig, RpcSimulateTransactionConfig};
use solana_sdk::compute_budget::ComputeBudgetInstruction;
use solana_sdk::message::Message;
use solana_sdk::pubkey::Pubkey;
use solana_sdk::signature::{Keypair, Signature};
use solana_sdk::transaction::Transaction;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tracing::{info, warn};

use sniper_core::{config::ExecutionConfig, BondingCurveState, Error, ExecutionResult, Pool, Result};
use std::str::FromStr;

use crate::pump_fun::{self, PumpFunExecutor};
use crate::transaction::{Executor, ExitQuote, Venue};

/// One simulated buy.
#[derive(Debug, Clone, serde::Serialize)]
pub struct PaperBuy {
    pub mint: String,
    /// Slot the coin was created in (from the curve).
    pub created_slot: u64,
    /// Slot mainnet simulated our buy at.
    pub sim_slot: u64,
    pub quote_in_lamports: u64,
    /// What our model expected (with the fee we priced in).
    pub expected_tokens: u64,
    pub min_tokens_out: u64,
    /// What the simulation actually delivered (None if it failed).
    pub tokens: Option<u64>,
    pub fee_bps: u64,
    /// Our entry price over the coin's launch price (1.0 = creation-slot price).
    pub entry_vs_launch_price: f64,
    pub compute_units: Option<u64>,
    pub error: Option<String>,
}

/// One paper sell.
#[derive(Debug, Clone, serde::Serialize)]
pub struct PaperSell {
    pub mint: String,
    pub tokens: u64,
    pub venue: String,
    pub proceeds_lamports: u64,
    pub error: Option<String>,
}

/// Everything the paper executor did, for the report.
#[derive(Debug, Default, Clone, serde::Serialize)]
pub struct PaperJournal {
    pub buys: Vec<PaperBuy>,
    pub sells: Vec<PaperSell>,
}

/// An executor that simulates buys on mainnet and fills sells at live quotes.
pub struct PaperExecutor {
    rpc: Arc<RpcClient>,
    /// Read-only use only: curve/pool reads, fee and tax lookups.
    live: PumpFunExecutor,
    sim_wallet: Pubkey,
    config: ExecutionConfig,
    /// Paper token balances by mint.
    ledger: Mutex<HashMap<Pubkey, u64>>,
    /// Our simulated buys that the live curve doesn't contain:
    /// mint -> (lamports into the curve, tokens out).
    phantom: Mutex<HashMap<Pubkey, (u64, u64)>>,
    journal: Mutex<PaperJournal>,
}

impl PaperExecutor {
    /// `sim_wallet` must be a system account holding more SOL than any buy
    /// (plus rent and fees); it never signs anything.
    pub fn new(rpc: Arc<RpcClient>, sim_wallet: Pubkey, config: ExecutionConfig) -> Self {
        // A throwaway key: the live executor is only used for reads, and a
        // random key is never a coin's tax-exempt creator, like our real wallet.
        let live = PumpFunExecutor::new(rpc.clone(), Arc::new(Keypair::new()), config.clone());
        Self {
            rpc,
            live,
            sim_wallet,
            config,
            ledger: Mutex::new(HashMap::new()),
            phantom: Mutex::new(HashMap::new()),
            journal: Mutex::new(PaperJournal::default()),
        }
    }

    /// Snapshot of every fill so far.
    pub fn journal(&self) -> PaperJournal {
        self.journal.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Network fee a real send would pay per transaction (base + priority).
    pub fn tx_fee_lamports(&self) -> u64 {
        5_000 + self.config.priority_fee_microlamports * self.config.compute_unit_limit as u64 / 1_000_000
    }

    /// Live curve with our simulated buy applied.
    async fn curve_with_us(&self, pool: &Pool) -> Result<BondingCurveState> {
        let curve = self.live.curve_state(pool).await?;
        let ph = self.phantom.lock().unwrap_or_else(|e| e.into_inner()).get(&pool.token_mint).copied();
        Ok(match ph {
            Some((sol, tokens)) if !curve.complete => curve.with_phantom_buy(sol, tokens),
            _ => curve,
        })
    }

    /// Exit quote that includes our own buy in the curve.
    async fn quote(&self, pool: &Pool, tokens: u64) -> Result<ExitQuote> {
        let curve = self.curve_with_us(pool).await?;
        if curve.complete {
            return self.live.quote_exit(pool, tokens).await;
        }
        Ok(ExitQuote {
            venue: Venue::BondingCurve,
            value_lamports: curve.sell_quote(tokens, sniper_core::curve::DEFAULT_FEE_BPS),
        })
    }

    fn record_buy(&self, b: PaperBuy) {
        self.journal.lock().unwrap_or_else(|e| e.into_inner()).buys.push(b);
    }

    fn record_sell(&self, s: PaperSell) {
        self.journal.lock().unwrap_or_else(|e| e.into_inner()).sells.push(s);
    }

    /// Simulate `ixs` paid by the sim wallet; returns (slot, err, units, token
    /// amount in `watch` afterwards).
    async fn simulate(
        &self,
        ixs: &[solana_sdk::instruction::Instruction],
        watch: Pubkey,
    ) -> Result<(u64, Option<String>, Option<u64>, Option<u64>)> {
        let tx = Transaction::new_unsigned(Message::new(ixs, Some(&self.sim_wallet)));
        let sim = self
            .rpc
            .simulate_transaction_with_config(
                &tx,
                RpcSimulateTransactionConfig {
                    sig_verify: false,
                    replace_recent_blockhash: true,
                    commitment: Some(self.rpc.commitment()),
                    accounts: Some(RpcSimulateTransactionAccountsConfig {
                        encoding: Some(UiAccountEncoding::Base64),
                        addresses: vec![watch.to_string()],
                    }),
                    ..Default::default()
                },
            )
            .await
            .map_err(|e| Error::Rpc(format!("simulateTransaction: {}", e)))?;
        let v = sim.value;
        let err = v.err.map(|e| {
            // Surface the program's own error message when there is one.
            let why = v
                .logs
                .as_deref()
                .unwrap_or_default()
                .iter()
                .rev()
                .find(|l| l.contains("Error Message") || l.contains("failed"))
                .cloned()
                .unwrap_or_default();
            format!("{:?} {}", e, why).trim().to_string()
        });
        let amount = v
            .accounts
            .and_then(|a| a.into_iter().next().flatten())
            .and_then(|a| a.data.decode())
            .and_then(|d| d.get(64..72).map(|b| u64::from_le_bytes(b.try_into().expect("8 bytes"))));
        Ok((sim.context.slot, err, v.units_consumed, amount))
    }
}

/// Price paid per token relative to a fresh curve's price.
fn entry_vs_launch(quote_in: u64, tokens: u64) -> f64 {
    let launch = BondingCurveState::initial();
    let launch_price = launch.virtual_sol_reserves as f64 / launch.virtual_token_reserves as f64;
    if tokens == 0 {
        return f64::INFINITY;
    }
    (quote_in as f64 / tokens as f64) / launch_price
}

#[async_trait]
impl Executor for PaperExecutor {
    async fn execute_buy(&self, pool: &Pool, amount_sol: f64, slippage: f64) -> Result<ExecutionResult> {
        let start = Instant::now();
        let curve = self.live.curve_state(pool).await?;
        pump_fun::check_tradeable(&curve)?;
        let fee_bps = self.live.buy_fee_bps(&curve).await;
        let (quote_in, expected, min_tokens_out) =
            pump_fun::buy_params_with_fee(&curve, amount_sol, slippage, fee_bps);

        // Exactly what the live executor sends (its random buyback recipient
        // and Jito tip aside), with the sim wallet as the user.
        let ata = spl_associated_token_account::get_associated_token_address_with_program_id(
            &self.sim_wallet,
            &pool.token_mint,
            &pool.token_program(),
        );
        let ixs = vec![
            ComputeBudgetInstruction::set_compute_unit_limit(self.config.compute_unit_limit),
            ComputeBudgetInstruction::set_compute_unit_price(self.config.priority_fee_microlamports),
            spl_associated_token_account::instruction::create_associated_token_account_idempotent(
                &self.sim_wallet,
                &self.sim_wallet,
                &pool.token_mint,
                &pool.token_program(),
            ),
            pump_fun::build_buy_instruction(
                &self.sim_wallet,
                pool,
                quote_in,
                min_tokens_out,
                Pubkey::from_str(pump_fun::BUYBACK_FEE_RECIPIENTS[0]).expect("valid pubkey"),
            )?,
        ];
        let (sim_slot, err, units, after) = self.simulate(&ixs, ata).await?;
        // The sim wallet doesn't hold these coins, so the balance is the fill.
        let tokens = if err.is_none() { after } else { None };

        self.record_buy(PaperBuy {
            mint: pool.token_mint.to_string(),
            created_slot: curve.created_at_slot,
            sim_slot,
            quote_in_lamports: quote_in,
            expected_tokens: expected,
            min_tokens_out,
            tokens,
            fee_bps,
            entry_vs_launch_price: entry_vs_launch(quote_in, tokens.unwrap_or(expected)),
            compute_units: units,
            error: err.clone(),
        });

        let latency_ms = start.elapsed().as_millis() as u64;
        match (tokens, err) {
            (Some(t), None) => {
                info!(
                    mint = %pool.token_mint,
                    tokens = t,
                    expected,
                    lag_slots = sim_slot.saturating_sub(curve.created_at_slot),
                    "[paper] buy filled (mainnet simulation)"
                );
                self.ledger.lock().unwrap_or_else(|e| e.into_inner()).insert(pool.token_mint, t);
                self.phantom
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(pool.token_mint, (BondingCurveState::buy_net_sol(quote_in, fee_bps), t));
                Ok(ExecutionResult {
                    signature: Signature::new_unique(),
                    success: true,
                    tokens_received: Some(t),
                    sol_spent_lamports: quote_in,
                    latency_ms,
                    error: None,
                    confirmed_slot: Some(sim_slot),
                })
            }
            (_, err) => {
                let e = err.unwrap_or_else(|| "simulation returned no token account".into());
                warn!(mint = %pool.token_mint, error = %e, "[paper] buy failed in simulation");
                Ok(ExecutionResult {
                    signature: Signature::default(),
                    success: false,
                    tokens_received: None,
                    sol_spent_lamports: 0,
                    latency_ms,
                    error: Some(e),
                    confirmed_slot: None,
                })
            }
        }
    }

    async fn execute_sell(&self, pool: &Pool, token_amount: u64, _slippage: f64) -> Result<ExecutionResult> {
        let start = Instant::now();
        let q = self.quote(pool, token_amount).await?;
        let (success, error) = match q.venue {
            Venue::AwaitingMigration => (false, Some("Curve complete; PumpSwap pool not created yet".to_string())),
            _ => (true, None),
        };
        self.record_sell(PaperSell {
            mint: pool.token_mint.to_string(),
            tokens: token_amount,
            venue: format!("{:?}", q.venue),
            proceeds_lamports: if success { q.value_lamports } else { 0 },
            error: error.clone(),
        });
        if success {
            info!(mint = %pool.token_mint, proceeds = q.value_lamports, venue = ?q.venue, "[paper] sell filled at live quote");
            self.ledger.lock().unwrap_or_else(|e| e.into_inner()).remove(&pool.token_mint);
            self.phantom.lock().unwrap_or_else(|e| e.into_inner()).remove(&pool.token_mint);
        }
        Ok(ExecutionResult {
            signature: if success { Signature::new_unique() } else { Signature::default() },
            success,
            tokens_received: None,
            sol_spent_lamports: if success { q.value_lamports } else { 0 },
            latency_ms: start.elapsed().as_millis() as u64,
            error,
            confirmed_slot: None,
        })
    }

    async fn curve_state(&self, pool: &Pool) -> Result<BondingCurveState> {
        self.curve_with_us(pool).await
    }

    async fn quote_exit(&self, pool: &Pool, tokens: u64) -> Result<ExitQuote> {
        self.quote(pool, tokens).await
    }

    async fn token_balance(&self, pool: &Pool) -> Result<u64> {
        Ok(self
            .ledger
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&pool.token_mint)
            .copied()
            .unwrap_or(0))
    }

    async fn simulate(&self, pool: &Pool, amount_sol: f64, slippage: f64) -> Result<()> {
        self.execute_buy(pool, amount_sol, slippage).await.map(|_| ())
    }

    fn name(&self) -> &'static str {
        "paper"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entry_price_relative_to_launch() {
        let c = BondingCurveState::initial();
        // Buying a tiny amount on a fresh curve pays ~the launch price (+ fee).
        let sol = 1_000_000;
        let tokens = c.buy_quote(sol, 0);
        let r = entry_vs_launch(sol, tokens);
        assert!((1.0..1.001).contains(&r), "{r}");
        // Paying twice as much per token is 2x.
        assert!((entry_vs_launch(2 * sol, tokens) - 2.0 * r).abs() < 1e-9);
        assert!(entry_vs_launch(1, 0).is_infinite());
    }

    #[test]
    fn tx_fee_includes_priority() {
        let cfg = ExecutionConfig {
            priority_fee_microlamports: 100_000,
            compute_unit_limit: 200_000,
            ..Default::default()
        };
        let p = PaperExecutor::new(
            Arc::new(RpcClient::new("http://localhost:1".into())),
            Pubkey::new_unique(),
            cfg,
        );
        assert_eq!(p.tx_fee_lamports(), 5_000 + 20_000);
    }

}
