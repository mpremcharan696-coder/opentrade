//! Raydium LaunchLab program ID and deterministic PDA derivations.

use solana_sdk::pubkey;
use solana_sdk::pubkey::Pubkey;

/// Raydium LaunchLab Program ID (`LanMV9sAd7wArD4vJFi2qDdfnVhFxYSUg6eADduJ3uj`).
pub const LAUNCHLAB_PROGRAM: Pubkey = pubkey!("LanMV9sAd7wArD4vJFi2qDdfnVhFxYSUg6eADduJ3uj");

/// Wrapped SOL (WSOL) Mint.
pub const WSOL_MINT: Pubkey = pubkey!("So11111111111111111111111111111111111111112");

/// SPL Token Program ID.
pub const TOKEN_PROGRAM: Pubkey = pubkey!("TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA");

/// SPL Token-2022 Program ID.
pub const TOKEN_2022_PROGRAM: Pubkey = pubkey!("TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb");

/// System Program ID.
pub const SYSTEM_PROGRAM: Pubkey = pubkey!("11111111111111111111111111111111");

/// Returns true if `quote_mint` is WSOL (supported in Phase 1).
pub fn is_sol_quote(quote_mint: &Pubkey) -> bool {
    *quote_mint == WSOL_MINT
}

/// Derive LaunchLab `PoolState` PDA: `["pool", base_mint, quote_mint]`.
pub fn derive_pool_address(base_mint: &Pubkey, quote_mint: &Pubkey) -> (Pubkey, u8) {
    Pubkey::find_program_address(
        &[b"pool", base_mint.as_ref(), quote_mint.as_ref()],
        &LAUNCHLAB_PROGRAM,
    )
}

/// Derive LaunchLab pool token vault PDA: `["pool_vault", pool_state, mint]`.
pub fn derive_pool_vault(pool_state: &Pubkey, mint: &Pubkey) -> (Pubkey, u8) {
    Pubkey::find_program_address(
        &[b"pool_vault", pool_state.as_ref(), mint.as_ref()],
        &LAUNCHLAB_PROGRAM,
    )
}

/// Derive LaunchLab vault authority PDA: `["vault_auth_seed"]`.
pub fn derive_authority_pda() -> (Pubkey, u8) {
    Pubkey::find_program_address(&[b"vault_auth_seed"], &LAUNCHLAB_PROGRAM)
}

/// Derive LaunchLab CPI event authority PDA: `["__event_authority"]`.
pub fn derive_event_authority_pda() -> (Pubkey, u8) {
    Pubkey::find_program_address(&[b"__event_authority"], &LAUNCHLAB_PROGRAM)
}

/// Derive LaunchLab platform fee vault PDA: `[platform_config, quote_mint]`.
pub fn derive_platform_fee_vault(platform_config: &Pubkey, quote_mint: &Pubkey) -> (Pubkey, u8) {
    Pubkey::find_program_address(
        &[platform_config.as_ref(), quote_mint.as_ref()],
        &LAUNCHLAB_PROGRAM,
    )
}

/// Derive LaunchLab creator fee vault PDA: `[creator, quote_mint]`.
pub fn derive_creator_fee_vault(creator: &Pubkey, quote_mint: &Pubkey) -> (Pubkey, u8) {
    Pubkey::find_program_address(&[creator.as_ref(), quote_mint.as_ref()], &LAUNCHLAB_PROGRAM)
}
