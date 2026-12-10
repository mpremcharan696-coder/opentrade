# Launchpad Trading Roadmap: Swaps and Automated Exits

## Goal

Extend the existing Rust trading system so a user can buy and sell tokens on additional Solana launchpads and use limit buys, limit sells, take-profit (TP), and stop-loss (SL) orders across supported markets. Keep private-key handling, transaction validation, fee policy, and keeper execution consistent with the existing architecture.

Status updated 2026-12-05. Phase 1 LaunchLab spot support has been implemented in the workspace. The latest validator hardening binds the creator fee vault to authoritative pool state and enforces WSOL synchronization ordering. `cargo check --workspace --tests` passes, which compiles the test targets but does not execute them; run the focused adversarial suite before calling Phase 1 fully verified.

## What the workspace already has

- Direct Pump.fun bonding-curve and PumpSwap swap preparation.
- Jupiter Swap V2 `/build` transaction preparation for supported routes.
- `ExecutionProvider::Auto` in the shared Rust types and keeper. The current Auto keeper path compares Jupiter and PumpSwap quotes and can try the alternate route after a failed fresh build.
- Limit Buy, Limit Sell, Take Profit, Stop Loss, and OCO order types, trigger evaluation, persisted order state, local-signing and dedicated-wallet execution paths.
- Native instruction validation and treasury-fee checks for the currently supported Pump.fun, PumpSwap, and Jupiter candidates.

Important current boundary: Auto routing in the keeper does not yet include pre-migration LaunchLab, Meteora DBC, or Moonshot curve routes. Immediate swap preparation also requires a selected supported route; it is not a universal launchpad auto-router.

## Build sequence

### Phase 1 — Raydium LaunchLab spot swaps — IMPLEMENTED; final verification pending

Support direct buys and sells against active LaunchLab curves, beginning with SOL-quoted pools. Use the LaunchLab IDL and the existing local reference at `references/pumpfun-bonkfun-bot/idl/raydium_launchlab_idl.json` and its `docs/launchlab-protocol.md` as implementation references; independently check account layouts, fee configuration, and discriminators against Raydium's program interface before enabling transaction construction.

Rust work:

- Added `protocol-launchlab` for address derivation, account decoding, quote math, Token-2022 extension checks, and instruction construction.
- Read the actual pool, global config, platform config, mint, and vault state from RPC. Verify account owners, mint pair, token programs, and slot freshness. Do not assume a single constant-product formula or infer a pool PDA from only the mint pair without confirming the protocol seeds.
- Calculate buy and sell outputs using the live curve/config fee fields, correct rounding, and any applicable Token-2022 transfer fee. Initially reject unsupported quote assets, transfer hooks, or token extensions explicitly.
- Added LaunchLab buy/sell candidate preparation and native validator account/data binding. The validator now requires a WSOL `SyncNative` targeting the user's canonical WSOL ATA after the SOL wrap and before the buy instruction. At signing/submission, the desktop and server independently fetch and decode the LaunchLab pool, check its owner/status/mints, derive the creator fee vault from the on-chain creator, and require exact equality with instruction account 17. Validation without that trusted RPC-derived vault fails closed.
- Keep buys and sells fail-closed if required on-chain state or a supported token-account path is missing.

Done when: a LaunchLab SOL-quoted curve produces live quotes and unsigned candidates for both sides; the Rust validator checks account and instruction bindings; unsupported cases fail closed. Existing implementation reports include deterministic tests and prior workspace checks. The latest SyncNative and creator-vault hardening needs a new compile and adversarial test pass. Live signing/broadcast is already part of the broader app and was not exercised by this hardening change.

### Phase 2 — LaunchLab limit orders, TP, and SL

