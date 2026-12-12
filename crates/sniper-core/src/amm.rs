//! PumpSwap (pump.fun AMM) pool state, fee tiers and sell pricing.
//!
//! Pure functions so the executor (sell sizing) and position manager
//! (mark-to-market after migration) share one model. Verified against a
//! mainnet `SellEvent` to the lamport (see tests).
//!
//! Source: pump-fun/pump-public-docs `PUMP_SWAP_README.md`,
//! `instructions/PUMP_SWAP_TRADE_V2.md`, `FEE_PROGRAM_README.md`, `idl/pump_amm.json`.

use solana_sdk::pubkey::Pubkey;

use crate::curve::BPS_DENOMINATOR;
use crate::error::{Error, Result};

/// Index of pools created by pump.fun's migration.
pub const CANONICAL_POOL_INDEX: u16 = 0;

/// `Pool` account fields we read, with byte offsets from the IDL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AmmPoolState {
    pub index: u16,
    pub creator: Pubkey,
    pub base_mint: Pubkey,
    pub quote_mint: Pubkey,
    pub pool_base_token_account: Pubkey,
    pub pool_quote_token_account: Pubkey,
    pub coin_creator: Pubkey,
    pub is_mayhem_mode: bool,
    pub is_cashback_coin: bool,
    /// Signed; may be negative. Missing on old pools = 0.
    pub virtual_quote_reserves: i128,
}

const POOL_MIN_LEN: usize = 245; // through is_cashback_coin

impl AmmPoolState {
    pub fn from_account_data(d: &[u8]) -> Result<Self> {
        if d.len() < POOL_MIN_LEN {
            return Err(Error::Decode(format!("PumpSwap pool account too short: {} bytes", d.len())));
        }
        let pk = |o: usize| Pubkey::new_from_array(d[o..o + 32].try_into().expect("32 bytes"));
        // 8 disc | 1 bump | 2 index | 32 creator | 32 base | 32 quote | 32 lp_mint
        // | 32 pool_base | 32 pool_quote | 8 lp_supply | 32 coin_creator | 1 mayhem | 1 cashback
        // | 16 virtual_quote_reserves | ...
        let vqr = d
            .get(245..261)
            .map(|b| i128::from_le_bytes(b.try_into().expect("16 bytes")))
            .unwrap_or(0);
        Ok(Self {
            index: u16::from_le_bytes([d[9], d[10]]),
            creator: pk(11),
            base_mint: pk(43),
            quote_mint: pk(75),
            pool_base_token_account: pk(139),
            pool_quote_token_account: pk(171),
            coin_creator: pk(211),
            is_mayhem_mode: d[243] != 0,
            is_cashback_coin: d[244] != 0,
            virtual_quote_reserves: vqr,
        })
    }
}

/// Fee rates in basis points.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AmmFees {
    pub lp_bps: u64,
    pub protocol_bps: u64,
    pub creator_bps: u64,
}

impl AmmFees {
    pub fn total_bps(&self) -> u64 {
        self.lp_bps + self.protocol_bps + self.creator_bps
    }
}

/// Market-cap fee tiers from the Pump Fees `fee_config` account for PumpSwap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AmmFeeTiers {
    /// Used for non-canonical pools.
    pub flat: AmmFees,
    /// `(market_cap_lamports_threshold, fees)`, ascending.
    pub tiers: Vec<(u128, AmmFees)>,
}

impl AmmFeeTiers {
    /// Parse `FeeConfig`: 8 disc | 1 bump | 32 admin | Fees flat | Vec<FeeTier> fee_tiers | ...
    pub fn from_account_data(d: &[u8]) -> Result<Self> {
        let mut o = 8 + 1 + 32;
        let short = || Error::Decode("fee_config account too short".to_string());
        let u64_at = |o: &mut usize| -> Result<u64> {
            let v = d.get(*o..*o + 8).ok_or_else(short)?;
            *o += 8;
            Ok(u64::from_le_bytes(v.try_into().expect("8 bytes")))
        };
        let fees = |o: &mut usize| -> Result<AmmFees> {
            Ok(AmmFees {
                lp_bps: u64_at(o)?,
                protocol_bps: u64_at(o)?,
                creator_bps: u64_at(o)?,
            })
        };
        let flat = fees(&mut o)?;
        let n = d.get(o..o + 4).ok_or_else(short)?;
        let n = u32::from_le_bytes(n.try_into().expect("4 bytes")) as usize;
        o += 4;
        if n > 1_000 {
            return Err(Error::Decode(format!("implausible fee tier count {}", n)));
        }
        let mut tiers = Vec::with_capacity(n);
        for _ in 0..n {
            let th = d.get(o..o + 16).ok_or_else(short)?;
            let th = u128::from_le_bytes(th.try_into().expect("16 bytes"));
            o += 16;
            tiers.push((th, fees(&mut o)?));
        }
        if tiers.is_empty() {
            return Err(Error::Decode("fee_config has no tiers".to_string()));
        }
        Ok(Self { flat, tiers })
    }

