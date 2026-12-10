//! Raydium LaunchLab on-chain account decoding and Token-2022 mint extension checks.

use serde::{Deserialize, Serialize};
use solana_sdk::pubkey::Pubkey;
use thiserror::Error;

/// Anchor discriminator for LaunchLab `PoolState`: `sha256("account:PoolState")[..8]`
pub const POOL_STATE_DISCRIMINATOR: [u8; 8] = [247, 237, 227, 245, 215, 195, 222, 70];

/// Anchor discriminator for LaunchLab `GlobalConfig`: `sha256("account:GlobalConfig")[..8]`
pub const GLOBAL_CONFIG_DISCRIMINATOR: [u8; 8] = [149, 8, 156, 202, 160, 252, 176, 217];

/// Anchor discriminator for LaunchLab `PlatformConfig`: `sha256("account:PlatformConfig")[..8]`
pub const PLATFORM_CONFIG_DISCRIMINATOR: [u8; 8] = [160, 78, 128, 0, 248, 83, 230, 160];

// Byte offsets verified against `raydium_launchlab_idl.json`.
pub const POOL_MIN_LEN: usize = 366;
pub const GLOBAL_CONFIG_MIN_LEN: usize = 123;
pub const PLATFORM_CONFIG_MIN_LEN: usize = 728;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum LaunchLabError {
    #[error("Account data too short: expected at least {expected} bytes, got {actual}")]
    DataTooShort { expected: usize, actual: usize },
    #[error("Invalid account discriminator")]
    InvalidDiscriminator,
    #[error("LaunchLab pool is not active (status={0}); curve has graduated or migrated")]
    CurveNotActive(u8),
    #[error("Unsupported LaunchLab curve type: {0}")]
    UnsupportedCurveType(u8),
    #[error("Unsupported quote mint: {0} (only WSOL is supported in Phase 1)")]
    UnsupportedQuoteMint(Pubkey),
    #[error("Unsupported Token-2022 extension: {0}")]
    UnsupportedTokenExtension(String),
    #[error("Zero or invalid reserves in LaunchLab pool")]
    InvalidReserves,
    #[error("Input amount must be greater than zero")]
    ZeroAmount,
    #[error("Arithmetic overflow in LaunchLab math")]
    MathOverflow,
}

fn read_u64(data: &[u8], offset: usize) -> Result<u64, LaunchLabError> {
    let bytes: [u8; 8] = data
        .get(offset..offset + 8)
        .ok_or(LaunchLabError::DataTooShort {
            expected: offset + 8,
            actual: data.len(),
        })?
        .try_into()
        .map_err(|_| LaunchLabError::MathOverflow)?;
    Ok(u64::from_le_bytes(bytes))
}

fn read_u16(data: &[u8], offset: usize) -> Result<u16, LaunchLabError> {
    let bytes: [u8; 2] = data
        .get(offset..offset + 2)
        .ok_or(LaunchLabError::DataTooShort {
            expected: offset + 2,
            actual: data.len(),
        })?
        .try_into()
        .map_err(|_| LaunchLabError::MathOverflow)?;
    Ok(u16::from_le_bytes(bytes))
}

fn read_pubkey(data: &[u8], offset: usize) -> Result<Pubkey, LaunchLabError> {
    let bytes: [u8; 32] = data
        .get(offset..offset + 32)
        .ok_or(LaunchLabError::DataTooShort {
            expected: offset + 32,
            actual: data.len(),
        })?
        .try_into()
        .map_err(|_| LaunchLabError::MathOverflow)?;
    Ok(Pubkey::new_from_array(bytes))
}

/// Decoded LaunchLab `PoolState`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LaunchLabPoolState {
    pub pool_address: Pubkey,
    pub epoch: u64,
    pub auth_bump: u8,
    pub status: u8,
    pub base_decimals: u8,
    pub quote_decimals: u8,
    pub migrate_type: u8,
    pub supply: u64,
    pub total_base_sell: u64,
    pub virtual_base: u64,
    pub virtual_quote: u64,
    pub real_base: u64,
    pub real_quote: u64,
    pub total_quote_fund_raising: u64,
    pub quote_protocol_fee: u64,
    pub platform_fee: u64,
    pub migrate_fee: u64,
    pub global_config: Pubkey,
    pub platform_config: Pubkey,
    pub base_mint: Pubkey,
    pub quote_mint: Pubkey,
    pub base_vault: Pubkey,
    pub quote_vault: Pubkey,
    pub creator: Pubkey,
    pub token_program_flag: u8,
}

