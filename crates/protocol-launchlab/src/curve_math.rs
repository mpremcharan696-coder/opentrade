//! Raydium LaunchLab curve quote arithmetic and rounding.
//!
//! Fees are in parts per million (`1_000_000`) and round UP.
//! Curve outputs round DOWN.
//! Token-2022 transfer fees are in basis points (`10_000`), rounded UP and capped by `max_fee`.

use crate::state::{
    LaunchLabError, LaunchLabGlobalConfig, LaunchLabPlatformConfig, LaunchLabPoolState,
};

pub const FEE_RATE_DENOMINATOR: u128 = 1_000_000;
pub const BASIS_POINTS: u128 = 10_000;

pub fn ceil_div(numerator: u128, denominator: u128) -> Result<u128, LaunchLabError> {
    if denominator == 0 {
        return Err(LaunchLabError::MathOverflow);
    }
    if numerator == 0 {
        return Ok(0);
    }
    numerator
        .checked_add(denominator - 1)
        .map(|n| n / denominator)
        .ok_or(LaunchLabError::MathOverflow)
}

/// Computes the combined curve fee rate in parts per million (`trade + platform + creator`).
pub fn total_curve_fee_rate_ppm(
    global_cfg: &LaunchLabGlobalConfig,
    platform_cfg: &LaunchLabPlatformConfig,
) -> Result<u64, LaunchLabError> {
    global_cfg
        .trade_fee_rate
        .checked_add(platform_cfg.fee_rate)
        .and_then(|v| v.checked_add(platform_cfg.creator_fee_rate))
        .filter(|&v| (v as u128) < FEE_RATE_DENOMINATOR)
        .ok_or(LaunchLabError::MathOverflow)
}

/// Token-2022 withheld transfer fee for `amount`, rounded up and capped at `max_fee`.
pub fn withheld_transfer_fee(
    amount: u64,
    transfer_fee_bps: u16,
    max_fee: u64,
) -> Result<u64, LaunchLabError> {
    if transfer_fee_bps == 0 || amount == 0 {
        return Ok(0);
    }
    let fee_u128 = ceil_div(
        (amount as u128)
            .checked_mul(transfer_fee_bps as u128)
            .ok_or(LaunchLabError::MathOverflow)?,
        BASIS_POINTS,
    )?;
    let fee = u64::try_from(fee_u128).unwrap_or(u64::MAX);
    Ok(fee.min(max_fee))
}

/// Computes raw base tokens delivered to the buyer for `amount_in` raw quote lamports.
///
/// Curve fee is deducted from `amount_in` first (rounded up), the remainder trades on the
/// constant-product curve (rounded down), and any Token-2022 transfer fee is withheld on delivery.
pub fn calculate_buy_amount_out(
    pool: &LaunchLabPoolState,
    amount_in: u64,
    total_fee_rate_ppm: u64,
    transfer_fee: (u16, u64),
) -> Result<u64, LaunchLabError> {
    if pool.status != 0 {
        return Err(LaunchLabError::CurveNotActive(pool.status));
    }
    if amount_in == 0 {
        return Err(LaunchLabError::ZeroAmount);
    }

    let base_res = pool.effective_base_reserve()? as u128;
    let quote_res = pool.effective_quote_reserve()? as u128;

    let fee = ceil_div(
        (amount_in as u128)
            .checked_mul(total_fee_rate_ppm as u128)
            .ok_or(LaunchLabError::MathOverflow)?,
        FEE_RATE_DENOMINATOR,
    )?;
    let net_in = (amount_in as u128)
        .checked_sub(fee)
        .ok_or(LaunchLabError::MathOverflow)?;
    if net_in == 0 {
        return Err(LaunchLabError::ZeroAmount);
    }

    let denom = quote_res
        .checked_add(net_in)
        .ok_or(LaunchLabError::MathOverflow)?;
    let gross_out_u128 = base_res
        .checked_mul(net_in)
        .ok_or(LaunchLabError::MathOverflow)?
        / denom;
    let gross_out = u64::try_from(gross_out_u128).map_err(|_| LaunchLabError::MathOverflow)?;

    let withheld = withheld_transfer_fee(gross_out, transfer_fee.0, transfer_fee.1)?;
    gross_out
        .checked_sub(withheld)
        .ok_or(LaunchLabError::MathOverflow)
}

