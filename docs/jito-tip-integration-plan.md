# Jito Tip and Fee Transparency Implementation Plan

## Goal

Route every supported swap through Jito by default, with a user-adjustable on-chain tip. The review UI must show the tip independently from the platform fee and other costs. The platform fee calculation, treasury, and validation remain unchanged.

This plan is implementation-only until explicitly completed and verified. Do not broadcast live transactions during implementation or tests.

## Fee model and behavior

Display these cost rows independently before signing:

1. **Venue fee** — protocol/route fee (PumpSwap, LaunchLab, Jupiter-routed venue). Show the measured amount when reliably available; otherwise show “Included in quote” or “Not provided,” never a fabricated number.
2. **Platform fee** — existing configured fee to the platform treasury.
3. **Jito tip** — user-adjustable lamports transferred to a trusted Jito tip account in the signed swap transaction.
4. **Solana priority fee** — compute-unit price cost, separately estimated from the actual compute limit and price.
5. **Rent / account creation** — estimated rent for accounts created by the transaction.
6. **Total estimated SOL required** — checked sum of applicable SOL input and costs. For sells, distinguish deducted proceeds from upfront wallet SOL where possible.

Suggested initial default: **10,000 lamports (0.00001 SOL)**. The user has explicitly requested **no application-imposed maximum**. Enforce integer/u64 parsing, reject zero when Jito submission is selected, use checked arithmetic, include the exact user-entered amount in the transaction and total, and rely on native simulation/balance checks for insufficient funds. Keep the 1,000-lamport minimum only if required by Jito's current bundle policy; verify against current Jito docs before implementation. Make the default/min policy explicit and centrally defined; UI values cannot bypass server/native validation.

## Ordered implementation steps

### Step 1 — Contracts and invariants

Update `crates/shared-types/src/swap.rs` and `apps/desktop/src/types/trading.ts`:

- Add requested tip amount to `PrepareSwapRequest` with a documented default and serde compatibility.
- Bind selected submission route, exact tip amount, and tip recipient into `PreparedSwapCandidate` / its summary.
- Add explicit review fields for venue fee, Jito tip, priority fee, and rent.
- Update all Rust struct literals/fixtures, keeping old test fixtures on the no-tip route only where intentionally testing backward compatibility.

Invariants: a candidate cannot change tip amount, tip recipient, or submission route after preparation; platform fee fields remain independent.

### Step 2 — Trusted Jito tip account resolution

Add a small server-side Jito client module under `server/src`:

- Fetch tip accounts from Jito’s documented `getTipAccounts` endpoint with bounded timeout and strict JSON-RPC error handling.
- Select one account for the candidate and bind it in candidate metadata.
- Validate it as a public key and ensure it is not an ALT-loaded account.
- Fail candidate preparation closed if Jito is unavailable or returns malformed/empty accounts. Do not silently fall back to regular RPC.
- Keep Jito endpoint configurable by cluster; never log credential-bearing URLs.

### Step 3 — Construct the transaction and cost summary

In the common swap preparation path (`server/src/routes/swap/mod.rs`):

- Add one exact System Program transfer from the user signer to the bound Jito tip account.
- Place the tip after the swap and platform fee instructions (and after WSOL unwrap on sells) so an atomic swap failure also reverts the tip.
- Keep existing buy spend limits and sell proceeds-only platform-fee rules intact; account for the tip as its own cost, with checked arithmetic.
- Ensure transaction size, instruction summary, writable-account summary, and total SOL requirement include the tip.
- Add the tip account as an explicit static account, not via an ALT.

### Step 4 — Native validator enforcement

Update `crates/transaction-validation/src/validator/system_spl.rs`, `validator/mod.rs`, and `validator/post_checks.rs`:

- Permit only one additional signer-funded System transfer when the candidate explicitly selects Jito and binds the same recipient and amount.
- Independently enforce the hard minimum/maximum, exact candidate-summary equality, expected signer as source, and trusted tip account destination.
- Reject duplicate tips, missing tips, tips on non-Jito candidates, modified recipient/amount, extra signer transfers, and bad instruction ordering.
- Keep platform treasury transfer validation, fee-rate calculation, and ordering checks separate and unchanged.

### Step 5 — Jito bundle submission and ambiguity handling

Update `server/src/routes/swap/submit.rs` and supporting submission types:

- After existing signed-message, signer, ALT, and native validation succeeds, submit the signed transaction as a one-transaction Jito bundle using `sendBundle`.
- Return the locally derived transaction signature and Jito bundle ID separately. A bundle acknowledgment is **not** transaction confirmation.
- Track the transaction signature through the configured RPC. Confirm/fail only from on-chain status.
- On timeout or ambiguous response, return `Unknown` with signature and bundle ID; do not silently re-broadcast through standard RPC.
- Keep explicit handling for Jito rejection/preflight failures and rate limits.

### Step 6 — Desktop tip control and fee review

Update `apps/desktop/src/App.tsx` and related components/types:

- Add adjustable tip presets plus a custom lamport input, clamped to the shared limits.
- Include the chosen tip in the preparation request.
- Show distinct rows for venue fee, platform fee and treasury, Jito tip and recipient, priority fee, rent, and total estimated SOL.
- Explain that tips are paid to Jito tip accounts and do not go to the venue or platform treasury; bundle inclusion/landing is not guaranteed.
- Do not present unknown venue fees as zero.

### Step 7 — Deterministic verification

Add offline unit/integration coverage for:

- Tip request defaults and min/max boundaries.
- Trusted tip-account response parsing and malformed/error responses.
- Exact tip transfer accepted; wrong signer, recipient, amount, duplicate, missing, out-of-order, and non-Jito tip rejected.
- Platform fee tampering remains rejected independently when a valid tip is present.
- Tip is included in summary totals and shown distinctly in review data.
- Jito `sendBundle` request/response parsing, rejection, transport ambiguity, and Unknown status behavior.
- Ensure ambiguous Jito submission never falls back to standard RPC rebroadcast.
- Existing no-tip fixtures and all supported Pump.fun, PumpSwap, LaunchLab, and Jupiter tests still pass.

Run Rust formatting checks for touched files, focused Rust tests, `cargo check --workspace --tests`, and the desktop production build. Use local mocks only; do not sign or broadcast a live transaction.

## Current code touchpoints

- Shared contracts: `crates/shared-types/src/swap.rs`, `crates/shared-types/src/platform.rs`
- Server preparation: `server/src/routes/swap/mod.rs`, route builders under `server/src/routes/swap/`, `server/src/tx_summary.rs`
- Server submission: `server/src/routes/swap/submit.rs`, `server/src/solana_rpc.rs`
- Native validator: `crates/transaction-validation/src/validator/system_spl.rs`, `validator/post_checks.rs`, `validator/mod.rs`
- Desktop contracts/UI: `apps/desktop/src/types/trading.ts`, `apps/desktop/src/App.tsx`
- Desktop submit/reconciliation: `apps/desktop/src-tauri/src/submission.rs`

## Completion criteria

All listed verification passes, Jito is the only submission path for candidates requiring a tip, tip/fee breakdown matches the signed transaction, ambiguity never triggers a duplicate RPC rebroadcast, and no live transaction was sent during implementation.
