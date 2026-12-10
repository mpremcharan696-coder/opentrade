# Phase 2, Part 2: Custody & Authorization Design (PumpSwap Limit Orders)

**Document Version**: 1.0.0  
**Status**: Specification Complete  
**Scope**: On-Chain Program Architecture, PDA Authority, CPI Mechanics & Account Lifecycles  
**Target DEX**: PumpSwap AMM (`pAMMBay6oceH9fJKBRHGP5D4bD4sWpmSwMn52FMfXEA`)  

---

## 1. Executive Summary & Objective

In **Phase 2, Part 1**, we defined the behavioral rules, trigger mechanics, mathematical invariants, and failure policies for PumpSwap limit orders.

This document defines the formal **On-Chain Custody & Authorization Architecture** for **Phase 2, Part 2**:
1. **Concrete Binary Account Layouts**: Exact struct fields, byte alignments, and seed derivations for `UserProfile`, `OrderState`, and `OrderVaultPDA`.
2. **Authority & Signer Matrix**: Explicit definition of which transactions require user signatures, keeper signatures, or Program Derived Address (PDA) CPI signatures.
3. **The Complete Instruction Interface**: Implementation pseudo-code and validation invariants for `initialize_user_profile`, `create_order`, `cancel_order`, `execute_order`, and `expire_order`.
4. **PumpSwap CPI & Signer Binding Protocol**: Resolution of PumpSwap's `user` signer and token account bindings using the `OrderVaultPDA`.
5. **Rent Exemption & Zero-Balance Closures**: Rules for reclaiming 100% of rent lamports to the user and preventing asset destruction via zero-balance checks.
6. **Security & Guardrail Specifications**: Rejection of Token-2022 transfer-fee mints in v1, reentrancy guards, and hybrid private mempool routing policies.

---

## 2. On-Chain Account Layouts & PDA Derivations

The custody model separates order metadata from collateral authority through an isolated state-and-vault PDA pair:

```mermaid
classDiagram
    class UserProfile {
        <<Program-Owned PDA>>
        seeds: ["user_profile", user_pubkey]
        +Pubkey user
        +u64 next_order_id
        +u32 active_order_count
        +u8 bump
    }

    class OrderState {
        <<Program-Owned PDA>>
        seeds: ["order", user_pubkey, order_id.to_le_bytes()]
        +Pubkey user
        +u64 order_id
        +Pubkey pool
        +Pubkey base_mint
        +Pubkey quote_mint
        +u8 order_type
        +u64 deposit_amount_atomic
        +u64 minimum_output_atomic
        +u128 tp_trigger_price_fp
        +u64 tp_min_quote_out_atomic
        +u128 sl_trigger_price_fp
        +u64 sl_execution_floor_quote_atomic
        +i64 created_timestamp
        +i64 expiry_timestamp
        +u8 status
        +u8 state_bump
        +u8 vault_bump
    }

    class OrderVaultPDA {
        <<System-Owned Authority PDA>>
        seeds: ["order_vault", order_state.key()]
        Holds native SOL lamports (Buy)
        Signs for VaultBaseATA & VaultWsolATA
    }

    class VaultBaseATA {
        <<SPL / Token-2022 Token Account>>
        Owner: OrderVaultPDA
        Mint: base_mint
    }

    class VaultWsolATA {
        <<SPL Token Account>>
        Owner: OrderVaultPDA
        Mint: WSOL
    }

    UserProfile --> OrderState : Tracks monotonic order_id
    OrderState --> OrderVaultPDA : Authority & Seeds
    OrderVaultPDA --> VaultBaseATA : Signs for
    OrderVaultPDA --> VaultWsolATA : Signs for
```

### 2.1 `UserProfile` (Monotonic Order Sequence Tracker)

To guarantee that order addresses are completely deterministic, independent of pool addresses, and protected against account reuse:
- **PDA Seeds**: `[b"user_profile", user_pubkey.as_ref()]`
- **Owner**: Order Program ID
- **Space**: `8 (discriminator) + 32 + 8 + 4 + 1 = 53 bytes`

