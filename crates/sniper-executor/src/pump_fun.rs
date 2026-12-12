//! pump.fun executor implementation.
//!
//! Builds and executes buy/sell transactions against pump.fun bonding curves.
//! Pricing uses the live curve state (falling back to launch reserves when the
//! account isn't visible yet), and submission goes through a pluggable
//! [`TxSender`] so Jito bundles can be swapped in.
//!
//! NOTE: account layouts below follow the original pump.fun IDL. pump.fun has
//! added accounts over time (creator vault, volume accumulators); verify the
//! layout against the current IDL before trading real funds.

use solana_client::nonblocking::rpc_client::RpcClient;
use solana_sdk::{
    instruction::{AccountMeta, Instruction},
    pubkey::Pubkey,
    signature::{Keypair, Signature},
    signer::Signer,
    transaction::Transaction,
};
use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{debug, error, info, warn};

use sniper_core::{
    amm::{self, AmmFeeTiers, AmmFees, AmmPoolState, AmmReserves, AmmSellQuote},
    config::ExecutionConfig,
    curve::{self, BondingCurveState},
    programs, Error, ExecutionResult, Pool, Result,
};

use crate::sender::{RpcSender, TxSender};
use crate::pump_amm;
use crate::transaction::{Executor, ExitQuote, TransactionBuilder, Venue};

/// Instruction discriminators (current IDL).
pub mod discriminators {
    /// `buy_exact_quote_in_v3(spendable_quote_in, min_tokens_out, partial_fill)`
    pub const BUY_EXACT_QUOTE_IN_V3: [u8; 8] = [225, 247, 80, 30, 213, 179, 132, 136];
    /// `sell_v3(amount, min_sol_output)`
    pub const SELL_V3: [u8; 8] = [28, 146, 222, 119, 38, 196, 105, 213];
}

/// Pump Fees program.
pub const FEE_PROGRAM: &str = "pfeeUxB6jkeY1Hxd7CsFCAjcbHA9rWtchMGdZ6VojVZ";

/// Buyback fee recipients. v3 trades on SOL-paired coins pass one of these
/// wallets directly. Source: pump-public-docs FEE_RECIPIENTS.md.
pub const BUYBACK_FEE_RECIPIENTS: [&str; 8] = [
    "5YxQFdt3Tr9zJLvkFccqXVUwhdTWJQc1fFg2YPbxvxeD",
    "9M4giFFMxmFGXtc3feFzRai56WbBqehoSeRE5GK7gf7",
    "GXPFM2caqTtQYC2cJ5yJRi9VDkpsYZXzYdwYpGnLmtDL",
    "3BpXnfJaUTiwXnJNe7Ej1rcbzqTTQUvLShZaWazebsVR",
    "5cjcW9wExnJJiqgLjq7DEG75Pm6JBgE1hNv4B2vHXUW6",
    "EHAAiTxcdDwQ3U4bU6YcMsQGaekdzLS3B5SmYo46kJtL",
    "5eHhjP8JaYkz83CWwvGU2uMUXefd3AazWGx4gpcuEEYD",
    "A7hAgCzFw14fejgCp387JUJRMNyz4j89JKnhtKU8piqW",
];

fn pk(s: &str) -> Pubkey {
    Pubkey::from_str(s).expect("valid const pubkey")
}

fn random_buyback_recipient() -> Pubkey {
    use rand::seq::SliceRandom;
    pk(BUYBACK_FEE_RECIPIENTS
        .choose(&mut rand::thread_rng())
        .expect("non-empty"))
}