    /// `calculate_fee_tier` from the docs: below the first threshold use the
    /// first tier, otherwise the highest tier whose threshold is reached.
    pub fn for_market_cap(&self, market_cap: u128) -> AmmFees {
        self.tiers
            .iter()
            .rev()
            .find(|(th, _)| market_cap >= *th)
            .map(|(_, f)| *f)
            .unwrap_or(self.tiers[0].1)
    }
}

/// Live reserves of a pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AmmReserves {
    /// Raw base vault balance.
    pub base: u64,
    /// Raw quote vault balance.
    pub quote_vault: u64,
    pub virtual_quote_reserves: i128,
    /// Base mint supply (for market cap).
    pub base_supply: u64,
}

impl AmmReserves {
    /// `vault + virtual_quote_reserves`. The program guarantees this is
    /// non-negative and fits in u64.
    pub fn effective_quote(&self) -> u64 {
        (self.quote_vault as i128 + self.virtual_quote_reserves).clamp(0, u64::MAX as i128) as u64
    }

    /// Market cap in lamports: `quote * supply / base`.
    pub fn market_cap(&self) -> u128 {
        if self.base == 0 {
            return 0;
        }
        self.effective_quote() as u128 * self.base_supply as u128 / self.base as u128
    }
}

/// Breakdown of a sell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AmmSellQuote {
    /// Quote out before fees.
    pub gross: u64,
    pub lp_fee: u64,
    pub protocol_fee: u64,
    pub creator_fee: u64,
    /// What the seller receives.
    pub net: u64,
}

fn fee_ceil(amount: u64, bps: u64) -> u64 {
    ((amount as u128 * bps as u128).div_ceil(BPS_DENOMINATOR as u128)) as u64
}

