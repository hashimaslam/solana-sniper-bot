//! PumpSwap (pump.fun AMM) selling, for positions whose bonding curve has
//! completed and migrated.
//!
//! Uses `sell_v2` (17 accounts, no remaining accounts), per
//! pump-public-docs `instructions/PUMP_SWAP_TRADE_V2.md`. The account list is
//! verified against mainnet tx
//! 3rNVXVNK7F5Ep9MtU7twH9E9NcrMEHHLaqSqC3BpnXQSN3L46qe7JR5cgiD2uXLntM4vjhwUmrmBFJxgm58uWRLs.

use solana_sdk::{
    instruction::{AccountMeta, Instruction},
    pubkey::Pubkey,
};

use sniper_core::{amm::AmmPoolState, programs, Error, Result};

/// `sell_v2(base_amount_in, min_quote_amount_out)`
pub const SELL_V2: [u8; 8] = [93, 246, 130, 60, 231, 233, 64, 178];

fn pda(seeds: &[&[u8]], program: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(seeds, program).0
}

/// pump.fun's `pool-authority` PDA for a mint; creator of its canonical pool.
pub fn pool_authority(mint: &Pubkey) -> Pubkey {
    pda(&[b"pool-authority", mint.as_ref()], &programs::PUMP_FUN_PROGRAM)
}

/// Canonical PumpSwap pool a pump.fun coin migrates to (index 0, WSOL quote).
pub fn canonical_pool(mint: &Pubkey) -> Pubkey {
    let index = 0u16.to_le_bytes();
    let authority = pool_authority(mint);
    pda(
        &[b"pool", &index, authority.as_ref(), mint.as_ref(), programs::WSOL_MINT.as_ref()],
        &programs::PUMP_AMM_PROGRAM,
    )
}

/// PumpSwap `global_config` PDA.
pub fn global_config() -> Pubkey {
    pda(&[b"global_config"], &programs::PUMP_AMM_PROGRAM)
}

/// Pump Fees `fee_config` PDA for PumpSwap.
pub fn amm_fee_config() -> Pubkey {
    pda(&[b"fee_config", programs::PUMP_AMM_PROGRAM.as_ref()], &programs::PUMP_FEES_PROGRAM)
}

/// Build `sell_v2` for a SOL-quoted pool.
///
/// `user_quote_token_account` is the user's WSOL ATA, which must exist when
/// the instruction runs: create it idempotently first, and close it after to
/// unwrap the SOL.
pub fn build_sell_v2(
    user: &Pubkey,
    pool_address: &Pubkey,
    pool: &AmmPoolState,
    base_token_program: &Pubkey,
    base_amount_in: u64,
    min_quote_amount_out: u64,
    buyback_wallet: &Pubkey,
) -> Result<Instruction> {
    if pool.quote_mint != *programs::WSOL_MINT {
        return Err(Error::Execution("only SOL-quoted PumpSwap pools are supported".into()));
    }
    let quote_token_program = *programs::TOKEN_PROGRAM;
    let ata = spl_associated_token_account::get_associated_token_address_with_program_id;
    let amm = *programs::PUMP_AMM_PROGRAM;

    let mut data = SELL_V2.to_vec();
    data.extend_from_slice(&base_amount_in.to_le_bytes());
    data.extend_from_slice(&min_quote_amount_out.to_le_bytes());

    Ok(Instruction {
        program_id: amm,
        accounts: vec![
            AccountMeta::new(*pool_address, false),
            AccountMeta::new(*user, true),
            AccountMeta::new_readonly(global_config(), false),
            AccountMeta::new_readonly(pool.base_mint, false),
            AccountMeta::new_readonly(pool.quote_mint, false),
            AccountMeta::new(ata(user, &pool.base_mint, base_token_program), false),
            AccountMeta::new(ata(user, &pool.quote_mint, &quote_token_program), false),
            AccountMeta::new(pool.pool_base_token_account, false),
            AccountMeta::new(pool.pool_quote_token_account, false),
            AccountMeta::new_readonly(*base_token_program, false),
            AccountMeta::new_readonly(quote_token_program, false),
            AccountMeta::new_readonly(*programs::SYSTEM_PROGRAM, false),
            AccountMeta::new(pda(&[b"user_volume_accumulator", user.as_ref()], &amm), false),
            AccountMeta::new_readonly(amm_fee_config(), false),
            // Buyback recipient is the wallet's WSOL ATA (these always exist).
            AccountMeta::new(ata(buyback_wallet, &pool.quote_mint, &quote_token_program), false),
            AccountMeta::new_readonly(pda(&[b"__event_authority"], &amm), false),
            AccountMeta::new_readonly(amm, false),
        ],
        data,
    })
}