/// The 17 accounts shared by `buy_v3`, `buy_exact_quote_in_v3` and `sell_v3`,
/// for a SOL-paired coin.
///
/// Layout verified against mainnet `sell_v3` transaction
/// 2eyyahVtB6SP8dLgjvmePYXo5H9xCgmW2DamMJ4Lo73uf3QMRtuLGmjd4sZnzgWp9PXyMZ7QgDA8o43WTw9yF4LW
/// (see the `matches_mainnet_sell_v3_accounts` test).
pub fn v3_accounts(user: &Pubkey, pool: &Pool, buyback_recipient: Pubkey) -> Result<Vec<AccountMeta>> {
    let program = *programs::PUMP_FUN_PROGRAM;
    let mint = pool.token_mint;
    let bonding_curve = pool
        .bonding_curve
        .ok_or_else(|| Error::Execution("No bonding curve address".to_string()))?;
    let base_token_program = pool.token_program();
    let quote_mint = *programs::WSOL_MINT;
    let quote_token_program = *programs::TOKEN_PROGRAM;
    let ata = spl_associated_token_account::get_associated_token_address_with_program_id;
    let fee_program = pk(FEE_PROGRAM);

    Ok(vec![
        AccountMeta::new_readonly(Pubkey::find_program_address(&[b"global"], &program).0, false),
        AccountMeta::new_readonly(mint, false),
        AccountMeta::new_readonly(quote_mint, false),
        AccountMeta::new_readonly(base_token_program, false),
        AccountMeta::new_readonly(quote_token_program, false),
        AccountMeta::new(bonding_curve, false),
        AccountMeta::new(ata(&bonding_curve, &mint, &base_token_program), false),
        // Not used for SOL-paired coins, but must be the derived address.
        AccountMeta::new(ata(&bonding_curve, &quote_mint, &quote_token_program), false),
        AccountMeta::new(*user, true),
        AccountMeta::new(ata(user, &mint, &base_token_program), false),
        AccountMeta::new(ata(user, &quote_mint, &quote_token_program), false),
        AccountMeta::new(
            Pubkey::find_program_address(&[b"user_volume_accumulator", user.as_ref()], &program).0,
            false,
        ),
        AccountMeta::new_readonly(
            Pubkey::find_program_address(&[b"fee_config", program.as_ref()], &fee_program).0,
            false,
        ),
        AccountMeta::new(buyback_recipient, false),
        AccountMeta::new_readonly(*programs::SYSTEM_PROGRAM, false),
        AccountMeta::new_readonly(
            Pubkey::find_program_address(&[b"__event_authority"], &program).0,
            false,
        ),
        AccountMeta::new_readonly(program, false),
    ])
}

/// Build `buy_exact_quote_in_v3`: spend exactly `quote_in` lamports (fees
/// included), require at least `min_tokens_out`.
pub fn build_buy_instruction(
    user: &Pubkey,
    pool: &Pool,
    quote_in: u64,
    min_tokens_out: u64,
    buyback_recipient: Pubkey,
) -> Result<Instruction> {
    let mut data = discriminators::BUY_EXACT_QUOTE_IN_V3.to_vec();
    data.extend_from_slice(&quote_in.to_le_bytes());
    data.extend_from_slice(&min_tokens_out.to_le_bytes());
    // partial_fill: OptionBool = Some(false). Only matters for mayhem coins,
    // where `false` makes an over-sized buy fail instead of partially fill.
    data.extend_from_slice(&[1, 0]);
    Ok(Instruction {
        program_id: *programs::PUMP_FUN_PROGRAM,
        accounts: v3_accounts(user, pool, buyback_recipient)?,
        data,
    })
}

/// Build `sell_v3`.
pub fn build_sell_instruction(
    user: &Pubkey,
    pool: &Pool,
    token_amount: u64,
    min_sol_output: u64,
    buyback_recipient: Pubkey,
) -> Result<Instruction> {
    let mut data = discriminators::SELL_V3.to_vec();
    data.extend_from_slice(&token_amount.to_le_bytes());
    data.extend_from_slice(&min_sol_output.to_le_bytes());
    Ok(Instruction {
        program_id: *programs::PUMP_FUN_PROGRAM,
        accounts: v3_accounts(user, pool, buyback_recipient)?,
        data,
    })
}

/// Compute `(quote_in, expected_tokens, min_tokens_out)` for spending `sol_amount`.
pub fn buy_params(curve: &BondingCurveState, sol_amount: f64, slippage: f64) -> (u64, u64, u64) {
    buy_params_with_fee(curve, sol_amount, slippage, curve::DEFAULT_FEE_BPS)
}

/// [`buy_params`] with an explicit fee (e.g. including the block 0 tax).
pub fn buy_params_with_fee(
    curve: &BondingCurveState,
    sol_amount: f64,
    slippage: f64,
    fee_bps: u64,
) -> (u64, u64, u64) {
    let quote_in = (sol_amount * 1e9) as u64;
    let expected = curve.buy_quote(quote_in, fee_bps);
    (quote_in, expected, curve::with_slippage_down(expected, slippage))
}

/// Compute `min_sol_output` for selling `tokens`.
pub fn sell_params(curve: &BondingCurveState, tokens: u64, slippage: f64) -> u64 {
    curve::with_slippage_down(curve.sell_quote(tokens, curve::DEFAULT_FEE_BPS), slippage)
}