/// Quote selling `base_in` tokens. Creator fee is zero on pools without a
/// coin creator (pools that predate creator fees).
pub fn sell_quote(r: &AmmReserves, fees: AmmFees, has_coin_creator: bool, base_in: u64) -> AmmSellQuote {
    let q = r.effective_quote() as u128;
    let b = r.base as u128;
    let gross = if base_in == 0 || b == 0 {
        0
    } else {
        (q * base_in as u128 / (b + base_in as u128)) as u64
    };
    let lp_fee = fee_ceil(gross, fees.lp_bps);
    let protocol_fee = fee_ceil(gross, fees.protocol_bps);
    let creator_fee = if has_coin_creator { fee_ceil(gross, fees.creator_bps) } else { 0 };
    AmmSellQuote {
        gross,
        lp_fee,
        protocol_fee,
        creator_fee,
        net: gross.saturating_sub(lp_fee + protocol_fee + creator_fee),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    fn pk(s: &str) -> Pubkey {
        Pubkey::from_str(s).unwrap()
    }

    /// Mainnet pool HdngvFTYVLFETcmv5ND3G3upH4yNR5r6NLyFUJtYD5mo (canonical, SOL), captured 2026-12-09.
    #[test]
    fn parses_live_pool() {
        let p = AmmPoolState::from_account_data(include_bytes!("../tests/fixtures/amm_pool.bin")).unwrap();
        assert_eq!(p.index, CANONICAL_POOL_INDEX);
        assert_eq!(p.base_mint, pk("7jHGjfwer6d7eMjvPuHJdxpRxsQk7TDZ7BxVyHEFpump"));
        assert_eq!(p.quote_mint, pk("So11111111111111111111111111111111111111112"));
        assert_eq!(p.pool_base_token_account, pk("D7Q3y7gKbQd2F5wtbTLaGVRsUHprgiydGVZumkY83URt"));
        assert_eq!(p.pool_quote_token_account, pk("F5spjBNLpjU33DGcbvFSFmwJ5zGUwDvoqtn12dmMVNex"));
        assert_eq!(p.creator, pk("7WZcbQktBy45ssKieWEiM3kwvNdUHfai3ZHA7KyH7EHb"));
        assert_eq!(p.coin_creator, pk("2ukWGyTkmnE5M1ZBJky4NPc2BH2F4rQ51hy6wgHNbNtV"));
        assert!(!p.is_mayhem_mode && !p.is_cashback_coin);
        assert_eq!(p.virtual_quote_reserves, 14_110_386_539);
        assert!(AmmPoolState::from_account_data(&[0u8; 100]).is_err());
    }

    /// Live PumpSwap fee_config (5PHirr8joyTMp9JMm6nW7hNDVyEYdkzDqazxPD7RaTjx): 25 tiers.
    #[test]
    fn parses_live_fee_tiers() {
        let t = AmmFeeTiers::from_account_data(include_bytes!("../tests/fixtures/amm_fee_config.bin")).unwrap();
        assert_eq!(t.flat, AmmFees { lp_bps: 25, protocol_bps: 5, creator_bps: 0 });
        assert_eq!(t.tiers.len(), 25);
        assert_eq!(t.tiers[0], (0, AmmFees { lp_bps: 2, protocol_bps: 93, creator_bps: 30 }));
        // Tier selection.
        assert_eq!(t.for_market_cap(0).creator_bps, 30);
        assert_eq!(t.for_market_cap(420_000_000_000).creator_bps, 95);
        assert_eq!(t.for_market_cap(4_569_000_000_000).creator_bps, 75);
        assert_eq!(t.for_market_cap(u128::MAX).creator_bps, 5);
    }

    /// Reproduce mainnet sell_v2 3rNVXVNK…Rs exactly from its SellEvent:
    /// pool reserves before, base_amount_in, and every fee.
    #[test]
    fn matches_mainnet_sell_event_to_the_lamport() {
        let r = AmmReserves {
            base: 65_722_464_103_247,
            quote_vault: 298_769_760_765,
            virtual_quote_reserves: 14_379_111_980,
            base_supply: 958_958_396_970_507,
        };
        let tiers = AmmFeeTiers::from_account_data(include_bytes!("../tests/fixtures/amm_fee_config.bin")).unwrap();
        let fees = tiers.for_market_cap(r.market_cap());
        assert_eq!(fees, AmmFees { lp_bps: 20, protocol_bps: 5, creator_bps: 75 });

        let q = sell_quote(&r, fees, true, 1_799_592_446_876);
        assert_eq!(q.gross, 8_346_018_692);
        assert_eq!(q.lp_fee, 16_692_038);
        assert_eq!(q.protocol_fee, 4_173_010);
        assert_eq!(q.creator_fee, 62_595_141);
        assert_eq!(q.net, 8_262_558_503);

        // Pricing on the raw vault (ignoring virtual reserves) would be ~4.6% off.
        let raw = AmmReserves { virtual_quote_reserves: 0, ..r };
        assert!(sell_quote(&raw, fees, true, 1_799_592_446_876).gross < q.gross * 96 / 100);
    }

    #[test]
    fn negative_virtual_reserves_and_edges() {
        let r = AmmReserves { base: 1_000, quote_vault: 1_000, virtual_quote_reserves: -400, base_supply: 10_000 };
        assert_eq!(r.effective_quote(), 600);
        assert_eq!(r.market_cap(), 6_000);
        let r = AmmReserves { virtual_quote_reserves: -5_000, ..r };
        assert_eq!(r.effective_quote(), 0);
        let fees = AmmFees { lp_bps: 20, protocol_bps: 5, creator_bps: 30 };
        let r = AmmReserves { base: 0, quote_vault: 1, virtual_quote_reserves: 0, base_supply: 1 };
        assert_eq!(sell_quote(&r, fees, true, 10).net, 0);
        assert_eq!(r.market_cap(), 0);
        let r = AmmReserves { base: 1_000_000, quote_vault: 1_000_000, virtual_quote_reserves: 0, base_supply: 1 };
        assert_eq!(sell_quote(&r, fees, false, 1_000).creator_fee, 0);
    }
}