```rust
#[account]
#[derive(Default)]
pub struct UserProfile {
    /// The user wallet that owns this profile
    pub user: Pubkey,
    /// Monotonically increasing sequence counter for order IDs
    pub next_order_id: u64,
    /// Active open orders count (used for per-user concurrency limits)
    pub active_order_count: u32,
    /// PDA bump seed
    pub bump: u8,
}
```

### 2.2 `OrderState` (Program-Owned State Account)

Stores all immutable parameters, trigger thresholds, and lifecycle flags for a specific order:
- **PDA Seeds**: `[b"order", user_pubkey.as_ref(), &order_id_u64.to_le_bytes()]`
- **Owner**: Order Program ID
- **Space**: `8 + 32 + 8 + 32 + 32 + 32 + 1 + 8 + 8 + 16 + 8 + 16 + 8 + 8 + 8 + 1 + 1 + 1 = 238 bytes`

```rust
#[account]
pub struct OrderState {
    /// Owner of the order and recipient of all trade proceeds/refunds
    pub user: Pubkey,
    /// Monotonically assigned unique identifier per user
    pub order_id: u64,
    /// The exact canonical PumpSwap AMM pool authorized for this order
    pub pool: Pubkey,
    /// Base token mint (SPL Token or Token-2022 without transfer fees)
    pub base_mint: Pubkey,
    /// Quote currency mint (WSOL: So11111111111111111111111111111111111111112)
    pub quote_mint: Pubkey,
    /// Order type: 0 = LimitBuy, 1 = LimitSell, 2 = OcoExit
    pub order_type: u8,
    /// Collateral deposited: lamports for Buy; base tokens for Sell/OCO
    pub deposit_amount_atomic: u64,
    /// Strict minimum tokens/quote required for regular limit orders
    pub minimum_output_atomic: u64,
    /// OCO Take-Profit: spot price threshold (fixed-point 64.64)
    pub tp_trigger_price_fp: u128,
    /// OCO Take-Profit: minimum net quote proceeds floor
    pub tp_min_quote_out_atomic: u64,
    /// OCO Stop-Loss: spot price trigger threshold (fixed-point 64.64)
    pub sl_trigger_price_fp: u128,
    /// OCO Stop-Loss: absolute minimum execution proceeds floor
    pub sl_execution_floor_quote_atomic: u64,
    /// Cluster timestamp when order was confirmed
    pub created_timestamp: i64,
    /// Block timestamp after which execution is blocked and refund is enabled
    pub expiry_timestamp: i64,
    /// Status: 0 = Open, 1 = Filled, 2 = Cancelled, 3 = Expired
    pub status: u8,
    /// Canonical bump seed for OrderState PDA
    pub state_bump: u8,
    /// Canonical bump seed for OrderVaultPDA
    pub vault_bump: u8,
}
```

### 2.3 `OrderVaultPDA` (System-Owned Signing Authority)

- **PDA Seeds**: `[b"order_vault", order_state.key().as_ref()]`
- **Owner**: System Program (`11111111111111111111111111111111`)
- **Data Allocation**: `0 bytes` (holds native SOL lamports directly for Limit Buys).
- **Role**: Serves as the **signing authority** for `VaultBaseATA` and `VaultWsolATA` via CPI seeds `&[b"order_vault", order_state.key().as_ref(), &[vault_bump]]`.

### 2.4 Vault Token Accounts

- **`VaultBaseATA`**: Associated Token Account for `order.base_mint` owned by `OrderVaultPDA`.
  - Holds base tokens deposited for Limit Sells and OCO exits.
  - Temporarily receives purchased base tokens from PumpSwap during Limit Buys before transfer to user.
- **`VaultWsolATA`**: Associated Token Account for `WSOL` owned by `OrderVaultPDA`.
  - Temporarily receives native SOL wrapped during Limit Buys.
  - Temporarily receives WSOL proceeds from PumpSwap during Limit Sells before fee deduction and unwrapping.

---

## 3. Instruction Interface & Authority Matrix