/// Computes raw quote lamports paid to the seller for sending `amount_in` raw base tokens.
///
/// Any Token-2022 transfer fee is withheld on the way into the pool, the curve trades on what
/// arrives (rounded down), and the curve fee is deducted from the quote proceeds (rounded up).
pub fn calculate_sell_amount_out(
    pool: &LaunchLabPoolState,
    amount_in: u64,
    total_fee_rate_ppm: u64,
    transfer_fee: (u16, u64),
) -> Result<u64, LaunchLabError> {
    if pool.status != 0 {
        return Err(LaunchLabError::CurveNotActive(pool.status));
    }
    if amount_in == 0 {
        return Err(LaunchLabError::ZeroAmount);
    }

    let base_res = pool.effective_base_reserve()? as u128;
    let quote_res = pool.effective_quote_reserve()? as u128;

    let withheld = withheld_transfer_fee(amount_in, transfer_fee.0, transfer_fee.1)?;
    let arrived = (amount_in as u128)
        .checked_sub(withheld as u128)
        .ok_or(LaunchLabError::MathOverflow)?;
    if arrived == 0 {
        return Err(LaunchLabError::ZeroAmount);
    }

    let denom = base_res
        .checked_add(arrived)
        .ok_or(LaunchLabError::MathOverflow)?;
    let gross_quote = quote_res
        .checked_mul(arrived)
        .ok_or(LaunchLabError::MathOverflow)?
        / denom;

    let fee = ceil_div(
        gross_quote
            .checked_mul(total_fee_rate_ppm as u128)
            .ok_or(LaunchLabError::MathOverflow)?,
        FEE_RATE_DENOMINATOR,
    )?;
    let net_quote = gross_quote
        .checked_sub(fee)
        .ok_or(LaunchLabError::MathOverflow)?;
    u64::try_from(net_quote).map_err(|_| LaunchLabError::MathOverflow)
}

#[cfg(test)]
mod tests {
    use super::*;
    use solana_sdk::pubkey::Pubkey;

    fn sample_pool() -> LaunchLabPoolState {
        LaunchLabPoolState {
            pool_address: Pubkey::new_unique(),
            epoch: 0,
            auth_bump: 255,
            status: 0,
            base_decimals: 6,
            quote_decimals: 9,
            migrate_type: 1,
            supply: 1_000_000_000_000_000,
            total_base_sell: 793_100_000_000_000,
            virtual_base: 1_073_000_000_000_000,
            virtual_quote: 30_000_000_000,
            real_base: 0,
            real_quote: 0,
            total_quote_fund_raising: 85_000_000_000,
            quote_protocol_fee: 0,
            platform_fee: 0,
            migrate_fee: 0,
            global_config: Pubkey::new_unique(),
            platform_config: Pubkey::new_unique(),
            base_mint: Pubkey::new_unique(),
            quote_mint: crate::addresses::WSOL_MINT,
            base_vault: Pubkey::new_unique(),
            quote_vault: Pubkey::new_unique(),
            creator: Pubkey::new_unique(),
            token_program_flag: 0,
        }
    }

    #[test]
    fn test_buy_and_sell_math_with_and_without_transfer_fee() {
        let pool = sample_pool();
        // 1% total curve fee (10_000 ppm)
        let out_no_t22 = calculate_buy_amount_out(&pool, 1_000_000_000, 10_000, (0, 0)).unwrap();
        assert!(out_no_t22 > 0);

        // With 3% (300 bps) Token-2022 transfer fee, output is ~97% of no-transfer-fee output
        let out_t22 =
            calculate_buy_amount_out(&pool, 1_000_000_000, 10_000, (300, u64::MAX)).unwrap();
        assert!(out_t22 < out_no_t22);

        // Sell back the received tokens
        let sol_out = calculate_sell_amount_out(&pool, out_no_t22, 10_000, (0, 0)).unwrap();
        assert!(sol_out < 1_000_000_000);
        assert!(sol_out > 900_000_000);
    }

    #[test]
    fn test_graduated_pool_rejected() {
        let mut pool = sample_pool();
        pool.status = 2;
        assert_eq!(
            calculate_buy_amount_out(&pool, 1_000_000_000, 10_000, (0, 0)),
            Err(LaunchLabError::CurveNotActive(2))
        );
    }
}