impl LaunchLabPoolState {
    pub fn try_from_slice(pool_address: Pubkey, data: &[u8]) -> Result<Self, LaunchLabError> {
        if data.len() < POOL_MIN_LEN {
            return Err(LaunchLabError::DataTooShort {
                expected: POOL_MIN_LEN,
                actual: data.len(),
            });
        }
        if data[0..8] != POOL_STATE_DISCRIMINATOR {
            return Err(LaunchLabError::InvalidDiscriminator);
        }

        Ok(Self {
            pool_address,
            epoch: read_u64(data, 8)?,
            auth_bump: data[16],
            status: data[17],
            base_decimals: data[18],
            quote_decimals: data[19],
            migrate_type: data[20],
            supply: read_u64(data, 21)?,
            total_base_sell: read_u64(data, 29)?,
            virtual_base: read_u64(data, 37)?,
            virtual_quote: read_u64(data, 45)?,
            real_base: read_u64(data, 53)?,
            real_quote: read_u64(data, 61)?,
            total_quote_fund_raising: read_u64(data, 69)?,
            quote_protocol_fee: read_u64(data, 77)?,
            platform_fee: read_u64(data, 85)?,
            migrate_fee: read_u64(data, 93)?,
            // 101..141: VestingSchedule (5 * u64 = 40 bytes)
            global_config: read_pubkey(data, 141)?,
            platform_config: read_pubkey(data, 173)?,
            base_mint: read_pubkey(data, 205)?,
            quote_mint: read_pubkey(data, 237)?,
            base_vault: read_pubkey(data, 269)?,
            quote_vault: read_pubkey(data, 301)?,
            creator: read_pubkey(data, 333)?,
            token_program_flag: data[365],
        })
    }

    /// Effective base reserve remaining on the curve (`virtual_base - real_base`).
    pub fn effective_base_reserve(&self) -> Result<u64, LaunchLabError> {
        self.virtual_base
            .checked_sub(self.real_base)
            .filter(|&v| v > 0)
            .ok_or(LaunchLabError::InvalidReserves)
    }

    /// Effective quote reserve on the curve (`virtual_quote + real_quote`).
    pub fn effective_quote_reserve(&self) -> Result<u64, LaunchLabError> {
        self.virtual_quote
            .checked_add(self.real_quote)
            .filter(|&v| v > 0)
            .ok_or(LaunchLabError::InvalidReserves)
    }
}

/// Decoded LaunchLab `GlobalConfig` fee & curve parameters.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LaunchLabGlobalConfig {
    pub epoch: u64,
    pub curve_type: u8,
    pub index: u16,
    pub migrate_fee: u64,
    pub trade_fee_rate: u64,
    pub quote_mint: Pubkey,
}

impl LaunchLabGlobalConfig {
    pub fn try_from_slice(data: &[u8]) -> Result<Self, LaunchLabError> {
        if data.len() < GLOBAL_CONFIG_MIN_LEN {
            return Err(LaunchLabError::DataTooShort {
                expected: GLOBAL_CONFIG_MIN_LEN,
                actual: data.len(),
            });
        }
        if data[0..8] != GLOBAL_CONFIG_DISCRIMINATOR {
            return Err(LaunchLabError::InvalidDiscriminator);
        }

        Ok(Self {
            epoch: read_u64(data, 8)?,
            curve_type: data[16],
            index: read_u16(data, 17)?,
            migrate_fee: read_u64(data, 19)?,
            trade_fee_rate: read_u64(data, 27)?,
            quote_mint: read_pubkey(data, 91)?,
        })
    }
}

/// Decoded LaunchLab `PlatformConfig` fee parameters.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LaunchLabPlatformConfig {
    pub epoch: u64,
    pub platform_fee_wallet: Pubkey,
    pub fee_rate: u64,
    pub cpswap_config: Pubkey,
    pub creator_fee_rate: u64,
}