/// Refuse curves this executor can't trade correctly.
pub fn check_tradeable(curve: &BondingCurveState) -> Result<()> {
    if curve.complete {
        return Err(Error::Execution("Bonding curve complete".into()));
    }
    if !curve.is_sol_quoted() {
        return Err(Error::Execution("Curve is not SOL-quoted".into()));
    }
    if curve.is_cashback_coin {
        // v3 trades fail with CashbackCoinNotSupported (6094) on these.
        return Err(Error::Execution("Cashback coins are not supported".into()));
    }
    Ok(())
}

/// Everything needed to price and sell on a PumpSwap pool.
#[derive(Clone)]
pub struct AmmMarket {
    pub address: Pubkey,
    pub state: AmmPoolState,
    pub reserves: AmmReserves,
    pub tiers: AmmFeeTiers,
}

impl AmmMarket {
    /// Fees for this pool: market-cap tier for canonical pump pools, flat otherwise.
    pub fn fees(&self) -> AmmFees {
        if self.state.creator == pump_amm::pool_authority(&self.state.base_mint) {
            self.tiers.for_market_cap(self.reserves.market_cap())
        } else {
            self.tiers.flat
        }
    }

    pub fn sell(&self, tokens: u64) -> AmmSellQuote {
        amm::sell_quote(
            &self.reserves,
            self.fees(),
            self.state.coin_creator != Pubkey::default(),
            tokens,
        )
    }
}

/// pump.fun executor for buying and selling tokens.
pub struct PumpFunExecutor {
    rpc_client: Arc<RpcClient>,
    wallet: Arc<Keypair>,
    config: ExecutionConfig,
    sender: Arc<dyn TxSender>,
    /// Cached `Global::block0_tax_bps` and when it was read.
    block0_tax: std::sync::Mutex<Option<(u64, Instant)>>,
}

impl PumpFunExecutor {
    /// Create a new pump.fun executor that sends through plain RPC.
    pub fn new(rpc_client: Arc<RpcClient>, wallet: Arc<Keypair>, config: ExecutionConfig) -> Self {
        let sender = Arc::new(RpcSender::new(rpc_client.clone()));
        Self {
            rpc_client,
            wallet,
            config,
            sender,
            block0_tax: std::sync::Mutex::new(None),
        }
    }

    /// Replace the transaction sender (e.g. with a Jito bundle sender).
    pub fn with_sender(mut self, sender: Arc<dyn TxSender>) -> Self {
        self.sender = sender;
        self
    }

    /// Wallet public key.
    pub fn wallet(&self) -> Pubkey {
        self.wallet.pubkey()
    }

    /// v3 trades require the user's token account to exist. Idempotent, so
    /// it never fails if the ATA exists and saves an RPC lookup.
    fn create_ata_instruction(&self, pool: &Pool) -> Instruction {
        spl_associated_token_account::instruction::create_associated_token_account_idempotent(
            &self.wallet.pubkey(),
            &self.wallet.pubkey(),
            &pool.token_mint,
            &pool.token_program(),
        )
    }

    /// Actual token balance held after a fill (falls back to `fallback`).
    async fn balance_or(&self, pool: &Pool, fallback: u64) -> u64 {
        match Executor::token_balance(self, pool).await {
            Ok(b) if b > 0 => b,
            Ok(_) => fallback, // fill not visible yet at this commitment
            Err(e) => {
                warn!(error = %e, "Could not read token balance, using quoted amount");
                fallback
            }
        }
    }

    async fn build_tx(&self, mut instructions: Vec<Instruction>) -> Result<Transaction> {
        instructions.extend(self.sender.extra_instructions(&self.wallet.pubkey()));
        let blockhash = self
            .rpc_client
            .get_latest_blockhash()
            .await
            .map_err(|e| Error::Rpc(format!("Failed to get blockhash: {}", e)))?;
        let mut b = TransactionBuilder::new(self.config.clone())
            .fee_payer(self.wallet.pubkey())
            .instructions(instructions)
            .signer(self.wallet.clone());
        if self.sender.skip_priority_fee() {
            b = b.without_priority_fee();
        }
        b.build(blockhash)
    }