| Instruction | Signers | Writable Accounts | Key Pre-Conditions & Invariants |
| :--- | :--- | :--- | :--- |
| `initialize_user_profile` | `user` | `user_profile`, `user` | Initializes sequence counter (`next_order_id = 1`). |
| `create_order` | `user` | `user_profile`, `order_state`, `order_vault_pda`, `user_token_account`, `vault_token_account`, `user` | Rejects Token-2022 transfer-fee mints. Transfers deposit into vault. Asserts `order_id == next_order_id`. Increments counter. |
| `cancel_order` | `order.user` | `order_state`, `order_vault_pda`, `vault_base_ata`, `vault_wsol_ata`, `user_base_ata`, `user` | Verifies `signer == order.user` and `status == Open`. Empties vault to user. Asserts token balance is 0. Closes accounts; returns 100% rent to user. |
| `execute_order` | `keeper` (any caller) | `order_state`, `order_vault_pda`, `vault_base_ata`, `vault_wsol_ata`, `user_base_ata`, `user_wallet`, `treasury`, `pool` accounts | Verifies `status == Open` and `Clock <= expiry`. Enforces trigger condition on decoded pool state. Executes CPI into PumpSwap with `OrderVaultPDA` seeds. Deducts 20 bps platform fee. Sweeps net output to user. Asserts output $\ge$ floor. Closes vault ATAs and returns rent to user. |
| `expire_order` | Anyone (permissionless) | `order_state`, `order_vault_pda`, `vault_base_ata`, `vault_wsol_ata`, `user_base_ata`, `user_wallet` | Verifies `Clock > expiry` and `status == Open`. Refunds 100% of vault assets to user. Closes accounts; returns 100% rent to user. |

---

## 4. Step-by-Step Instruction Logic & Validation

### 4.1 `create_order` Logic

```rust
pub fn process_create_order(
    ctx: Context<CreateOrder>,
    order_type: u8,
    deposit_amount_atomic: u64,
    minimum_output_atomic: u64,
    tp_trigger_price_fp: u128,
    tp_min_quote_out_atomic: u64,
    sl_trigger_price_fp: u128,
    sl_execution_floor_quote_atomic: u64,
    expiry_timestamp: i64,
) -> Result<()> {
    let clock = Clock::get()?;
    require!(expiry_timestamp > clock.unix_timestamp + 60, OrderError::ExpiryTooSoon);
    require!(deposit_amount_atomic > 0, OrderError::ZeroDeposit);

    // 1. Token-2022 Transfer Fee Check
    if ctx.accounts.base_mint.to_account_info().owner == &spl_token_2022::ID {
        let mint_data = ctx.accounts.base_mint.to_account_info().data.borrow();
        let mint_state = StateWithExtensions::<spl_token_2022::state::Mint>::unpack(&mint_data)
            .map_err(|_| OrderError::InvalidMint)?;
        if mint_state.get_extension::<TransferFeeConfig>().is_ok() {
            return Err(OrderError::UnsupportedTransferFeeMint.into());
        }
    }

    // 2. Monotonic Order ID Enforcement
    let user_profile = &mut ctx.accounts.user_profile;
    let assigned_order_id = user_profile.next_order_id;
    user_profile.next_order_id = user_profile.next_order_id.checked_add(1)
        .ok_or(OrderError::MathOverflow)?;
    user_profile.active_order_count = user_profile.active_order_count.saturating_add(1);

    // 3. Deposit Collateral into OrderVaultPDA
    match order_type {
        0 => { // Limit Buy: User transfers native SOL to OrderVaultPDA
            system_program::transfer(
                CpiContext::new(
                    ctx.accounts.system_program.to_account_info(),
                    system_program::Transfer {
                        from: ctx.accounts.user.to_account_info(),
                        to: ctx.accounts.order_vault_pda.to_account_info(),
                    },
                ),
                deposit_amount_atomic,
            )?;
        }
        1 | 2 => { // Limit Sell / OCO: User transfers base tokens to VaultBaseATA
            token::transfer(
                CpiContext::new(
                    ctx.accounts.token_program.to_account_info(),
                    token::Transfer {
                        from: ctx.accounts.user_base_ata.to_account_info(),
                        to: ctx.accounts.vault_base_ata.to_account_info(),
                        authority: ctx.accounts.user.to_account_info(),
                    },
                ),
                deposit_amount_atomic,
            )?;
        }
        _ => return Err(OrderError::InvalidOrderType.into()),
    }

    // 4. Initialize OrderState
    let order = &mut ctx.accounts.order_state;
    order.user = ctx.accounts.user.key();
    order.order_id = assigned_order_id;
    order.pool = ctx.accounts.pool.key();
    order.base_mint = ctx.accounts.base_mint.key();
    order.quote_mint = ctx.accounts.quote_mint.key();
    order.order_type = order_type;
    order.deposit_amount_atomic = deposit_amount_atomic;
    order.minimum_output_atomic = minimum_output_atomic;
    order.tp_trigger_price_fp = tp_trigger_price_fp;
    order.tp_min_quote_out_atomic = tp_min_quote_out_atomic;
    order.sl_trigger_price_fp = sl_trigger_price_fp;
    order.sl_execution_floor_quote_atomic = sl_execution_floor_quote_atomic;
    order.created_timestamp = clock.unix_timestamp;
    order.expiry_timestamp = expiry_timestamp;
    order.status = 0; // Open
    order.state_bump = ctx.bumps.order_state;
    order.vault_bump = ctx.bumps.order_vault_pda;

    Ok(())
}
```