/// Instructions to sell on PumpSwap: create the WSOL ATA (idempotent) and
/// `sell_v2`. If `close_wsol` is set, also close the WSOL ATA so the proceeds
/// arrive as native SOL.
///
/// Closing unwraps the *whole* WSOL balance, so only set `close_wsol` when
/// the ATA didn't exist before this sell; otherwise the wallet's own WSOL
/// would be unwrapped too.
#[allow(clippy::too_many_arguments)] // mirrors the instruction's inputs one-to-one
pub fn sell_v2_with_unwrap(
    user: &Pubkey,
    pool_address: &Pubkey,
    pool: &AmmPoolState,
    base_token_program: &Pubkey,
    base_amount_in: u64,
    min_quote_amount_out: u64,
    buyback_wallet: &Pubkey,
    close_wsol: bool,
) -> Result<Vec<Instruction>> {
    let wsol_ata = spl_associated_token_account::get_associated_token_address(user, &programs::WSOL_MINT);
    let mut ixs = vec![
        spl_associated_token_account::instruction::create_associated_token_account_idempotent(
            user,
            user,
            &programs::WSOL_MINT,
            &programs::TOKEN_PROGRAM,
        ),
        build_sell_v2(
            user,
            pool_address,
            pool,
            base_token_program,
            base_amount_in,
            min_quote_amount_out,
            buyback_wallet,
        )?,
    ];
    if close_wsol {
        ixs.push(
            spl_token::instruction::close_account(&spl_token::id(), &wsol_ata, user, user, &[])
                .map_err(|e| Error::Execution(format!("close WSOL ATA: {}", e)))?,
        );
    }
    Ok(ixs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    fn pk(s: &str) -> Pubkey {
        Pubkey::from_str(s).unwrap()
    }

    fn live_pool() -> AmmPoolState {
        AmmPoolState::from_account_data(include_bytes!("../../sniper-core/tests/fixtures/amm_pool.bin")).unwrap()
    }

    #[test]
    fn canonical_pool_derivation_matches_mainnet() {
        let mint = pk("7jHGjfwer6d7eMjvPuHJdxpRxsQk7TDZ7BxVyHEFpump");
        assert_eq!(pool_authority(&mint), live_pool().creator);
        assert_eq!(canonical_pool(&mint), pk("HdngvFTYVLFETcmv5ND3G3upH4yNR5r6NLyFUJtYD5mo"));
        assert_eq!(global_config(), pk("ADyA8hdefvWN2dbGGWFotbzWxrAvLW83WG6QCVXvJKqw"));
        assert_eq!(amm_fee_config(), pk("5PHirr8joyTMp9JMm6nW7hNDVyEYdkzDqazxPD7RaTjx"));
    }

    /// Every account must equal mainnet sell_v2 3rNVXVNK…Rs.
    #[test]
    fn matches_mainnet_sell_v2() {
        let mainnet = [
            "HdngvFTYVLFETcmv5ND3G3upH4yNR5r6NLyFUJtYD5mo",
            "Fgej4SPuW282TdrQRfizRHAeRasNqCtAWZizL3jDqMdS",
            "ADyA8hdefvWN2dbGGWFotbzWxrAvLW83WG6QCVXvJKqw",
            "7jHGjfwer6d7eMjvPuHJdxpRxsQk7TDZ7BxVyHEFpump",
            "So11111111111111111111111111111111111111112",
            "HKutSHHg37ZkDUGLtRoZa8XQfQQzmuQr8oTnEXS9tRcj",
            "DxQiTS9ZucLA7JoATpQMyUfBAZ4eR9W5TiHDetKxcw2b",
            "D7Q3y7gKbQd2F5wtbTLaGVRsUHprgiydGVZumkY83URt",
            "F5spjBNLpjU33DGcbvFSFmwJ5zGUwDvoqtn12dmMVNex",
            "TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb",
            "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA",
            "11111111111111111111111111111111",
            "B7zRdp5oNkfFC6VrUKRTHqtEkVn2JPK8Mh2SVUUS5Nup",
            "5PHirr8joyTMp9JMm6nW7hNDVyEYdkzDqazxPD7RaTjx",
            "CASRL2zkwDnppxEFQ4LgdwgR9pdz5Q8R8nEMKVZ9QoLp",
            "GS4CU59F31iL7aR2Q8zVS8DRrcRnXX1yjQ66TqNVQnaR",
            "pAMMBay6oceH9fJKBRHGP5D4bD4sWpmSwMn52FMfXEA",
        ];
        // The mainnet tx paid buyback to the WSOL ATA of one of the 8 buyback
        // wallets; find which, to rebuild the same instruction.
        let wallet = crate::pump_fun::BUYBACK_FEE_RECIPIENTS
            .iter()
            .map(|w| pk(w))
            .find(|w| {
                spl_associated_token_account::get_associated_token_address(w, &programs::WSOL_MINT)
                    == pk(mainnet[14])
            })
            .expect("mainnet buyback account is a buyback wallet's WSOL ATA");

        let ix = build_sell_v2(
            &pk(mainnet[1]),
            &pk(mainnet[0]),
            &live_pool(),
            &programs::TOKEN_2022_PROGRAM,
            0x01a300118b9c,
            0,
            &wallet,
        )
        .unwrap();
        assert_eq!(ix.accounts.len(), 17);
        for (i, (got, want)) in ix.accounts.iter().zip(mainnet).enumerate() {
            assert_eq!(got.pubkey, pk(want), "account {}", i);
        }
        let writable: Vec<usize> = ix.accounts.iter().enumerate().filter(|(_, a)| a.is_writable).map(|(i, _)| i).collect();
        assert_eq!(writable, vec![0, 1, 5, 6, 7, 8, 12, 14]);
        assert!(ix.accounts[1].is_signer);
        assert_eq!(hex(&ix.data), "5df6823ce7e940b29c8b1100a30100000000000000000000");
    }

    fn hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{:02x}", x)).collect()
    }

    #[test]
    fn unwrap_wraps_sell_with_ata_create_and_close() {
        let user = Pubkey::new_unique();
        let p = live_pool();
        let ixs = sell_v2_with_unwrap(&user, &canonical_pool(&p.base_mint), &p, &programs::TOKEN_2022_PROGRAM, 5, 1, &Pubkey::new_unique(), true).unwrap();
        assert_eq!(ixs.len(), 3);
        assert_eq!(ixs[0].program_id, spl_associated_token_account::id());
        assert_eq!(ixs[1].program_id, *programs::PUMP_AMM_PROGRAM);
        assert_eq!(ixs[2].program_id, spl_token::id());
        // CloseAccount = instruction 9, closing the user's WSOL ATA to the user.
        assert_eq!(ixs[2].data, vec![9]);
        assert_eq!(ixs[2].accounts[0].pubkey, ixs[1].accounts[6].pubkey);

        // Pre-existing WSOL account: never closed, so the user's WSOL isn't unwrapped.
        let ixs = sell_v2_with_unwrap(&user, &canonical_pool(&p.base_mint), &p, &programs::TOKEN_2022_PROGRAM, 5, 1, &Pubkey::new_unique(), false).unwrap();
        assert_eq!(ixs.len(), 2);
        assert!(ixs.iter().all(|ix| ix.program_id != spl_token::id()));
    }

    #[test]
    fn rejects_non_sol_pool() {
        let mut p = live_pool();
        p.quote_mint = Pubkey::new_unique();
        assert!(build_sell_v2(&Pubkey::new_unique(), &Pubkey::new_unique(), &p, &spl_token::id(), 1, 1, &Pubkey::new_unique()).is_err());
    }
}
