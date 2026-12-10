//! Raydium LaunchLab `buy_exact_in` / `sell_exact_in` instruction builders.

use solana_sdk::instruction::{AccountMeta, Instruction};
use solana_sdk::pubkey::Pubkey;
use spl_associated_token_account::get_associated_token_address_with_program_id;
use spl_associated_token_account::instruction::create_associated_token_account_idempotent;

use crate::addresses::{
    LAUNCHLAB_PROGRAM, SYSTEM_PROGRAM, TOKEN_PROGRAM, derive_authority_pda,
    derive_creator_fee_vault, derive_event_authority_pda, derive_platform_fee_vault,
};
use crate::state::LaunchLabPoolState;

/// Discriminator for LaunchLab `buy_exact_in`: `[250, 234, 13, 123, 213, 156, 19, 236]`.
pub const LAUNCHLAB_BUY_EXACT_IN_DISCRIMINATOR: [u8; 8] = [250, 234, 13, 123, 213, 156, 19, 236];

/// Discriminator for LaunchLab `sell_exact_in`: `[149, 39, 222, 155, 211, 124, 152, 26]`.
pub const LAUNCHLAB_SELL_EXACT_IN_DISCRIMINATOR: [u8; 8] = [149, 39, 222, 155, 211, 124, 152, 26];

/// Default share_fee_rate argument (0 = no extra share fee).
pub const SHARE_FEE_RATE: u64 = 0;

fn build_swap_accounts(
    pool: &LaunchLabPoolState,
    user: &Pubkey,
    user_base_token: Pubkey,
    user_quote_token: Pubkey,
    base_token_program: &Pubkey,
    quote_token_program: &Pubkey,
) -> Vec<AccountMeta> {
    let (authority, _) = derive_authority_pda();
    let (event_authority, _) = derive_event_authority_pda();
    let (platform_fee_vault, _) =
        derive_platform_fee_vault(&pool.platform_config, &pool.quote_mint);
    let (creator_fee_vault, _) = derive_creator_fee_vault(&pool.creator, &pool.quote_mint);

    // Exact 15 IDL accounts + 3 positional accounts (system_program, platform_fee_vault, creator_fee_vault)
    vec![
        AccountMeta::new(*user, true), // 0: payer (signer, writable)
        AccountMeta::new_readonly(authority, false), // 1: authority
        AccountMeta::new_readonly(pool.global_config, false), // 2: global_config
        AccountMeta::new_readonly(pool.platform_config, false), // 3: platform_config
        AccountMeta::new(pool.pool_address, false), // 4: pool_state (writable)
        AccountMeta::new(user_base_token, false), // 5: user_base_token (writable)
        AccountMeta::new(user_quote_token, false), // 6: user_quote_token (writable)
        AccountMeta::new(pool.base_vault, false), // 7: base_vault (writable)
        AccountMeta::new(pool.quote_vault, false), // 8: quote_vault (writable)
        AccountMeta::new_readonly(pool.base_mint, false), // 9: base_token_mint
        AccountMeta::new_readonly(pool.quote_mint, false), // 10: quote_token_mint
        AccountMeta::new_readonly(*base_token_program, false), // 11: base_token_program
        AccountMeta::new_readonly(*quote_token_program, false), // 12: quote_token_program
        AccountMeta::new_readonly(event_authority, false), // 13: event_authority
        AccountMeta::new_readonly(LAUNCHLAB_PROGRAM, false), // 14: program
        AccountMeta::new_readonly(SYSTEM_PROGRAM, false), // 15: system_program
        AccountMeta::new(platform_fee_vault, false), // 16: platform_fee_vault (writable)
        AccountMeta::new(creator_fee_vault, false), // 17: creator_fee_vault (writable)
    ]
}

/// Builds LaunchLab `buy_exact_in` instructions for a SOL-quoted pool.
///
/// Wraps exact `amount_in` lamports into user's WSOL ATA, executes `buy_exact_in`,
/// and closes the WSOL ATA afterward.
pub fn build_launchlab_buy_instructions(
    pool: &LaunchLabPoolState,
    user: &Pubkey,
    amount_in: u64,
    minimum_amount_out: u64,
    base_token_program: &Pubkey,
) -> Vec<Instruction> {
    let quote_token_program = TOKEN_PROGRAM;
    let user_base_ata =
        get_associated_token_address_with_program_id(user, &pool.base_mint, base_token_program);
    let user_quote_ata =
        get_associated_token_address_with_program_id(user, &pool.quote_mint, &quote_token_program);

    let mut data = Vec::with_capacity(32);
    data.extend_from_slice(&LAUNCHLAB_BUY_EXACT_IN_DISCRIMINATOR);
    data.extend_from_slice(&amount_in.to_le_bytes());
    data.extend_from_slice(&minimum_amount_out.to_le_bytes());
    data.extend_from_slice(&SHARE_FEE_RATE.to_le_bytes());

    let swap_ix = Instruction {
        program_id: LAUNCHLAB_PROGRAM,
        accounts: build_swap_accounts(
            pool,
            user,
            user_base_ata,
            user_quote_ata,
            base_token_program,
            &quote_token_program,
        ),
        data,
    };

    vec![
        create_associated_token_account_idempotent(user, user, &pool.base_mint, base_token_program),
        create_associated_token_account_idempotent(
            user,
            user,
            &pool.quote_mint,
            &quote_token_program,
        ),
        solana_sdk::system_instruction::transfer(user, &user_quote_ata, amount_in),
        spl_token::instruction::sync_native(&quote_token_program, &user_quote_ata)
            .expect("Valid sync_native instruction"),
        swap_ix,
        spl_token::instruction::close_account(
            &quote_token_program,
            &user_quote_ata,
            user,
            user,
            &[],
        )
        .expect("Valid close_account instruction"),
    ]
}