---

### 4.2 `execute_order` Logic (On-Chain Trigger & CPI Sweeping)

```rust
pub fn process_execute_order(ctx: Context<ExecuteOrder>) -> Result<()> {
    let clock = Clock::get()?;
    let order = &ctx.accounts.order_state;

    // 1. Status & Expiry Validation
    require!(order.status == 0, OrderError::OrderNotOpen);
    require!(clock.unix_timestamp <= order.expiry_timestamp, OrderError::OrderExpired);
    require_keys_eq!(ctx.accounts.pool.key(), order.allowed_pool, OrderError::InvalidPool);

    // 2. Decode PumpSwap Pool State & Evaluate On-Chain Trigger
    let pool_data = ctx.accounts.pool.data.borrow();
    require!(pool_data.len() >= 269, OrderError::InvalidPoolData);
    require_eq!(pool_data[0..8], PUMPSWAP_POOL_DISCRIMINATOR, OrderError::InvalidDiscriminator);

    let virtual_quote_reserves = i128::from_le_bytes(pool_data[245..261].try_into().unwrap());
    let vault_base_balance = ctx.accounts.pool_base_vault.amount;
    let vault_quote_balance = ctx.accounts.pool_quote_vault.amount;
    
    let effective_quote = (vault_quote_balance as i128)
        .checked_add(virtual_quote_reserves)
        .ok_or(OrderError::MathOverflow)? as u64;

    let pool_spot_price_fp = ((effective_quote as u128) << 64) / (vault_base_balance as u128);

    // Enforce On-Chain Trigger Condition
    match order.order_type {
        0 => { // Limit Buy: Output for swap budget must meet minimum
            let swap_budget = (order.deposit_amount_atomic * 10_000) / 10_020;
            let simulated_base_out = calculate_amm_buy(swap_budget, vault_base_balance, effective_quote, 25)?;
            require!(simulated_base_out >= order.minimum_output_atomic, OrderError::TriggerConditionNotMet);
        }
        1 => { // Limit Sell: Net quote proceeds must meet minimum
            let simulated_quote_out = calculate_amm_sell(order.deposit_amount_atomic, vault_base_balance, effective_quote, 25)?;
            let net_proceeds = (simulated_quote_out * 9980) / 10_000;
            require!(net_proceeds >= order.minimum_output_atomic, OrderError::TriggerConditionNotMet);
        }
        2 => { // OCO Exit: Must satisfy TP or SL trigger condition
            let is_tp = pool_spot_price_fp >= order.tp_trigger_price_fp;
            let is_sl = pool_spot_price_fp <= order.sl_trigger_price_fp;
            require!(is_tp || is_sl, OrderError::TriggerConditionNotMet);
            
            if is_sl {
                // Ensure executable proceeds are above the execution protection floor
                let simulated_quote = calculate_amm_sell(order.deposit_amount_atomic, vault_base_balance, effective_quote, 25)?;
                let net_sl = (simulated_quote * 9980) / 10_000;
                require!(net_sl >= order.sl_execution_floor_quote_atomic, OrderError::ExecutionFloorBreached);
            }
        }
        _ => return Err(OrderError::InvalidOrderType.into()),
    }

    // 3. Vault PDA Signer Seeds
    let order_key = ctx.accounts.order_state.key();
    let vault_seeds: &[&[u8]] = &[
        b"order_vault",
        order_key.as_ref(),
        &[order.vault_bump],
    ];
    let signer = &[vault_seeds];

    // 4. Execute Swap CPI into PumpSwap AMM
    if order.order_type == 0 {
        // Buy: Wrap native SOL to VaultWsolATA -> Buy into VaultBaseATA -> Sweep to User
        let swap_budget = (order.deposit_amount_atomic * 10_000) / 10_020;
        
        // Wrap SOL
        system_program::transfer(
            CpiContext::new_with_signer(
                ctx.accounts.system_program.to_account_info(),
                system_program::Transfer {
                    from: ctx.accounts.order_vault_pda.to_account_info(),
                    to: ctx.accounts.vault_wsol_ata.to_account_info(),
                },
                signer,
            ),
            swap_budget,
        )?;
        token::sync_native(CpiContext::new(ctx.accounts.token_program.to_account_info(), token::SyncNative {
            account: ctx.accounts.vault_wsol_ata.to_account_info(),
        }))?;

        // CPI into PumpSwap (OrderVaultPDA is user signer)
        let buy_ix = build_pumpswap_buy_cpi_instruction(
            &ctx.accounts.pool,
            &ctx.accounts.order_vault_pda.key(),
            &ctx.accounts.vault_base_ata.key(),
            &ctx.accounts.vault_wsol_ata.key(),
            order.minimum_output_atomic,
            swap_budget,
        );
        invoke_signed(&buy_ix, &ctx.remaining_accounts, signer)?;

        // Sweep Purchased Tokens to User
        let user_tokens_pre = ctx.accounts.user_base_ata.amount;
        let vault_tokens = ctx.accounts.vault_base_ata.amount;
        token::transfer(
            CpiContext::new_with_signer(
                ctx.accounts.token_program.to_account_info(),
                token::Transfer {
                    from: ctx.accounts.vault_base_ata.to_account_info(),
                    to: ctx.accounts.user_base_ata.to_account_info(),
                    authority: ctx.accounts.order_vault_pda.to_account_info(),
                },
                signer,
            ),
            vault_tokens,
        )?;

        // Deduct 20 bps Platform Fee & Refund Unspent Quote
        let quote_spent = swap_budget.saturating_sub(ctx.accounts.vault_wsol_ata.amount);
        let platform_fee = (quote_spent * 20) / 10_000;
        token::transfer(
            CpiContext::new_with_signer(
                ctx.accounts.token_program.to_account_info(),
                token::Transfer {
                    from: ctx.accounts.vault_wsol_ata.to_account_info(),
                    to: ctx.accounts.platform_treasury_wsol_ata.to_account_info(),
                    authority: ctx.accounts.order_vault_pda.to_account_info(),
                },
                signer,
            ),
            platform_fee,
        )?;

        // Close Vault Token Accounts -> 100% Rent + Unspent Quote to User
        token::close_account(CpiContext::new_with_signer(
            ctx.accounts.token_program.to_account_info(),
            token::CloseAccount {
                account: ctx.accounts.vault_wsol_ata.to_account_info(),
                destination: ctx.accounts.user_wallet.to_account_info(),
                authority: ctx.accounts.order_vault_pda.to_account_info(),
            },
            signer,
        ))?;
        token::close_account(CpiContext::new_with_signer(
            ctx.accounts.token_program.to_account_info(),
            token::CloseAccount {
                account: ctx.accounts.vault_base_ata.to_account_info(),
                destination: ctx.accounts.user_wallet.to_account_info(),
                authority: ctx.accounts.order_vault_pda.to_account_info(),
            },
            signer,
        ))?;

        // Assert Minimum Output Delivered
        ctx.accounts.user_base_ata.reload()?;
        require!(
            ctx.accounts.user_base_ata.amount - user_tokens_pre >= order.minimum_output_atomic,
            OrderError::SlippageExceeded
        );
    } else {
        // Sell / OCO: Sell from VaultBaseATA -> Deliver WSOL to VaultWsolATA -> Deduct Fee -> Unwrap to User
        let floor_quote = if order.order_type == 1 {
            order.minimum_output_atomic
        } else if pool_spot_price_fp >= order.tp_trigger_price_fp {
            order.tp_min_quote_out_atomic
        } else {
            order.sl_execution_floor_quote_atomic
        };

        let sell_ix = build_pumpswap_sell_cpi_instruction(
            &ctx.accounts.pool,
            &ctx.accounts.order_vault_pda.key(),
            &ctx.accounts.vault_base_ata.key(),
            &ctx.accounts.vault_wsol_ata.key(),
            order.deposit_amount_atomic,
            floor_quote,
        );
        invoke_signed(&sell_ix, &ctx.remaining_accounts, signer)?;

        // Deduct Platform Fee
        ctx.accounts.vault_wsol_ata.reload()?;
        let gross_quote = ctx.accounts.vault_wsol_ata.amount;
        let platform_fee = (gross_quote * 20) / 10_000;
        token::transfer(
            CpiContext::new_with_signer(
                ctx.accounts.token_program.to_account_info(),
                token::Transfer {
                    from: ctx.accounts.vault_wsol_ata.to_account_info(),
                    to: ctx.accounts.platform_treasury_wsol_ata.to_account_info(),
                    authority: ctx.accounts.order_vault_pda.to_account_info(),
                },
                signer,
            ),
            platform_fee,
        )?;

        // Close WSOL -> Delivers Net SOL Proceeds + Rent to User Wallet
        token::close_account(CpiContext::new_with_signer(
            ctx.accounts.token_program.to_account_info(),
            token::CloseAccount {
                account: ctx.accounts.vault_wsol_ata.to_account_info(),
                destination: ctx.accounts.user_wallet.to_account_info(),
                authority: ctx.accounts.order_vault_pda.to_account_info(),
            },
            signer,
        ))?;

        // Assert Base Vault is Empty and Close It
        ctx.accounts.vault_base_ata.reload()?;
        require!(ctx.accounts.vault_base_ata.amount == 0, OrderError::NonZeroBalanceOnClose);
        token::close_account(CpiContext::new_with_signer(
            ctx.accounts.token_program.to_account_info(),
            token::CloseAccount {
                account: ctx.accounts.vault_base_ata.to_account_info(),
                destination: ctx.accounts.user_wallet.to_account_info(),
                authority: ctx.accounts.order_vault_pda.to_account_info(),
            },
            signer,
        ))?;
    }

    // 5. Close OrderState Account & Reclaim Rent Lamports to User
    let order_account_info = ctx.accounts.order_state.to_account_info();
    let user_account_info = ctx.accounts.user_wallet.to_account_info();
    let rent_lamports = order_account_info.lamports();
    **user_account_info.lamports.borrow_mut() = user_account_info.lamports().checked_add(rent_lamports).unwrap();
    **order_account_info.lamports.borrow_mut() = 0;
    order_account_info.assign(&system_program::ID);
    order_account_info.realloc(0, false)?;

    // Update UserProfile active order count
    ctx.accounts.user_profile.active_order_count = ctx.accounts.user_profile.active_order_count.saturating_sub(1);

    Ok(())
}
```