    /// Fee for our buy, including the block 0 tax when we're buying in the
    /// coin's creation slot. Snipes are exactly the trades that pay it.
    /// The tax is read live (pump.fun can change it) and cached for a minute.
    async fn buy_fee_bps(&self, curve: &BondingCurveState) -> u64 {
        if curve.created_at_slot == 0 {
            return curve::DEFAULT_FEE_BPS;
        }
        let tax = {
            let cached = *self.block0_tax.lock().unwrap_or_else(|e| e.into_inner());
            match cached {
                Some((bps, at)) if at.elapsed() < Duration::from_secs(60) => bps,
                _ => {
                    let global = Pubkey::find_program_address(&[b"global"], &programs::PUMP_FUN_PROGRAM).0;
                    match self.rpc_client.get_account(&global).await {
                        Ok(a) => {
                            let bps = curve::block0_tax_bps(&a.data);
                            *self.block0_tax.lock().unwrap_or_else(|e| e.into_inner()) = Some((bps, Instant::now()));
                            bps
                        }
                        // Unknown: assume the last value we saw, else 100 bps
                        // (the live rate when this was written) to stay safe.
                        Err(_) => cached.map(|(b, _)| b).unwrap_or(100),
                    }
                }
            }
        };
        let slot = self.rpc_client.get_slot().await.unwrap_or(0);
        // We usually land in the creation slot or the one after. Quote with the
        // tax if there's any chance we land in it: an over-estimated fee only
        // lowers min_tokens_out a little, an under-estimated one fails the buy.
        let landing_slot = slot.min(curve.created_at_slot);
        curve.fee_bps_for(&self.wallet.pubkey().to_bytes(), landing_slot, tax)
    }

    /// Live state of the mint's canonical PumpSwap pool, or `None` if the
    /// pool doesn't exist yet (curve complete, migration pending).
    async fn amm_market(&self, pool: &Pool) -> Result<Option<AmmMarket>> {
        let pool_addr = pump_amm::canonical_pool(&pool.token_mint);
        let fee_cfg = pump_amm::amm_fee_config();
        let accts = self
            .rpc_client
            .get_multiple_accounts(&[pool_addr, fee_cfg, pool.token_mint])
            .await
            .map_err(|e| Error::Rpc(format!("Failed to fetch PumpSwap pool: {}", e)))?;
        let (Some(pool_acct), Some(fee_acct), Some(mint_acct)) = (&accts[0], &accts[1], &accts[2]) else {
            return Ok(None);
        };
        let state = AmmPoolState::from_account_data(&pool_acct.data)?;
        let vaults = self
            .rpc_client
            .get_multiple_accounts(&[state.pool_base_token_account, state.pool_quote_token_account])
            .await
            .map_err(|e| Error::Rpc(format!("Failed to fetch PumpSwap vaults: {}", e)))?;
        let amount = |a: &Option<solana_sdk::account::Account>| -> Result<u64> {
            let d = &a.as_ref().ok_or_else(|| Error::Rpc("PumpSwap vault missing".into()))?.data;
            d.get(64..72)
                .map(|b| u64::from_le_bytes(b.try_into().expect("8 bytes")))
                .ok_or_else(|| Error::Decode("vault too short".into()))
        };
        let supply = mint_acct
            .data
            .get(36..44)
            .map(|b| u64::from_le_bytes(b.try_into().expect("8 bytes")))
            .ok_or_else(|| Error::Decode("mint too short".into()))?;
        Ok(Some(AmmMarket {
            address: pool_addr,
            state,
            reserves: AmmReserves {
                base: amount(&vaults[0])?,
                quote_vault: amount(&vaults[1])?,
                virtual_quote_reserves: state.virtual_quote_reserves,
                base_supply: supply,
            },
            tiers: AmmFeeTiers::from_account_data(&fee_acct.data)?,
        }))
    }

    async fn execute_amm_sell(
        &self,
        pool: &Pool,
        token_amount: u64,
        slippage: f64,
        start: Instant,
    ) -> Result<ExecutionResult> {
        let Some(m) = self.amm_market(pool).await? else {
            return Ok(Self::failed(
                start,
                Signature::default(),
                "Curve complete; PumpSwap pool not created yet".into(),
            ));
        };
        if m.state.is_cashback_coin {
            // sell_v2 fails with CashbackCoinNotSupported (6079) on these.
            return Err(Error::Execution("Cashback coin pools are not supported".into()));
        }
        let quote = m.sell(token_amount);
        let min_out = curve::with_slippage_down(quote.net, slippage);
        info!(
            mint = %pool.token_mint,
            pool = %m.address,
            token_amount,
            expected = quote.net,
            min_out,
            "Executing PumpSwap sell"
        );
        // Only unwrap to native SOL if we're creating the WSOL account now;
        // closing a pre-existing one would unwrap the wallet's own WSOL too.
        let wsol_ata = spl_associated_token_account::get_associated_token_address(
            &self.wallet.pubkey(),
            &programs::WSOL_MINT,
        );
        let wsol_existed = self
            .rpc_client
            .get_account_with_commitment(&wsol_ata, self.rpc_client.commitment())
            .await
            .map(|r| r.value.is_some())
            .unwrap_or(true); // unsure: don't close
        if wsol_existed {
            warn!("Wallet already has a WSOL account; PumpSwap proceeds will stay as WSOL");
        }
        let ixs = pump_amm::sell_v2_with_unwrap(
            &self.wallet.pubkey(),
            &m.address,
            &m.state,
            &pool.token_program(),
            token_amount,
            min_out,
            &random_buyback_recipient(),
            !wsol_existed,
        )?;
        let tx = self.build_tx(ixs).await?;
        Ok(match self.submit(&tx, start).await {
            Ok((signature, slot)) => ExecutionResult {
                signature,
                success: true,
                tokens_received: None,
                sol_spent_lamports: min_out,
                latency_ms: start.elapsed().as_millis() as u64,
                error: None,
                confirmed_slot: Some(slot),
            },
            Err((sig, e)) => Self::failed(start, sig, e),
        })
    }