/// Builds LaunchLab `sell_exact_in` instructions for a SOL-quoted pool.
///
/// Creates WSOL ATA idempotently, executes `sell_exact_in`, and closes the WSOL ATA
/// so SOL proceeds return to the user's native wallet before platform fee transfer.
pub fn build_launchlab_sell_instructions(
    pool: &LaunchLabPoolState,
    user: &Pubkey,
    amount_in: u64,
    minimum_amount_out: u64,
    base_token_program: &Pubkey,
) -> Vec<Instruction> {
    let quote_token_program = TOKEN_PROGRAM;
    let user_base_ata =
        get_associated_token_address_with_program_id(user, &pool.base_mint, base_token_program);
    let user_quote_ata =
        get_associated_token_address_with_program_id(user, &pool.quote_mint, &quote_token_program);

    let mut data = Vec::with_capacity(32);
    data.extend_from_slice(&LAUNCHLAB_SELL_EXACT_IN_DISCRIMINATOR);
    data.extend_from_slice(&amount_in.to_le_bytes());
    data.extend_from_slice(&minimum_amount_out.to_le_bytes());
    data.extend_from_slice(&SHARE_FEE_RATE.to_le_bytes());

    let swap_ix = Instruction {
        program_id: LAUNCHLAB_PROGRAM,
        accounts: build_swap_accounts(
            pool,
            user,
            user_base_ata,
            user_quote_ata,
            base_token_program,
            &quote_token_program,
        ),
        data,
    };

    vec![
        create_associated_token_account_idempotent(
            user,
            user,
            &pool.quote_mint,
            &quote_token_program,
        ),
        swap_ix,
        spl_token::instruction::close_account(
            &quote_token_program,
            &user_quote_ata,
            user,
            user,
            &[],
        )
        .expect("Valid close_account instruction"),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::addresses::{TOKEN_2022_PROGRAM, WSOL_MINT};

    #[test]
    fn test_launchlab_buy_and_sell_instruction_layouts() {
        let user = Pubkey::new_unique();
        let base_mint = Pubkey::new_unique();
        let pool = LaunchLabPoolState {
            pool_address: Pubkey::new_unique(),
            epoch: 0,
            auth_bump: 255,
            status: 0,
            base_decimals: 6,
            quote_decimals: 9,
            migrate_type: 1,
            supply: 1_000_000,
            total_base_sell: 800_000,
            virtual_base: 1_000_000,
            virtual_quote: 30_000_000_000,
            real_base: 0,
            real_quote: 0,
            total_quote_fund_raising: 85_000_000_000,
            quote_protocol_fee: 0,
            platform_fee: 0,
            migrate_fee: 0,
            global_config: Pubkey::new_unique(),
            platform_config: Pubkey::new_unique(),
            base_mint,
            quote_mint: WSOL_MINT,
            base_vault: Pubkey::new_unique(),
            quote_vault: Pubkey::new_unique(),
            creator: Pubkey::new_unique(),
            token_program_flag: 1,
        };

        let buy_ixs =
            build_launchlab_buy_instructions(&pool, &user, 100_000, 500, &TOKEN_2022_PROGRAM);
        assert_eq!(buy_ixs.len(), 6);
        assert_eq!(buy_ixs[4].program_id, LAUNCHLAB_PROGRAM);
        assert_eq!(buy_ixs[4].accounts.len(), 18);
        assert_eq!(&buy_ixs[4].data[..8], &LAUNCHLAB_BUY_EXACT_IN_DISCRIMINATOR);

        let sell_ixs =
            build_launchlab_sell_instructions(&pool, &user, 500, 90_000, &TOKEN_2022_PROGRAM);
        assert_eq!(sell_ixs.len(), 3);
        assert_eq!(sell_ixs[1].program_id, LAUNCHLAB_PROGRAM);
        assert_eq!(sell_ixs[1].accounts.len(), 18);
        assert_eq!(
            &sell_ixs[1].data[..8],
            &LAUNCHLAB_SELL_EXACT_IN_DISCRIMINATOR
        );
    }
}