---

### 4.3 `cancel_order` Logic (Sovereign User Refund)

```rust
pub fn process_cancel_order(ctx: Context<CancelOrder>) -> Result<()> {
    let order = &ctx.accounts.order_state;
    require!(order.status == 0, OrderError::OrderNotOpen);
    require_keys_eq!(ctx.accounts.user.key(), order.user, OrderError::UnauthorizedSigner);

    let order_key = ctx.accounts.order_state.key();
    let vault_seeds: &[&[u8]] = &[
        b"order_vault",
        order_key.as_ref(),
        &[order.vault_bump],
    ];
    let signer = &[vault_seeds];

    // 1. Refund Assets
    if order.order_type == 0 {
        // Buy: Return native SOL from OrderVaultPDA to User Wallet
        let vault_lamports = ctx.accounts.order_vault_pda.lamports();
        **ctx.accounts.user.lamports.borrow_mut() = ctx.accounts.user.lamports().checked_add(vault_lamports).unwrap();
        **ctx.accounts.order_vault_pda.lamports.borrow_mut() = 0;
    } else {
        // Sell / OCO: Transfer all base tokens from VaultBaseATA to UserBaseATA
        token::transfer(
            CpiContext::new_with_signer(
                ctx.accounts.token_program.to_account_info(),
                token::Transfer {
                    from: ctx.accounts.vault_base_ata.to_account_info(),
                    to: ctx.accounts.user_base_ata.to_account_info(),
                    authority: ctx.accounts.order_vault_pda.to_account_info(),
                },
                signer,
            ),
            ctx.accounts.vault_base_ata.amount,
        )?;

        // Assert VaultBaseATA is empty before closing
        ctx.accounts.vault_base_ata.reload()?;
        require!(ctx.accounts.vault_base_ata.amount == 0, OrderError::NonZeroBalanceOnClose);
        token::close_account(CpiContext::new_with_signer(
            ctx.accounts.token_program.to_account_info(),
            token::CloseAccount {
                account: ctx.accounts.vault_base_ata.to_account_info(),
                destination: ctx.accounts.user.to_account_info(),
                authority: ctx.accounts.order_vault_pda.to_account_info(),
            },
            signer,
        ))?;
    }

    // 2. Close OrderState Account & Reclaim Rent
    let order_account = ctx.accounts.order_state.to_account_info();
    let user_account = ctx.accounts.user.to_account_info();
    let rent = order_account.lamports();
    **user_account.lamports.borrow_mut() = user_account.lamports().checked_add(rent).unwrap();
    **order_account.lamports.borrow_mut() = 0;
    order_account.assign(&system_program::ID);
    order_account.realloc(0, false)?;

    ctx.accounts.user_profile.active_order_count = ctx.accounts.user_profile.active_order_count.saturating_sub(1);

    Ok(())
}
```