    fn failed(start: Instant, signature: Signature, err: String) -> ExecutionResult {
        ExecutionResult {
            signature,
            success: false,
            tokens_received: None,
            sol_spent_lamports: 0,
            latency_ms: start.elapsed().as_millis() as u64,
            error: Some(err),
            confirmed_slot: None,
        }
    }

    /// Simulate (if configured), send, and poll for confirmation.
    async fn submit(
        &self,
        tx: &Transaction,
        start: Instant,
    ) -> std::result::Result<(Signature, u64), (Signature, String)> {
        if self.config.simulate_first {
            match self.rpc_client.simulate_transaction(tx).await {
                Ok(sim) => {
                    if let Some(err) = sim.value.err {
                        error!(error = ?err, logs = ?sim.value.logs, "Simulation failed");
                        return Err((
                            Signature::default(),
                            format!("Simulation failed: {:?}", err),
                        ));
                    }
                    debug!(units = sim.value.units_consumed, "Simulation ok");
                }
                Err(e) => warn!(error = %e, "Simulation request failed, sending anyway"),
            }
        }

        let signature = match self.sender.send(tx).await {
            Ok(s) => s,
            Err(e) => return Err((Signature::default(), format!("Send failed: {}", e))),
        };
        info!(signature = %signature, sender = self.sender.name(), "Transaction sent");

        // Poll every 500ms for ~ max_retries * 2 seconds.
        let attempts = self.config.max_retries.max(1) * 4;
        for _ in 0..attempts {
            match self.rpc_client.get_signature_statuses(&[signature]).await {
                Ok(resp) => {
                    if let Some(Some(status)) = resp.value.first() {
                        if let Some(err) = &status.err {
                            return Err((signature, format!("Transaction error: {:?}", err)));
                        }
                        if status.satisfies_commitment(self.rpc_client.commitment()) {
                            info!(
                                signature = %signature,
                                slot = status.slot,
                                latency_ms = start.elapsed().as_millis() as u64,
                                "Transaction confirmed"
                            );
                            return Ok((signature, status.slot));
                        }
                    }
                }
                Err(e) => warn!(error = %e, "get_signature_statuses failed"),
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        Err((signature, "Confirmation timeout".to_string()))
    }

    /// Fetch the curve, or fall back to launch reserves if it isn't visible yet.
    async fn curve_or_initial(&self, pool: &Pool) -> BondingCurveState {
        match self.curve_state(pool).await {
            Ok(c) => c,
            Err(e) => {
                debug!(error = %e, "Curve not readable, assuming fresh launch reserves");
                BondingCurveState::initial()
            }
        }
    }
}

#[async_trait::async_trait]
impl Executor for PumpFunExecutor {
    async fn execute_buy(
        &self,
        pool: &Pool,
        amount_sol: f64,
        slippage: f64,
    ) -> Result<ExecutionResult> {
        let start = Instant::now();
        let curve = self.curve_or_initial(pool).await;
        if let Err(e) = check_tradeable(&curve) {
            return Ok(Self::failed(start, Signature::default(), e.to_string()));
        }
        let fee_bps = self.buy_fee_bps(&curve).await;
        let (quote_in, expected, min_tokens_out) =
            buy_params_with_fee(&curve, amount_sol, slippage, fee_bps);
        info!(
            mint = %pool.token_mint,
            quote_in,
            expected_tokens = expected,
            min_tokens_out,
            fee_bps,
            "Executing pump.fun buy"
        );

        let ixs = vec![
            self.create_ata_instruction(pool),
            build_buy_instruction(
                &self.wallet.pubkey(),
                pool,
                quote_in,
                min_tokens_out,
                random_buyback_recipient(),
            )?,
        ];
        let tx = self.build_tx(ixs).await?;

        Ok(match self.submit(&tx, start).await {
            Ok((signature, slot)) => {
                // Sell what we actually hold, not the quote.
                let tokens = self.balance_or(pool, min_tokens_out).await;
                ExecutionResult {
                    signature,
                    success: true,
                    tokens_received: Some(tokens),
                    sol_spent_lamports: quote_in,
                    latency_ms: start.elapsed().as_millis() as u64,
                    error: None,
                    confirmed_slot: Some(slot),
                }
            }
            Err((sig, e)) => Self::failed(start, sig, e),
        })
    }

    async fn execute_sell(
        &self,
        pool: &Pool,
        token_amount: u64,
        slippage: f64,
    ) -> Result<ExecutionResult> {
        let start = Instant::now();
        let curve = self.curve_state(pool).await?;
        if curve.complete {
            return self.execute_amm_sell(pool, token_amount, slippage, start).await;
        }
        check_tradeable(&curve)?;
        let min_sol_output = sell_params(&curve, token_amount, slippage);
        info!(
            mint = %pool.token_mint,
            token_amount,
            min_sol_output,
            "Executing pump.fun sell"
        );

        let ixs = vec![build_sell_instruction(
            &self.wallet.pubkey(),
            pool,
            token_amount,
            min_sol_output,
            random_buyback_recipient(),
        )?];
        let tx = self.build_tx(ixs).await?;

        Ok(match self.submit(&tx, start).await {
            Ok((signature, slot)) => ExecutionResult {
                signature,
                success: true,
                tokens_received: None,
                // For sells this carries the minimum SOL received.
                sol_spent_lamports: min_sol_output,
                latency_ms: start.elapsed().as_millis() as u64,
                error: None,
                confirmed_slot: Some(slot),
            },
            Err((sig, e)) => Self::failed(start, sig, e),
        })
    }

    async fn quote_exit(&self, pool: &Pool, tokens: u64) -> Result<ExitQuote> {
        let curve = self.curve_state(pool).await?;
        if !curve.complete {
            return Ok(ExitQuote {
                venue: Venue::BondingCurve,
                value_lamports: curve.sell_quote(tokens, curve::DEFAULT_FEE_BPS),
            });
        }
        match self.amm_market(pool).await? {
            Some(m) => Ok(ExitQuote {
                venue: Venue::PumpSwap,
                value_lamports: m.sell(tokens).net,
            }),
            None => Ok(ExitQuote {
                venue: Venue::AwaitingMigration,
                value_lamports: 0,
            }),
        }
    }

    async fn token_balance(&self, pool: &Pool) -> Result<u64> {
        let ata = spl_associated_token_account::get_associated_token_address_with_program_id(
            &self.wallet.pubkey(),
            &pool.token_mint,
            &pool.token_program(),
        );
        // Read the raw account so "doesn't exist" is distinguishable from an RPC error.
        let resp = self
            .rpc_client
            .get_account_with_commitment(&ata, self.rpc_client.commitment())
            .await
            .map_err(|e| Error::Rpc(format!("Failed to fetch token account: {}", e)))?;
        match resp.value {
            None => Ok(0),
            // Token account layout (SPL and Token-2022): amount at bytes 64..72.
            Some(acc) if acc.data.len() >= 72 => {
                Ok(u64::from_le_bytes(acc.data[64..72].try_into().expect("8 bytes")))
            }
            Some(acc) => Err(Error::Decode(format!(
                "token account {} too short: {} bytes",
                ata,
                acc.data.len()
            ))),
        }
    }

    async fn curve_state(&self, pool: &Pool) -> Result<BondingCurveState> {
        let curve = pool
            .bonding_curve
            .ok_or_else(|| Error::Execution("No bonding curve address".to_string()))?;
        let account = self
            .rpc_client
            .get_account(&curve)
            .await
            .map_err(|e| Error::Rpc(format!("Failed to fetch bonding curve: {}", e)))?;
        BondingCurveState::from_account_data(&account.data)
    }

    async fn simulate(&self, pool: &Pool, amount_sol: f64, slippage: f64) -> Result<()> {
        let curve = self.curve_or_initial(pool).await;
        check_tradeable(&curve)?;
        let (quote_in, _, min_tokens_out) = buy_params(&curve, amount_sol, slippage);
        let ixs = vec![
            self.create_ata_instruction(pool),
            build_buy_instruction(
                &self.wallet.pubkey(),
                pool,
                quote_in,
                min_tokens_out,
                random_buyback_recipient(),
            )?,
        ];
        let tx = self.build_tx(ixs).await?;
        let result = self
            .rpc_client
            .simulate_transaction(&tx)
            .await
            .map_err(|e| Error::Execution(format!("Simulation failed: {}", e)))?;
        if let Some(err) = result.value.err {
            return Err(Error::Execution(format!("Simulation error: {:?}", err)));
        }
        Ok(())
    }

    fn name(&self) -> &'static str {
        "pump.fun"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use sniper_core::PoolType;

    fn pool_for(mint: Pubkey, token_program: Option<Pubkey>) -> Pool {
        let curve = Pubkey::find_program_address(
            &[b"bonding-curve", mint.as_ref()],
            &programs::PUMP_FUN_PROGRAM,
        )
        .0;
        Pool {
            address: curve,
            token_mint: mint,
            quote_mint: *programs::WSOL_MINT,
            pool_type: PoolType::PumpFun,
            initial_liquidity_lamports: 0,
            token_reserve: 0,
            creation_slot: 0,
            created_at: Utc::now(),
            creator: None,
            bonding_curve: Some(curve),
            token_program,
            is_mayhem_mode: false,
        }
    }

    /// Every account we derive must equal the one a real mainnet `sell_v3`
    /// used (tx 2eyyahVtB6SP8dLgjvmePYXo5H9xCgmW2DamMJ4Lo73uf3QMRtuLGmjd4sZnzgWp9PXyMZ7QgDA8o43WTw9yF4LW).
    #[test]
    fn matches_mainnet_sell_v3_accounts() {
        let mainnet = [
            "4wTV1YmiEkRvAtNtsSGPtUrqRYQMe5SKy2uB4Jjaxnjf",
            "BpDR9CZtZKYMu1a9L8yBfdXVJx9NcbZjkaVYSRq8pump",
            "So11111111111111111111111111111111111111112",
            "TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb",
            "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA",
            "FjzSWshoB8msrGDpYnREYKYSpxoreQXTy5WvSCu8wq84",
            "y5qkX918m2HwAjYmmbWqnWwmr6LwYsxVKe9PZeXiSW5",
            "CNtSrKSJCXg4V44CznfVnH33kopqa5GVLA5PwFRQ1xED",
            "6irYUcN28zJ1ZjagjpeQPmE9KmA7hWikebFaEjtEpxT1",
            "AuKqLXH33yEJ41YEVrkCHrvqKg7HC3VVHuRrTNR2V9aU",
            "HqsndV9VqHuHVd8o8jbSm6znJYyVhpVm4gtFQnZwYRiz",
            "ATJHysGRKBVwu1QUnZPiD1Q9aqQKn5VKabvbKuuzPfLA",
            "8Wf5TiAheLUqBrKXeYg2JtAFFMWtKdG2BSFgqUcPVwTt",
            "9M4giFFMxmFGXtc3feFzRai56WbBqehoSeRE5GK7gf7",
            "11111111111111111111111111111111",
            "Ce6TQqeHC9p8KetsN6JsjHK7UTZk7nasjjnr7XxXp9F1",
            "6EF8rrecthR5Dkzon8Nwu78hRvfCKubJ14M5uBEwF6P",
        ];
        let user = pk(mainnet[8]);
        let p = pool_for(pk(mainnet[1]), Some(*programs::TOKEN_2022_PROGRAM));
        let ix = build_sell_instruction(&user, &p, 1, 0, pk(mainnet[13])).unwrap();
        assert_eq!(ix.accounts.len(), 17);
        for (i, (got, want)) in ix.accounts.iter().zip(mainnet).enumerate() {
            assert_eq!(got.pubkey, pk(want), "account {}", i);
        }
        // Writability per the IDL.
        let writable: Vec<usize> = ix.accounts.iter().enumerate().filter(|(_, a)| a.is_writable).map(|(i, _)| i).collect();
        assert_eq!(writable, vec![5, 6, 7, 8, 9, 10, 11, 13]);
        assert!(ix.accounts[8].is_signer);
        // Data layout matches the mainnet sell_v3 instruction bytes.
        let real = "1c92de7726c469d57f66774c5b0100000000000000000000";
        let amount = u64::from_le_bytes(hex_bytes(real)[8..16].try_into().unwrap());
        let ix = build_sell_instruction(&user, &p, amount, 0, pk(mainnet[13])).unwrap();
        assert_eq!(ix.data, hex_bytes(real));
    }

    fn hex_bytes(s: &str) -> Vec<u8> {
        (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
    }

    #[test]
    fn buy_instruction_data() {
        let user = Pubkey::new_unique();
        let p = pool_for(Pubkey::new_unique(), None);
        let ix = build_buy_instruction(&user, &p, 123, 456, random_buyback_recipient()).unwrap();
        assert_eq!(ix.program_id, *programs::PUMP_FUN_PROGRAM);
        assert_eq!(&ix.data[..8], &discriminators::BUY_EXACT_QUOTE_IN_V3);
        assert_eq!(u64::from_le_bytes(ix.data[8..16].try_into().unwrap()), 123);
        assert_eq!(u64::from_le_bytes(ix.data[16..24].try_into().unwrap()), 456);
        assert_eq!(&ix.data[24..], &[1, 0]);
        // Legacy SPL coins use the legacy token program for base accounts.
        assert_eq!(ix.accounts[3].pubkey, *programs::TOKEN_PROGRAM);
        assert!(BUYBACK_FEE_RECIPIENTS.iter().any(|r| pk(r) == ix.accounts[13].pubkey));
    }

    #[test]
    fn missing_curve_is_an_error() {
        let mut p = pool_for(Pubkey::new_unique(), None);
        p.bonding_curve = None;
        assert!(build_buy_instruction(&Pubkey::new_unique(), &p, 1, 1, Pubkey::new_unique()).is_err());
    }

    #[test]
    fn buy_params_use_curve() {
        let c = BondingCurveState::initial();
        let (quote_in, expected, min_out) = buy_params(&c, 1.0, 0.1);
        assert_eq!(quote_in, 1_000_000_000);
        assert!(expected > 34_000_000_000_000 && expected < 34_612_903_225_806, "{}", expected);
        assert_eq!(min_out, curve::with_slippage_down(expected, 0.1));
    }

    #[test]
    fn sell_params_apply_slippage() {
        let mut c = BondingCurveState::initial();
        c.real_sol_reserves = 10_000_000_000;
        let quote = c.sell_quote(1_000_000_000_000, curve::DEFAULT_FEE_BPS);
        assert_eq!(sell_params(&c, 1_000_000_000_000, 0.0), quote);
        assert!(sell_params(&c, 1_000_000_000_000, 0.2) < quote);
    }

    fn exec_with_account(value: serde_json::Value) -> PumpFunExecutor {
        use solana_client::rpc_request::RpcRequest;
        let mocks = [(RpcRequest::GetAccountInfo, serde_json::json!({"context": {"slot": 1}, "value": value}))]
            .into_iter()
            .collect();
        PumpFunExecutor::new(
            Arc::new(RpcClient::new_mock_with_mocks("succeeds".into(), mocks)),
            Arc::new(Keypair::new()),
            ExecutionConfig::default(),
        )
    }

    #[tokio::test]
    async fn token_balance_reads_amount_and_treats_missing_as_zero() {
        use base64::Engine;
        let p = pool_for(Pubkey::new_unique(), Some(*programs::TOKEN_2022_PROGRAM));
        // Token-2022 account with an extension tail: amount still at 64..72.
        let mut data = vec![0u8; 170];
        data[64..72].copy_from_slice(&123_456_789u64.to_le_bytes());
        let acct = serde_json::json!({
            "data": [base64::engine::general_purpose::STANDARD.encode(&data), "base64"],
            "executable": false, "lamports": 2_039_280,
            "owner": programs::TOKEN_2022_PROGRAM.to_string(), "rentEpoch": 0, "space": 170
        });
        assert_eq!(exec_with_account(acct).token_balance(&p).await.unwrap(), 123_456_789);
        assert_eq!(exec_with_account(serde_json::Value::Null).token_balance(&p).await.unwrap(), 0);
    }

    #[test]
    fn refuses_untradeable_curves() {
        let ok = BondingCurveState::initial();
        assert!(check_tradeable(&ok).is_ok());
        let mut c = ok;
        c.complete = true;
        assert!(check_tradeable(&c).is_err());
        let mut c = ok;
        c.quote_mint = [9; 32];
        assert!(check_tradeable(&c).is_err());
        let mut c = ok;
        c.is_cashback_coin = true;
        assert!(check_tradeable(&c).is_err());
    }
}