- Extend the keeper to read and evaluate active LaunchLab curves using the same verified quote math as Phase 1.
- Support Limit Buy, Limit Sell, TP, and SL with the existing trigger/floor separation. A triggered price is not permission to execute below the order's minimum-output floor.
- Rebuild and re-quote immediately before signing; bind the candidate to the persisted order, active TP/SL leg, spend cap, floor, signer, and expiry.
- Keep Mode 1 local signing and Mode 2 dedicated-wallet consent rules explicit. Expand Auto consent only to exact new LaunchLab program IDs after validator support exists.
- If the curve graduates, stop quoting the curve and re-discover the migrated market. Compare only supported executable routes (currently Jupiter and PumpSwap, plus any separately implemented migrated AMM route); preserve the original order's trigger, spend cap, output floor, and expiry. If those terms cannot be honored, leave the order open/retryable with a reason rather than silently changing them.

### Phase 3 — Meteora DBC spot swaps

- Add DBC account/state decoding and quote/instruction support from the official program interface. DBC curves and fees are config-driven; do not reuse Pump.fun or LaunchLab math.
- Start with the explicitly supported quote mint and token extension combinations. Reject transfer-hook or other unsupported mint behavior.
- Add native validator checks before making the route eligible for immediate swaps or Auto selection.

### Phase 4 — Meteora DBC limit orders, TP, and SL

- Add DBC trigger evaluation and keeper candidate construction from the same on-chain state/math as Phase 3.
- Handle DBC migration to DAMM by re-discovering a new executable route and rechecking the persisted order constraints before any signature request.

### Phase 5 — Moonshot spot swaps, then Moonshot orders

- First verify the current official Moonshot program ID, IDL/account layouts, fees, migration behavior, and supported token extensions. Do not rely on a copied program-ID table alone.
- Implement spot buy/sell and native validation as a separate adapter. Add limit/TP/SL keeper support only after spot candidates pass the same validator boundary.

### Phase 6 — Unified best-execution routing

- For each order amount, obtain comparable fresh quotes from every eligible implemented route and rank by net output after venue fees, platform fees, and token transfer fees.
- Do not compare a route's gross output with another route's net output. Treat missing, stale, malformed, or unsupported quotes as unavailable, never as zero-cost estimates.
- Rebuild the selected route immediately before signing. If the fresh quote no longer satisfies the trigger or output floor, do not execute; try another route only if it independently satisfies the same order constraints.
- Keep Jupiter's `/build` Router behavior distinct from `/order` Meta-Aggregator behavior. A custom-fee transaction flow needs transaction-modification capability; do not claim the wider `/order` liquidity set unless the fee/validation/execution flow is actually compatible.

## Required safeguards for every new venue

- Rust-only protocol, RPC, keeper, and validator changes for these milestones; no route becomes selectable merely because its program ID was added to an allowlist.
- Validate the complete transaction instruction and account bindings before any key access or signing.
- Verify live pool state ownership, mint identities, token program IDs, fee settings, and freshness. Fail closed on inconsistent reads or unknown extensions.
- Preserve exact input/output units and checked arithmetic; no fallback reserves, blockhashes, fabricated quotes, or placeholder transactions.
- Preserve the existing configured treasury policy and independently calculate the fee in the validator.
- Add deterministic fixture and adversarial coverage for each protocol before enabling its signing path. Later live tests must be a separate, explicitly approved step.

## Remaining work

1. Run adversarial LaunchLab validator tests for missing, duplicated, misordered, or wrong-account `SyncNative`; and wrong creator fee vault, including account 17 tampering. Re-run the LaunchLab candidate integration coverage. (The new missing-`SyncNative` and creator-vault substitution cases are added; test targets compile, but the tests have not yet been executed.)
2. Close any findings from that verification, then mark Phase 1 fully verified.
3. Phase 2: LaunchLab limit buys, limit sells, TP, and SL in the keeper. Use live curve state, rebuild quotes immediately before signing, preserve order constraints, and handle migration safely.
4. Phase 3: Meteora DBC spot buy/sell adapter plus validator and tests.
5. Phase 4: DBC limit/TP/SL keeper support and migration handling.
6. Phase 5: verify the current Moonshot program interface, then implement spot swaps and later order support.
7. Phase 6: expand unified best execution only across routes that have verified quotes, builders, and validator support.

Do not enable additional venues or claim broad launchpad coverage based only on discovery/indexer data or an allowlisted program ID.