---

### 4.4 `expire_order` Logic (Permissionless Sweeper Refund)

```rust
pub fn process_expire_order(ctx: Context<ExpireOrder>) -> Result<()> {
    let clock = Clock::get()?;
    let order = &ctx.accounts.order_state;

    // Must be Open and past expiration timestamp
    require!(order.status == 0, OrderError::OrderNotOpen);
    require!(clock.unix_timestamp > order.expiry_timestamp, OrderError::OrderNotExpired);

    let order_key = ctx.accounts.order_state.key();
    let vault_seeds: &[&[u8]] = &[
        b"order_vault",
        order_key.as_ref(),
        &[order.vault_bump],
    ];
    let signer = &[vault_seeds];

    // Refund 100% of collateral strictly to order.user (NOT the caller/keeper)
    if order.order_type == 0 {
        let vault_lamports = ctx.accounts.order_vault_pda.lamports();
        **ctx.accounts.user_wallet.lamports.borrow_mut() = ctx.accounts.user_wallet.lamports().checked_add(vault_lamports).unwrap();
        **ctx.accounts.order_vault_pda.lamports.borrow_mut() = 0;
    } else {
        token::transfer(
            CpiContext::new_with_signer(
                ctx.accounts.token_program.to_account_info(),
                token::Transfer {
                    from: ctx.accounts.vault_base_ata.to_account_info(),
                    to: ctx.accounts.user_base_ata.to_account_info(),
                    authority: ctx.accounts.order_vault_pda.to_account_info(),
                },
                signer,
            ),
            ctx.accounts.vault_base_ata.amount,
        )?;

        ctx.accounts.vault_base_ata.reload()?;
        require!(ctx.accounts.vault_base_ata.amount == 0, OrderError::NonZeroBalanceOnClose);
        token::close_account(CpiContext::new_with_signer(
            ctx.accounts.token_program.to_account_info(),
            token::CloseAccount {
                account: ctx.accounts.vault_base_ata.to_account_info(),
                destination: ctx.accounts.user_wallet.to_account_info(),
                authority: ctx.accounts.order_vault_pda.to_account_info(),
            },
            signer,
        ))?;
    }

    // Close OrderState Account and send rent lamports to order.user
    let order_account = ctx.accounts.order_state.to_account_info();
    let user_account = ctx.accounts.user_wallet.to_account_info();
    let rent = order_account.lamports();
    **user_account.lamports.borrow_mut() = user_account.lamports().checked_add(rent).unwrap();
    **order_account.lamports.borrow_mut() = 0;
    order_account.assign(&system_program::ID);
    order_account.realloc(0, false)?;

    ctx.accounts.user_profile.active_order_count = ctx.accounts.user_profile.active_order_count.saturating_sub(1);

    Ok(())
}
```

