# Phase 2, Part 1: Define Limit-Order Behavior (PumpSwap)

**Document Version**: 1.0.0  
**Status**: Specification Complete  
**Scope**: PumpSwap AMM (`pAMMBay6oceH9fJKBRHGP5D4bD4sWpmSwMn52FMfXEA`)  
**Target Architecture**: On-Chain Solana Anchor/Native Order Program + Off-Chain Keeper Daemon  

---

## 1. Executive Summary & Chosen v1 Behavior

This document defines the formal behavioral and execution specification for **Phase 2, Part 1: Limit Orders** for the Solana Trading Terminal, dedicated strictly to **PumpSwap AMM pools**. 

### Core v1 Behavior Summary

1. **Order Types Supported**:
   - **Limit Buy**: Buyer deposits quote asset (SOL/WSOL) into an isolated Order Vault PDA; executes when executable token output meets or exceeds the user's limit.
   - **Limit Sell**: Seller deposits base SPL tokens into an isolated Order Vault PDA; executes when executable quote proceeds meet or exceed the user's limit.
   - **Position Exits (Linked OCO Pair)**: Take-Profit (TP) and Stop-Loss (SL) are configured as a **single linked OCO (One-Cancels-the-Other) Order PDA**. When either exit condition triggers and completes, the order transitions to `Filled`, automatically terminating the alternate exit condition and preventing double-spending.
2. **Stop-Loss Decoupling**:
   - **Trigger condition** (when to attempt execution) is strictly decoupled from **execution protection** (minimum acceptable proceeds floor).
   - If market price breaches the stop trigger, the keeper attempts execution; however, if real proceeds fall below the execution floor, the transaction reverts and the order remains open for subsequent retries. A stop-loss **cannot guarantee execution at its trigger price**.
3. **Execution Model**:
   - **Atomic Full-Amount Execution** (not exchange-style Fill-or-Kill). Every valid execution attempt atomically swaps 100% of the deposited order quantity. If liquidity is insufficient or the minimum proceeds floor is violated, the transaction reverts atomically via Solana VM semantics, leaving the order in state `Open` for keeper retries.
4. **Non-Custodial Escrow & CPI**:
   - User funds are held in order-specific Program-Derived Address (PDA) vaults.
   - The off-chain keeper **never receives or accesses the user's private key**.
   - The on-chain program uses PDA seeds to execute Cross-Program Invocations (CPI) into PumpSwap, managing the temporary WSOL account and returning any unspent dust directly to the user.
5. **Explicit Expiry & Sovereign Cancellation**:
   - Orders carry an on-chain `expiry_timestamp`. Expiration does not execute autonomously; an on-chain refund transaction must be submitted by the user or keeper to reclaim funds.
   - In a cancel/execute race, whichever transaction confirms first on-chain determines the state; the UI reflects the confirmed on-chain truth without optimistic assumptions.

---

## 2. Mathematical Modeling & Trigger Price Measurement

### 2.1 The PumpSwap AMM Invariant