impl LaunchLabPlatformConfig {
    pub fn try_from_slice(data: &[u8]) -> Result<Self, LaunchLabError> {
        if data.len() < PLATFORM_CONFIG_MIN_LEN {
            return Err(LaunchLabError::DataTooShort {
                expected: PLATFORM_CONFIG_MIN_LEN,
                actual: data.len(),
            });
        }
        if data[0..8] != PLATFORM_CONFIG_DISCRIMINATOR {
            return Err(LaunchLabError::InvalidDiscriminator);
        }

        Ok(Self {
            epoch: read_u64(data, 8)?,
            platform_fee_wallet: read_pubkey(data, 16)?,
            fee_rate: read_u64(data, 104)?,
            cpswap_config: read_pubkey(data, 688)?,
            creator_fee_rate: read_u64(data, 720)?,
        })
    }
}

/// Inspects a Token-2022 (or SPL) mint account for transfer fees and unsupported extensions.
/// Returns `(transfer_fee_bps, max_transfer_fee_atomic)`.
///
/// Rejects active `TransferHook` (program_id != default) and `ConfidentialTransferMint`.
pub fn inspect_mint_transfer_fee_and_extensions(
    mint_data: &[u8],
) -> Result<(u16, u64), LaunchLabError> {
    if mint_data.len() < 82 {
        return Err(LaunchLabError::DataTooShort {
            expected: 82,
            actual: mint_data.len(),
        });
    }
    // Standard 82-byte SPL Token mint or Token-2022 mint without extensions
    if mint_data.len() <= 166 || mint_data[165] != 1 {
        return Ok((0, 0));
    }

    let mut transfer_fee: (u16, u64) = (0, 0);
    let mut offset = 166usize;
    while offset + 4 <= mint_data.len() {
        let kind = read_u16(mint_data, offset)?;
        let length = read_u16(mint_data, offset + 2)? as usize;
        if kind == 0 && length == 0 {
            break;
        }
        let body_start = offset + 4;
        let body_end = body_start
            .checked_add(length)
            .ok_or(LaunchLabError::MathOverflow)?;
        if body_end > mint_data.len() {
            return Err(LaunchLabError::DataTooShort {
                expected: body_end,
                actual: mint_data.len(),
            });
        }
        let body = &mint_data[body_start..body_end];

        match kind {
            // TransferFeeConfig: older_fee at 72, newer_fee at 90 (epoch u64, max_fee u64, bps u16)
            1 => {
                if body.len() < 108 {
                    return Err(LaunchLabError::DataTooShort {
                        expected: 108,
                        actual: body.len(),
                    });
                }
                let older_max = read_u64(body, 80)?;
                let older_bps = read_u16(body, 88)?;
                let newer_max = read_u64(body, 98)?;
                let newer_bps = read_u16(body, 106)?;
                transfer_fee = std::cmp::max((older_bps, older_max), (newer_bps, newer_max));
            }
            // TransferHook: authority (32) + program_id (32)
            14 => {
                if body.len() >= 64 {
                    let hook_prog = read_pubkey(body, 32)?;
                    if hook_prog != Pubkey::default() {
                        return Err(LaunchLabError::UnsupportedTokenExtension(format!(
                            "Active TransferHook program {} is not supported",
                            hook_prog
                        )));
                    }
                }
            }
            // ConfidentialTransferMint (Token-2022 ExtensionType::ConfidentialTransferMint = 4)
            4 => {
                return Err(LaunchLabError::UnsupportedTokenExtension(
                    "ConfidentialTransferMint extension is not supported".to_string(),
                ));
            }
            _ => {}
        }

        offset = body_end;
    }

    Ok(transfer_fee)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_confidential_transfer_mint_extension_id_4_rejected() {
        let mut mint_data = vec![0u8; 166];
        mint_data[165] = 1; // AccountType::Mint
        // TLV 4: ConfidentialTransferMint
        mint_data.extend_from_slice(&4u16.to_le_bytes());
        mint_data.extend_from_slice(&4u16.to_le_bytes());
        mint_data.extend_from_slice(&[0u8; 4]);

        let res = inspect_mint_transfer_fee_and_extensions(&mint_data);
        assert!(matches!(
            res,
            Err(LaunchLabError::UnsupportedTokenExtension(msg)) if msg.contains("ConfidentialTransferMint")
        ));
    }
}