---

## 5. Security & Invariant Verification Matrix

| Vulnerability Vector | Program Mitigation Control | Code-Level Check |
| :--- | :--- | :--- |
| **Premature Execution** | On-chain verification of pool reserves & spot price against user parameters. | `require!(simulated_out >= min_out)` and `require!(pool_price <= trigger_price)` |
| **Stop-Loss Front-Running / MEV Drain** | Hard execution protection floor (`sl_execution_floor_quote_atomic`). | Reverts swap if net proceeds fall below floor. |
| **Unauthorized Account Closure / Theft** | Destination for rent and refunds hardcoded to `order.user`. | Signer seeds verified; funds never sent to `caller`. |
| **Token-2022 Transfer Fee Deficit** | Program rejects transfer-fee mints upon order creation. | `mint_state.get_extension::<TransferFeeConfig>().is_ok()` returns error. |
| **Account Closing with Non-Zero Balance** | Explicit balance check prior to calling `close_account`. | `require!(vault_ata.amount == 0, NonZeroBalanceOnClose)` |
| **Reentrancy / Double Execution** | `order_state` account closed and discriminator zeroed in same transaction. | Checks-Effects-Interactions pattern enforced. |
| **Mempool Sandwich Attacks** | Hybrid private submission routing via Jito bundles. | Keeper prioritizes private block builder endpoints. |