PumpSwap is a modified constant-product AMM governed by the program `pAMMBay6oceH9fJKBRHGP5D4bD4sWpmSwMn52FMfXEA`. As verified in [pool.rs](file:///C:/Users/mprem/.gemini/antigravity-ide/scratch/solana-trading-bot/crates/protocol-pumpswap/src/pool.rs#L207-L210), the canonical pool account layout maintains:
- `base_reserve` ($B$): Exact token balance held in `pool.base_account`.
- `vault_quote_balance`: Exact WSOL/lamport balance held in `pool.quote_account`.
- `virtual_quote_reserves` ($V_q$): An on-chain signed `i128` offset stored at byte offset 245 of the pool state.

The **Effective Quote Reserve** ($Q$) is defined as:
$$Q = \text{vault\_quote\_balance} + V_q$$

The invariant governing trade execution is:
$$(B - \Delta B) \cdot (Q + \Delta Q_{\text{net}}) = B \cdot Q$$

### 2.2 Pool Spot Price vs. Executable Order Price

A fundamental retail failure mode is assuming that an order will fill because the "spot price" touched the limit. Spot price represents the marginal price for an infinitesimal transaction ($\Delta \to 0$):

$$P_{\text{spot}} = \frac{Q}{B} \quad \left(\text{in lamports per base atomic unit}\right)$$

Adjusted for token mint decimals ($D_{\text{base}}$) and SOL quote decimals ($D_{\text{quote}} = 9$):

$$P_{\text{spot, human}} = P_{\text{spot}} \cdot 10^{(D_{\text{base}} - 9)}$$

#### Size-Dependent Price Impact & Executable Price
Every discrete order of size $S$ moves the AMM curve. The **executable price** incorporates size-dependent price impact, PumpSwap dynamic pool fees, and terminal platform fees:

1. **For a Buy of size $S_{\text{quote}}$ (in lamports)**:
   - PumpSwap fee $F_{\text{amm}}$ (in bps) is deducted from the input:
     $$\Delta Q_{\text{net}} = S_{\text{quote}} \cdot \frac{10,000 - F_{\text{amm}}}{10,000}$$
   - Gross base tokens received from AMM:
     $$\Delta B = \frac{\Delta Q_{\text{net}} \cdot B}{Q + \Delta Q_{\text{net}}}$$
   - Executable Buy Price:
     $$P_{\text{exec, buy}} = \frac{S_{\text{quote}}}{\Delta B} > P_{\text{spot}}$$

2. **For a Sell of size $S_{\text{base}}$ (in atomic base tokens)**:
   - Gross quote generated by AMM:
     $$\Delta Q_{\text{gross}} = \frac{S_{\text{base}} \cdot Q}{B + S_{\text{base}}}$$
   - Net quote proceeds after PumpSwap AMM fee $F_{\text{amm}}$:
     $$\Delta Q_{\text{net}} = \Delta Q_{\text{gross}} \cdot \frac{10,000 - F_{\text{amm}}}{10,000}$$
   - Platform fee (20 bps) deducted:
     $$\Delta Q_{\text{user}} = \Delta Q_{\text{net}} \cdot \frac{10,000 - 20}{10,000}$$
   - Executable Sell Price:
     $$P_{\text{exec, sell}} = \frac{\Delta Q_{\text{user}}}{S_{\text{base}}} < P_{\text{spot}}$$

> **Behavior Rule**: A Limit Buy or Limit Sell order trigger condition **must never evaluate against $P_{\text{spot}}$ alone**. Trigger conditions must be evaluated against the simulated executable proceeds $\Delta B$ or $\Delta Q_{\text{user}}$.

### 2.3 Fee Structure & Derivation

Execution math accounts for two distinct layers of fees:
1. **PumpSwap AMM Dynamic Fees ($F_{\text{amm}}$)**:
   - Base fee (LP + Protocol): Typically 25 bps ($0.25\%$).
   - Creator fee: `creator_fee_bps` stored in the pool account or derived from `pfeeUxB...` `FeeConfig` based on the pool's market cap threshold ([pool.rs](file:///C:/Users/mprem/.gemini/antigravity-ide/scratch/solana-trading-bot/crates/protocol-pumpswap/src/pool.rs#L139-L160)).
   - Total $F_{\text{amm}} = \text{base\_fee\_bps} + \text{creator\_fee\_bps}$.
2. **Platform Protocol Fee**:
   - Fixed at `20 bps` ($0.20\%$) according to [crates/shared-types/src/fee.rs](file:///C:/Users/mprem/.gemini/antigravity-ide/scratch/solana-trading-bot/crates/shared-types/src/fee.rs#L12).
   - Collected in quote currency (SOL/WSOL) upon fill and transferred to `CONFIGURED_PLATFORM_TREASURY` (`AnWnLUpa1ohdgp3WRmhPpxXEusmcEDZNtYTsCM8qq9eH`).

### 2.4 Mandatory On-Chain Trigger Verification

An order program **must never rely solely on keeper honesty** to decide when a trade condition has occurred. If the program only checked that the order is open and that the output meets a slippage floor, an adversary or malicious keeper could prematurely trigger an order at an unfavorable time (such as triggering a stop-loss when price has not dropped, dumping the user's tokens, or triggering a limit buy before the dip occurs).

**On-Chain Verification Rule**:
When `execute_order` is invoked, the program must **directly inspect and verify the on-chain PumpSwap pool account state** before performing any CPI:
1. **Discriminator & Program Validation**:
   - The program asserts `pool.owner == PUMP_AMM_PROGRAM`.
   - The program asserts `pool.data[0..8] == PUMPSWAP_POOL_DISCRIMINATOR` ([pool.rs](file:///C:/Users/mprem/.gemini/antigravity-ide/scratch/solana-trading-bot/crates/protocol-pumpswap/src/pool.rs#L11)).
   - The program asserts `pool.key() == order.allowed_pool`.
2. **Reserves & Trigger Evaluation**:
   - The program reads the base vault balance $B$ and quote vault balance $Q_{\text{vault}}$ directly from the pool's token vault accounts ([pool.rs](file:///C:/Users/mprem/.gemini/antigravity-ide/scratch/solana-trading-bot/crates/protocol-pumpswap/src/pool.rs#L223-L232)).
   - The program reads `virtual_quote_reserves` ($V_q$) from byte offset 245 of `pool.data` and calculates $Q_{\text{effective}} = Q_{\text{vault}} + V_q$.
   - **For Limit Buy**:
     $$\text{SimulatedOutput}(Q_{\text{swap\_budget}}, B, Q_{\text{effective}}) \ge \text{order.minimum\_base\_output\_atomic}$$
   - **For Limit Sell**:
     $$\text{SimulatedNetQuoteProceeds}(B_{\text{deposit}}, B, Q_{\text{effective}}) \ge \text{order.minimum\_quote\_output\_atomic}$$
   - **For Take-Profit**:
     $$P_{\text{pool\_spot}} = \frac{Q_{\text{effective}}}{B} \ge \text{order.tp\_trigger\_price\_fp}$$
   - **For Stop-Loss**:
     $$P_{\text{pool\_spot}} = \frac{Q_{\text{effective}}}{B} \le \text{order.sl\_trigger\_price\_fp}$$
3. **Fail-Closed Execution**:
   - If the current on-chain pool state does not strictly satisfy the trigger condition, the instruction fails immediately with `TriggerConditionNotMet`. Execution aborts with zero token movement.

---

## 3. Order Types & Behavioral Specifications

### 3.1 Limit Buy Order: Budget Partitioning & Fee Math
* **Intent**: Accumulate tokens when the price drops to or below a specified level.
* **Deposited Collateral**: $Q_{\text{deposit}}$ lamports (native SOL) deposited into Order Vault PDA.
* **Stored Parameters**:
  - `deposit_quote_atomic`: Exact lamports deposited ($Q_{\text{deposit}}$).
  - `minimum_base_output_atomic`: Strict floor of base tokens ($B_{\text{min}}$).
  - `allowed_pool`: Pubkey of the canonical PumpSwap pool.
* **Budget Partitioning & Fee Math**:
  PumpSwap's native `buy` instruction specifies `(base_amount_out, max_quote_in)`. To ensure the user's total deposit covers both the AMM swap and the 20 bps platform fee without underfunding or overdraft:
  1. **Maximum Swap Quote Budget ($Q_{\text{swap\_budget}}$)**:
     $$Q_{\text{swap\_budget}} = \left\lfloor \frac{Q_{\text{deposit}} \times 10,000}{10,020} \right\rfloor$$
  2. **Reserved Platform Fee ($Q_{\text{fee\_reserved}}$)**:
     $$Q_{\text{fee\_reserved}} = Q_{\text{deposit}} - Q_{\text{swap\_budget}}$$
  3. **PumpSwap CPI Parameters**:
     - `base_amount_out`: Set to $B_{\text{min}}$ (or the calculated base tokens at the limit price).
     - `max_quote_in`: Set strictly to $Q_{\text{swap\_budget}}$.
  4. **Post-Swap Settlement & Refund**:
     - PumpSwap executes and consumes $Q_{\text{spent}} \le Q_{\text{swap\_budget}}$.
     - The exact platform fee is assessed on actual quote spent:
       $$F_{\text{actual}} = \left\lfloor \frac{Q_{\text{spent}} \times 20}{10,000} \right\rfloor$$
     - $F_{\text{actual}}$ is transferred from the vault to `CONFIGURED_PLATFORM_TREASURY`.
     - **Unspent Refund**: The entire residual amount:
       $$Q_{\text{refund}} = (Q_{\text{swap\_budget}} - Q_{\text{spent}}) + (Q_{\text{fee\_reserved}} - F_{\text{actual}}) = Q_{\text{deposit}} - Q_{\text{spent}} - F_{\text{actual}}$$
       is unwrapped and refunded directly to the user's native SOL wallet in the same transaction. Every unspent lamport is preserved.

### 3.2 Limit Sell Order
* **Intent**: Exit token position into SOL at a favorable upward target price.
* **Deposited Collateral**: $B_{\text{deposit}}$ base tokens locked in Order Vault PDA.
* **Stored Parameters**:
  - `deposit_base_atomic`: Exact tokens to sell.
  - `minimum_quote_output_atomic`: Net lamports (after all AMM and platform fees) that must be credited to user wallet.
  - `allowed_pool`: Pubkey of the canonical PumpSwap pool.
* **Trigger & Execution Rule**:
  $$\text{SimulatedNetQuoteProceeds}(\text{Pool}, B_{\text{deposit}}) \ge \text{minimum\_quote\_output\_atomic}$$
  If valid, keeper submits `execute_sell`.

### 3.3 Position Exit Orders: Linked OCO (Take-Profit & Stop-Loss)

For an open token position, traders require both an upside exit (Take-Profit) and a downside risk-control exit (Stop-Loss). 

#### Why Separate Orders Fail
If Take-Profit and Stop-Loss were two independent limit orders:
- They would require **2x token collateral** (double custody), or
- If relying on off-chain balance checks, a rapid market move could trigger both simultaneously, leading to double-execution failure or racing reentrancy bugs.

#### The Linked OCO Position Exit Architecture
Take-Profit and Stop-Loss are modeled on-chain as a **single OCO Order State PDA**:

```rust
pub struct OcoOrderState {
    pub user: Pubkey,
    pub pool: Pubkey,
    pub base_mint: Pubkey,
    pub token_amount_atomic: u64,
    
    // Take-Profit Parameters (Upside)
    pub tp_trigger_price_fp: u128,          // Fixed-point price threshold
    pub tp_min_quote_out_atomic: u64,       // Exact proceeds floor for TP
    
    // Stop-Loss Parameters (Downside Risk Protection)
    pub sl_trigger_price_fp: u128,          // Stop trigger threshold
    pub sl_execution_floor_quote_atomic: u64, // Execution protection floor
    
    pub expiry_timestamp: i64,
    pub status: OrderStatus,
    pub bump: u8,
}
```

#### Decoupling the Stop-Loss Trigger from Execution Protection
A stop-loss operates fundamentally differently from a limit order:
1. **Trigger Condition (When to attempt trade)**:
   - Evaluated as: $\text{CurrentPrice} \le \text{sl\_trigger\_price\_fp}$.
   - Once pool spot price reaches or breaks below this boundary, the keeper is authorized to submit execution.
2. **Execution Protection Floor (`sl_execution_floor_quote_atomic`)**:
   - The user cannot guarantee execution at the trigger price because Solana is an asynchronous blockchain with block production intervals (~400ms) and AMM liquidity slippage.
   - The `sl_execution_floor_quote_atomic` represents the **absolute minimum acceptable proceeds** below which the user refuses to sell (protecting against sandwich attacks or zero-liquidity drain).
3. **Execution Failure & Retry Behavior**:
   - If the price crosses the stop trigger ($P \le P_{\text{stop}}$) but current executable proceeds fall below `sl_execution_floor_quote_atomic`:
     - The on-chain swap reverts.
     - The order **remains `Open`** and retries according to keeper policy.
     - The UI flags `Triggered · Retrying (Proceeds below execution floor)`.
     - **Explicit User Guarantee**: A stop-loss **cannot guarantee execution** at its trigger price in an illiquid or gapping market.

---

## 4. Execution Model: Atomic Full-Amount Execution

### 4.1 "Atomic Full-Amount" vs. Exchange "Fill-or-Kill"
* We reject the term "Fill-or-Kill" because in traditional exchange order books, "Fill-or-Kill" means: *"Fill immediately upon arrival, or immediately cancel and delete the order."*
* On Solana, order books do not exist for PumpSwap AMMs. Our model is **Atomic Full-Amount Execution**:
  1. **Atomic**: Every on-chain attempt executes the full deposit in one transaction. If the output constraint fails, the transaction reverts completely; no partial balance changes occur.
  2. **Persistent**: A failed attempt **does not kill or cancel the order**. The order remains in the `Open` state on-chain, permitting the keeper to retry when pool liquidity or pricing improves.

### 4.2 Rejection of Partial Fills in v1
* **Decision**: v1 orders strictly execute 100% of the deposited order quantity. Partial fills are explicitly deferred.
* **Technical Rationale**:
  - Tracking partial fills requires updating remaining balances, emitting partial fill accounting, and managing residual token "dust" (fractions of a cent) that cannot be traded due to minimum rent/fee constraints.
  - Keeper gas fees on Solana (~0.00005–0.0005 SOL) make multi-step micro fills uneconomical for small orders.
  - Eliminates state contention and race conditions between user cancellation and partial fill transactions.

### 4.3 Keeper Off-Chain Retry Policy
If an order's trigger is met but execution fails (reverts):
- **Attempt 1**: Immediate re-simulation against freshest confirmed blockhash.
- **Attempts 2–4**: Linear backoff (500ms, 1000ms, 2000ms) if failure was caused by transient MEV competition or lock contention.
- **Slippage Floor Breach**: If execution fails because real proceeds are below the execution protection floor, the keeper throttles execution until pool reserves shift back within the allowable threshold.
- **Failure Cap**: After 10 consecutive on-chain reverts, the keeper suspends active polling for that order and marks the local status as `Failed/Retryable`, requesting user review in the UI.

---

## 5. On-Chain Custody, Funding & PumpSwap CPI Architecture

## 5. On-Chain Custody, Vault Architecture & PumpSwap CPI Flow

### 5.1 Concrete Account & Vault Architecture

To eliminate ambiguity regarding custody, transfers, wrapping, and signing, the system defines four explicit account roles:

```mermaid
classDiagram
    class OrderState {
        +Pubkey user
        +u64 order_id
        +Pubkey pool
        +Pubkey base_mint
        +u64 deposit_amount_atomic
        +u64 minimum_output_atomic
        +i64 expiry_timestamp
        +OrderStatus status
        +u8 state_bump
        +u8 vault_bump
    }
    class OrderVaultPDA {
        <<System-Owned PDA>>
        seeds: ["order_vault", order_state.key()]
        Holds native SOL lamports (for Buy)
        Authority of vault_base_ata & vault_wsol_ata
    }
    class VaultBaseATA {
        <<SPL / Token-2022 Account>>
        Owner: OrderVaultPDA
        Mint: order.base_mint
        Holds deposited tokens (Sell/OCO) or received tokens (Buy)
    }
    class VaultWsolATA {
        <<SPL Token Account>>
        Owner: OrderVaultPDA
        Mint: WSOL
        Holds wrapped SOL for AMM swap & fee deduction
    }

    OrderState --> OrderVaultPDA : Authority & Seeds
    OrderVaultPDA --> VaultBaseATA : Owns
    OrderVaultPDA --> VaultWsolATA : Owns
```

1. **`OrderState` (Program-Owned Data Account)**:
   - **Derivation**: `[b"order", user_pubkey.as_ref(), &order_id_u64.to_le_bytes()]` under the Order Program.
   - **Role**: Stores order parameters, triggers, limits, status flag, and bump seeds.
   - **ID Uniqueness**: `order_id_u64` must be monotonically increasing per user; reusing an existing ID fails on initialization (`AccountAlreadyInitialized`).
2. **`OrderVaultPDA` (System-Owned Authority PDA)**:
   - **Derivation**: `[b"order_vault", order_state.key().as_ref()]` under the Order Program.
   - **Role**: A system account with zero data allocation, holding native lamports (for buy orders) and serving as the signing authority for all vault token accounts.
   - **Signing**: Signs via `invoke_signed` using seeds `[b"order_vault", order_state.key().as_ref(), &[vault_bump]]`.
3. **`VaultWsolATA` (PDA-Owned WSOL Token Account)**:
   - **Derivation**: `get_associated_token_address(order_vault_pda, WSOL_MINT)`.
   - **Role**: Created ephemerally or funded on execution to hold WSOL during PumpSwap AMM interaction.
4. **`VaultBaseATA` (PDA-Owned Base Token Account)**:
   - **Derivation**: `get_associated_token_address(order_vault_pda, base_mint)`.
   - **Role**: Holds the base tokens deposited for Limit Sells / OCO exits, or receives tokens from PumpSwap during Limit Buys before transferring to the user.

### 5.2 PumpSwap Signer & Token Account Binding in CPI

PumpSwap's canonical buy and sell instructions strictly enforce that the token accounts passed in the instruction must belong to the `user` signer ([instructions.rs](file:///C:/Users/mprem/.gemini/antigravity-ide/scratch/solana-trading-bot/crates/protocol-pumpswap/src/instructions.rs#L45-L48)):
```rust
let user_base_ata = get_associated_token_address_with_program_id(user, &pool.base_mint, base_program);
let user_quote_ata = get_associated_token_address_with_program_id(user, &pool.quote_mint, quote_program);
```

Because PumpSwap validates `user_base_ata.owner == user` and `user_quote_ata.owner == user`, **the user's personal wallet ATA cannot be passed directly into the PumpSwap CPI instruction slot**. 

Instead, the **OrderVaultPDA acts as the PumpSwap `user` signer**, and all tokens flow through the vault's ATAs before being swept to the user:

```mermaid
sequenceDiagram
    autonumber
    actor Keeper as Off-Chain Keeper
    participant Program as Order Program
    participant VaultPDA as Order Vault PDA
    participant VaultWSOL as Vault WSOL ATA
    participant VaultBase as Vault Base ATA
    participant PumpSwap as PumpSwap AMM
    actor UserATA as User Personal ATA
    actor UserWallet as User Native Wallet
    actor Treasury as Platform Treasury

    Keeper->>Program: execute_order(order_pda, pool, ...)
    Program->>Program: 1. Verify Trigger Condition on-chain against pool state
    Program->>Program: 2. Partition Budget: Q_swap_budget vs Q_fee_reserved
    
    rect rgb(20, 25, 35)
        Note over Program,PumpSwap: Phase 1: CPI Execution into PumpSwap
        Program->>VaultWSOL: Create & Fund WSOL ATA from Vault PDA native lamports
        Program->>VaultWSOL: sync_native()
        Program->>VaultBase: Idempotently create Vault Base ATA
        Program->>PumpSwap: CPI: buy(base_amount_out, max_quote_in)<br/>[Signer: Order Vault PDA seeds]<br/>[user_quote: VaultWSOL, user_base: VaultBase]
        PumpSwap-->>VaultBase: Credit Purchased Base Tokens
        PumpSwap-->>VaultWSOL: Retain unspent quote lamports
    end

    rect rgb(25, 30, 20)
        Note over Program,UserWallet: Phase 2: Post-Swap Settlement & Sweeping
        Program->>UserATA: Transfer Base Tokens from VaultBase to UserATA (CPI)
        Program->>VaultBase: close_account(VaultBase) -> Return rent to UserWallet
        Program->>Treasury: Transfer 20 bps Platform Fee from VaultWSOL
        Program->>UserWallet: close_account(VaultWSOL) -> Return unspent SOL + rent to UserWallet
    end

    Program->>Program: Assert UserATA received >= minimum_base_output_atomic
    Program->>UserWallet: Close order_state -> Return rent lamports to UserWallet
    Program-->>Keeper: Order Execution Confirmed
```

#### Detailed Step-by-Step Execution Lifecycle:

#### A. Limit Buy Execution Lifecycle:
1. **Trigger Check**: Program decodes `pool.data` and asserts on-chain reserves satisfy $\text{SimulatedOutput}(Q_{\text{swap\_budget}}) \ge B_{\text{min}}$.
2. **WSOL Funding**: Program transfers $Q_{\text{deposit}}$ lamports from `OrderVaultPDA` into `VaultWsolATA` and calls `sync_native`.
3. **PumpSwap CPI**:
   - `user`: `OrderVaultPDA` (passes PDA seeds as signer).
   - `user_quote_ata`: `VaultWsolATA`.
   - `user_base_ata`: `VaultBaseATA`.
   - Arguments: `base_amount_out = B_min`, `max_quote_in = Q_swap_budget`.
4. **Token Sweep to User**:
   - Program invokes `spl_token::instruction::transfer` (signed by `OrderVaultPDA` seeds) transferring all base tokens from `VaultBaseATA` to `order.user_base_ata`.
   - Program asserts $\Delta \text{UserTokens} \ge B_{\text{min}}$.
5. **Fee Deduction & Sweep**:
   - Actual quote consumed $Q_{\text{spent}}$ is measured. Platform fee $F = \left\lfloor \frac{Q_{\text{spent}} \times 20}{10,000} \right\rfloor$ is transferred from `VaultWsolATA` to `CONFIGURED_PLATFORM_TREASURY`.
6. **Account Closure & Rent Sweep**:
   - `VaultWsolATA` is closed via `close_account` with destination `order.user`, unwrapping all unspent quote SOL and returning rent lamports to the user's wallet.
   - `VaultBaseATA` is closed via `close_account` with destination `order.user`.
   - `OrderState` account is closed, returning rent to `order.user`.

#### B. Limit Sell / OCO Execution Lifecycle:
1. **Trigger Check**:
   - For Limit Sell: Current on-chain pool quote proceeds $\ge \text{minimum\_quote\_output\_atomic}$.
   - For Take-Profit: Pool spot price $\ge \text{tp\_trigger\_price\_fp}$.
   - For Stop-Loss: Pool spot price $\le \text{sl\_trigger\_price\_fp}$.
2. **Slippage Protection Check**:
   - If stop-loss triggered but simulated proceeds fall below `sl_execution_floor_quote_atomic`, execution fails closed immediately.
3. **PumpSwap CPI**:
   - `user`: `OrderVaultPDA` (passes PDA seeds as signer).
   - `user_base_ata`: `VaultBaseATA` (holding deposited tokens).
   - `user_quote_ata`: `VaultWsolATA` (created idempotently).
   - Arguments: `amount_in = token_amount_atomic`, `min_quote_out = floor_quote_atomic`.
4. **Fee Deduction & Unwrapping**:
   - PumpSwap delivers WSOL into `VaultWsolATA`.
   - Program transfers 20 bps platform fee to `CONFIGURED_PLATFORM_TREASURY`.
   - Program calls `close_account` on `VaultWsolATA` with destination `order.user`, delivering native SOL proceeds directly to user wallet.
5. **Account Closure**:
   - Program asserts `VaultBaseATA` balance is exactly 0 and closes it.
   - Program closes `OrderState` account and returns rent to `order.user`.

---

## 6. Order Lifecycle, State Transitions & UI Semantics

### 6.1 State Machine

```mermaid
stateDiagram-v2
    [*] --> Creation: User drafts order in desktop UI
    Creation --> Open: User signs deposit tx (Confirmed on-chain)
    
    Open --> TriggerDetected: Keeper identifies price condition met
    TriggerDetected --> ExecutionAttempted: Keeper submits execute_order tx
    
    ExecutionAttempted --> Filled: Tx confirms on-chain (Output >= Floor)
    ExecutionAttempted --> Open: Tx reverts on-chain (Slippage / Race)
    ExecutionAttempted --> FailedRetryable: 10 consecutive reverts / extreme divergence
    
    Open --> Expired: Clock > expiry_timestamp (Pending refund tx)
    Expired --> Refunded: expire_order tx confirms on-chain
    
    Open --> CancellationPending: User submits cancel tx
    CancellationPending --> Cancelled: cancel_order tx confirms on-chain
    CancellationPending --> Filled: Keeper execute_order confirmed first (Race lost)
    
    Filled --> [*]
    Refunded --> [*]
    Cancelled --> [*]
```

### 6.2 Status Definitions & User-Facing Meanings

| Status Code | Display Tag | User-Facing Explanation | Underlying Technical State |
| :--- | :--- | :--- | :--- |
| `0` | **Creation** | Preparing order transaction... | Unsigned payload drafted on client. Vault PDA not yet initialized. |
| `1` | **Open** | Order active on-chain | Vault PDA funded; order account initialized with `status: Open`. Keeper actively monitoring. |
| `2` | **Trigger Detected** | Target price reached · Executing | Off-chain keeper verified trigger condition; assembling execution transaction. |
| `3` | **Execution Attempted** | Submitting swap to Solana... | Transaction broadcast to cluster; awaiting validator confirmation. |
| `4` | **Filled** | Order completed · Funds delivered | On-chain CPI executed; net tokens/SOL delivered to user destination; order account closed. |
| `5` | **Cancellation Pending**| Submitting cancellation... | User signed cancellation transaction; awaiting cluster block inclusion. |
| `6` | **Cancelled** | Order cancelled · 100% refunded | Cancel transaction confirmed; vault funds returned to user; rent reclaimed. |
| `7` | **Expired** | Order expired · Awaiting refund | Block time passed `expiry_timestamp`. Order cannot execute. Refund transaction pending. |
| `8` | **Failed / Retryable** | Execution delayed (Slippage floor) | Reverted due to price movement or insufficient liquidity. Remains active for keeper retry. |

---

## 7. Expiry, Cancellation & Race Condition Mechanics

### 7.1 Expiry Mechanics: No Autonomous Refunds
* **Solana Architecture Constraint**: Smart contracts on Solana are passive state machines; they cannot autonomously wake up and push refunds when a timestamp passes.
* **On-Chain Expiry Gate**:
  ```rust
  if Clock::get()?.unix_timestamp > order.expiry_timestamp {
      return Err(OrderError::OrderExpired.into());
  }
  ```
* **Refund Submission**:
  - Once expired, an `expire_order` instruction must be submitted to the network.
  - **Permissionless Refund**: *Anyone* (the user, the keeper, or an automated sweeper) can submit `expire_order`.
  - **Safety**: The instruction strictly transfers 100% of the vault tokens back to `order.user` and closes the accounts, returning the account rent to the user.

### 7.2 Cancellation Mechanics
* The user can cancel their order at any time while the state is `Open`.
* The instruction `cancel_order` checks `order.status == OrderStatus::Open` and `signer == order.user`.
* Vault contents are emptied directly into the user's wallet ATA, and the order account is closed.

### 7.3 Cancel vs. Execute Race Condition Resolution
When a user decides to cancel an order at the exact moment the market triggers and the keeper submits `execute_order`:
1. **Validator Inclusion Determines Truth**:
   - Both transactions enter the cluster mempool/TPU.
   - Whichever transaction is scheduled and committed first by the leader validator wins.
2. **Outcome A: Cancel Lands First**:
   - `cancel_order` transitions status to `Cancelled` and closes the vault.
   - Keeper's `execute_order` attempts to read the closed account or checks `status == Open`, failing immediately with `AccountNotFound` or `OrderNotOpen`. No swap occurs; user receives 100% refund.
3. **Outcome B: Execute Lands First**:
   - `execute_order` executes the swap, delivers output tokens to user ATA, and closes the order.
   - User's `cancel_order` transaction fails closed with `AccountNotFound` or `OrderAlreadyFilled`. The user receives the filled swap output.
4. **UI Presentation Requirement**:
   - The UI **must not** optimistically display "Order Cancelled" when the user clicks cancel.
   - It must display `Cancellation Pending` until the transaction confirms. If the keeper won the race, the UI must clearly display: *"Order filled before cancellation could be confirmed."*

### 7.4 Rent Return & Account Closure Invariants
1. **100% Rent Reclamation by User**:
   - Every lamport deposited for rent-exemption of the `OrderState` account, `OrderVaultPDA`, and temporary vault token accounts must be returned to `order.user` upon order completion (fill, cancellation, or refund).
   - The program closes both the `OrderState` account and the `OrderVaultPDA` in the same successful transaction wherever possible.
2. **Handling Non-Zero Balances & Token Account Closure**:
   - On Solana, an SPL/Token-2022 token account **cannot be closed if its balance is greater than zero** (`token_account.amount > 0`). The Token Program returns an error (`TokenError::NonNativeHasBalance`).
   - **Buy Orders**: The ephemeral `VaultWsolATA` is closed via `spl_token::instruction::close_account`, which automatically unwraps remaining lamports directly to `order.user`. If closing fails or cannot complete, the instruction reverts.
   - **Sell / OCO Orders**: The program asserts that `VaultBaseATA` has a balance of exactly 0 after execution before invoking `close_account`.
   - **Protection Against Fund Loss**: If an unexpected non-zero balance exists (e.g. an unverified token airdrop to the vault ATA or integer division dust), closing the token account is refused, and the transaction reverts. The program will not burn, orphan, or forfeit user tokens without an explicit withdrawal path.

---

## 8. Immutability & Keeper Constraint Verification

A core design requirement is that the keeper possesses **zero authority** over the trade parameters:

## 8.1 On-Chain Program Invariants Enforced During Execution
When `execute_order` is invoked by a keeper:
1. **Zero Parameters from Keeper**:
   - The keeper does not pass `mint`, `amount`, `min_out`, or `destination`.
   - The program loads all constraints strictly from the immutable `order_pda` account signed by the user at creation.
2. **Pool Identity Verification**:
   - The program asserts:
     ```rust
     require_keys_eq!(pool.key(), order.allowed_pool, OrderError::InvalidPool);
     require_keys_eq!(pool.base_mint, order.base_mint, OrderError::MintMismatch);
     ```
3. **Destination Identity Verification**:
   - Output tokens must be deposited into `order.user_destination_ata`, derived deterministically from `order.user`.
4. **Post-CPI Balance Check**:
   - The program reads the balance of `order.user_destination_ata` before and after the CPI swap:
     $$\Delta \text{Balance} = \text{Balance}_{\text{post}} - \text{Balance}_{\text{pre}}$$
     $$\text{require!}(\Delta \text{Balance} \ge \text{order.minimum\_output\_atomic}, \text{OrderError::SlippageExceeded});$$

---

## 9. Concrete Examples

### Example 1: Limit Buy
* **User Order**: Deposit 1.0 SOL ($10^9$ lamports) to buy token `PUMP` at a limit price of $0.00001000$ SOL/token ($10,000$ lamports/token).
* **Base Decimals**: 6 decimals ($10^6$ units = 1.0 token).
* **Minimum Output Calculation**:
  $$\text{Target Tokens} = \frac{1.0 \text{ SOL}}{0.00001 \text{ SOL/token}} = 100,000 \text{ tokens} = 100,000 \times 10^6 = 100,000,000,000 \text{ atomic units}$$
* **On-Chain Parameters**:
  - `deposit_quote_atomic`: `1_000_000_000`
  - `minimum_base_output_atomic`: `100_000_000_000`
* **Execution**: When PumpSwap AMM reserves shift such that 1.0 SOL yields $\ge 100,000,000,000$ atomic units, keeper executes. Any residual WSOL is unwrapped to native SOL and refunded to user.

### Example 2: Limit Sell
* **User Order**: Sell 500,000 `PUMP` tokens (6 decimals) for at least 6.0 SOL net proceeds.
* **On-Chain Parameters**:
  - `deposit_base_atomic`: `500_000_000_000` ($500,000 \times 10^6$)
  - `minimum_quote_output_atomic`: `6_000_000_000` lamports (after deducting AMM fee and 20 bps platform fee).
* **Execution**: Keeper executes when AMM gross output minus AMM fee minus 20 bps platform fee ($\ge 12,000,000$ lamports) delivers $\ge 6.0$ SOL to user wallet.

### Example 3: Linked OCO Take-Profit & Stop-Loss
* **User Position**: 1,000,000 `MEME` tokens currently valued at 10.0 SOL ($0.000010$ SOL/token).
* **Take-Profit Target**: Exit at +50% gain ($0.000015$ SOL/token $\to$ 15.0 SOL gross).
  - `tp_trigger_price_fp`: Equivalent to $0.000015$ SOL.
  - `tp_min_quote_out_atomic`: `14_900_000_000` lamports (accounting for fees).
* **Stop-Loss Target**: Control downside if price drops -15% ($0.0000085$ SOL/token $\to$ 8.5 SOL).
  - `sl_trigger_price_fp`: Equivalent to $0.0000085$ SOL.
  - `sl_execution_floor_quote_atomic`: `8_000_000_000` lamports (allowing up to -20% worst-case execution floor before refusing to trade).
* **Outcome Scenario**:
  - Token price crashes rapidly to $0.0000080$ SOL.
  - The stop trigger fires ($0.0000080 \le 0.0000085$).
  - Keeper simulates execution: estimated proceeds = $7.8$ SOL.
  - Since $7.8 \text{ SOL} < 8.0 \text{ SOL}$ (`sl_execution_floor_quote_atomic`), keeper **does not execute** (or transaction reverts). Order remains `Open` and flags retry. The user is protected from selling into an empty liquidity void.

---

## 10. Security Review & Threat Matrix

| Threat | Attack Vector | Severity | On-Chain Verification Control | Residual Risk / Assumption |
| :--- | :--- | :--- | :--- | :--- |
| **Flash Loan Price Manipulation** | Attacker takes flash loan to warp AMM pool balance, triggering user's limit order at an artificial price. | High | Program verifies strict post-trade token delivery: $\Delta \text{Balance} \ge \text{minimum\_output\_atomic}$. Flash loans cannot force execution below user's explicit floor. | Order will execute if manipulated price satisfies user's limit, but user still receives their desired limit or better. |
| **Stop-Loss Sandwich Attack** | Attacker sees stop-loss trigger in mempool, front-runs by dumping to depress price, triggers user SL, and back-runs. | High | `sl_execution_floor_quote_atomic` sets a hard minimum proceeds floor. MEV bots cannot drag execution below this floor. | Private routing (Jito) can reduce public mempool exposure, but cannot prevent all front-running or guarantee inclusion. On-chain trigger and floor checks remain strictly authoritative. |
| **Token-2022 Transfer Fee Deficit** | Token mint charges an on-chain transfer fee, reducing received tokens below user limit. | High | In v1, program strictly rejects mints with `ExtensionType::TransferFeeConfig`. Order creation fails with `UnsupportedTransferFeeMint`. | Transfer-fee mints cannot be safely supported in v1 without reading live on-chain mint configuration; keeper quotes alone cannot guarantee net delivered amounts. |
| **Pool Spoofing** | Keeper passes a malicious AMM pool account holding worthless fake tokens. | Critical | `order_pda` records immutable `allowed_pool`. The program requires `pool.key() == order.allowed_pool` and verifies pool program is canonical `PUMP_AMM_PROGRAM`. | User must verify pool address during order creation. |
| **Cancel / Execute Race Condition** | User cancels order while keeper execution transaction is in flight. | Medium | State transitions are atomic. Whichever transaction confirms first sets state (`Filled` or `Cancelled`). The second transaction fails closed. | UI must show pending state until block confirmation. |
| **Double Execution Reentrancy** | Malicious actor invokes `execute_order` multiple times in a single bundle. | Critical | Program sets `order.status = Filled` or closes the account *before* distributing tokens. Vault is depleted to 0. | None. Standard checks-effects-interactions pattern. |
| **WSOL Drain via SyncNative Exploit** | Attacker exploits native SOL sync to drain vault lamports. | High | WSOL account is created as an ephemeral ATA owned by Order Vault PDA, synced, traded, and closed in the same instruction sequence. | None. Vault PDA holds zero residual token accounts between trades. |
| **Program Upgrade Authority** | Malicious upgrade changes vault release logic. | Critical | Order program upgrade authority must be assigned to a Squads multi-sig or timelock contract. | Requires governance / multi-sig operational integrity. |

---

## 11. Codebase Citations & Verified Ground Truths

The behaviors specified in this document are directly verified against the following repository source files:
- **PumpSwap Program ID & Addresses**: [crates/protocol-pumpswap/src/addresses.rs](file:///C:/Users/mprem/.gemini/antigravity-ide/scratch/solana-trading-bot/crates/protocol-pumpswap/src/addresses.rs#L9-L41)
- **PumpSwap Pool Invariant & Dynamic Fees**: [crates/protocol-pumpswap/src/pool.rs](file:///C:/Users/mprem/.gemini/antigravity-ide/scratch/solana-trading-bot/crates/protocol-pumpswap/src/pool.rs#L138-L285)
- **PumpSwap Instruction Account Sequences & WSOL Handling**: [crates/protocol-pumpswap/src/instructions.rs](file:///C:/Users/mprem/.gemini/antigravity-ide/scratch/solana-trading-bot/crates/protocol-pumpswap/src/instructions.rs#L35-L194)
- **Platform Fee Configuration**: [crates/shared-types/src/fee.rs](file:///C:/Users/mprem/.gemini/antigravity-ide/scratch/solana-trading-bot/crates/shared-types/src/fee.rs#L12)
- **Safe Transaction Simulation & Verification**: [crates/transaction-validation/src/validator.rs](file:///C:/Users/mprem/.gemini/antigravity-ide/scratch/solana-trading-bot/crates/transaction-validation/src/validator.rs#L1-L150)
- **OKX Router Reference CPI Mechanics**: [references/Web3-DEX-Router-Solana-V1/programs/dex-solana/src/lib.rs](file:///C:/Users/mprem/.gemini/antigravity-ide/scratch/solana-trading-bot/references/Web3-DEX-Router-Solana-V1/programs/dex-solana/src/lib.rs#L1-L80)

---

## 12. Resolved Architectural Decisions & Part 2 Directives

The following core decisions have been authoritatively resolved for the implementation of **Phase 2, Part 2: Custody & Authorization Design**:

1. **Order PDA Seed Scheme**:
   - Seeds: `[b"order", user_pubkey.as_ref(), &order_id_u64.to_le_bytes()]`.
   - The `order_id_u64` must be strictly monotonically increasing per user wallet; reuse of an existing ID is rejected on-chain (`AccountAlreadyInitialized`).
   - This guarantees each user has a clear, unique, and deterministic order address independent of the pool.
2. **Keeper Compensation Model**:
   - In v1, execution is treated strictly as an **infrastructure platform service** without a fixed user bounty, avoiding gas griefing or premature economic assumptions.
   - If a bounty is introduced in future iterations, it will be capped on-chain and deducted strictly from trade proceeds *after* successful execution.
3. **Rent Return & Account Closure Invariants**:
   - 100% of reclaimable rent is returned to the user upon fill, cancellation, or expiration.
   - The program closes the order state and vault accounts in the same successful transaction wherever possible.
   - Token accounts must have a verified balance of exactly zero before closure; any unexpected non-zero balance causes the transaction to revert to prevent asset destruction.
4. **Token-2022 Transfer Fee Policy**:
   - **v1 Rule**: Mints with `TransferFeeConfig` extensions are strictly rejected at order creation.
   - Future support requires reading live on-chain mint extension state to calculate net delivered amounts; keeper quotes alone cannot guarantee execution floors.
5. **Private Submission & Mempool Policy**:
   - Jito private bundles will not be the sole or guaranteed default. Private routing reduces public mempool front-running exposure, but cannot prevent all MEV sandwiching or guarantee validator inclusion.
   - The keeper will implement a hybrid strategy with an explicit fallback to standard RPC with priority fees and configurable tips, while the program's on-chain trigger and `minimum_output_atomic` checks remain strictly authoritative.