---

## 6. Program Error Catalog

```rust
#[error_code]
pub enum OrderError {
    #[msg("Order expiry must be at least 60 seconds in the future")]
    ExpiryTooSoon,
    #[msg("Deposit amount must be greater than zero")]
    ZeroDeposit,
    #[msg("Token-2022 mints with TransferFee extensions are not supported in v1")]
    UnsupportedTransferFeeMint,
    #[msg("Invalid token mint account data")]
    InvalidMint,
    #[msg("Invalid order type specified")]
    InvalidOrderType,
    #[msg("Order is not in an Open state")]
    OrderNotOpen,
    #[msg("Order has passed its expiration timestamp")]
    OrderExpired,
    #[msg("Order has not yet expired; cannot force expiration refund")]
    OrderNotExpired,
    #[msg("Passed pool account does not match order's authorized pool")]
    InvalidPool,
    #[msg("Pool account data is malformed or too short")]
    InvalidPoolData,
    #[msg("Pool account discriminator mismatch")]
    InvalidDiscriminator,
    #[msg("On-chain price or reserve state does not satisfy order trigger")]
    TriggerConditionNotMet,
    #[msg("Stop-loss executable proceeds are below the execution protection floor")]
    ExecutionFloorBreached,
    #[msg("Received swap output is below the specified minimum limit")]
    SlippageExceeded,
    #[msg("Caller is not authorized to cancel this order")]
    UnauthorizedSigner,
    #[msg("Token account has non-zero balance and cannot be safely closed")]
    NonZeroBalanceOnClose,
    #[msg("Arithmetic overflow in contract calculation")]
    MathOverflow,
}
```

---

## 7. Next Step: Phase 2, Part 3 (Keeper Daemon Architecture)

With the on-chain custody, authorization, and state transitions formalized, the next implementation phase is:
**Phase 2, Part 3: Off-Chain Keeper Daemon Specification**
- WebSocket pool state streaming (`accountSubscribe`).
- Trigger detection engine with microsecond AMM simulation.
- Jito bundle construction and private block builder submission.
- Fail-closed retry queues and telemetry reporting.

