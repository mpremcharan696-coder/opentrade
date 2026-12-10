# Limit Order Security Hardening Plan

**Status:** Design and implementation plan; not yet implemented or production-approved.
**Scope:** Server-backed PumpSwap limit orders, take-profit, and stop-loss with local-signing and server-authorized modes.

This is a revised project copy of the security-hardening plan. It incorporates the review findings on wallet authorization, server signing, transaction broadcast, keeper operation, persistence, replay protection, and service access controls. The original file outside the project workspace is left unchanged.

## Goals and non-goals

### Goals

- Prove wallet ownership for client requests that create, change, cancel, or inspect user orders.
- Keep server-authorized signing limited to dedicated, explicitly authorized trading wallets.
- Require every execution to pass the existing transaction preparation and native validation path.
- Run a recoverable background keeper that rechecks live state before execution.
- Persist orders and security state across process restarts.
- Make execution idempotent and reconcile uncertain submissions before retrying.

### Non-goals

- This plan does not deploy an on-chain order program. Server-side trigger checks remain off-chain and are not equivalent to on-chain enforcement.
- This plan does not change platform fee rates. The current fee policy must be reviewed separately before any fee change.
- This plan does not make a server-controlled signing wallet non-custodial. Users must be told that the service can sign transactions for the dedicated wallet and control its assets.

## Operating modes

| Mode | Where signing happens | Device requirement | Key handling |
|---|---|---|---|
| Local signing | User's desktop | Desktop app must be online and unlocked when execution is ready | User key stays on device; server receives public order data and signed transactions only as needed |
| Server-authorized | Isolated server signer | User's laptop may be offline | A dedicated, limited-balance trading wallet is generated and controlled by the service; never use or request the user's primary-wallet key |

In either mode, order monitoring data is visible to the hosted service unless the user runs the complete keeper stack themselves.

## 1. Wallet-signed request authentication

All user-originated operations must prove control of the claimed wallet. A public key in JSON is an identifier, not authentication.

### Signed envelope

Use a versioned signed envelope containing:

- protocol/domain identifier, such as `axiom-limit-order:v1`;
- cluster identifier;
- HTTP method and endpoint/action;
- authenticated wallet public key;
- issued-at timestamp;
- unique request nonce/idempotency key;
- cryptographic digest of the complete request payload.

The desktop signs a precisely defined byte sequence with the wallet key. The server verifies the Ed25519 signature against that public key and rejects malformed encodings, unknown protocol versions, mismatched action/path/cluster, future timestamps, expired timestamps, and payload-digest mismatches. Specify canonical payload encoding once and share test vectors between Rust client and server; do not rely on ambiguous JSON reserialization.

### Replay and idempotency protection

A timestamp window alone is insufficient: a captured valid request could be replayed during the window. Persist each nonce or idempotency key and reject reuse. Bind the nonce to the authenticated wallet and action. Mutating operations must be idempotent so a network retry cannot create a duplicate order or execute twice.

### Endpoint coverage

Require wallet authentication for create, edit, cancel, list-orders, pending-signature reads, and heartbeat operations. Restrict audit-log access to the authorized wallet or operator role and expose only that wallet's records. Mode 2 provisioning and consent changes require a separately identified, wallet-signed authorization.

The keeper's execution endpoint must not trust a caller-supplied `user_pubkey`. Internal keeper-to-signer requests use service authentication and must include a server-verified order identity and execution attempt ID.

## 2. Server-authorized signing and key custody

### Explicit custody boundary

Mode 2 gives the service signing authority over the dedicated wallet. A wallet-signed consent message authorizes the service policy but does not cryptographically restrict a normal key to particular orders. Enforce order constraints in the isolated signing service and clearly disclose that compromise of the signer or its authorization path can expose the dedicated wallet's assets.

Never request, import, or store a user's primary-wallet seed phrase/private key for Mode 2. Generate a distinct dedicated trading wallet and show its public key and funding instructions. Recommend users fund it only with the amount they are willing to expose to unattended trading.

### Key storage

- Prefer a managed KMS/HSM or isolated signing service that performs Ed25519 signing without exporting private key material to the order API or keeper process.
- If encrypted key export is unavoidable for the initial prototype, use envelope encryption with a cloud-managed key-encryption key outside the VM. Do not keep the AES master key beside encrypted key files or treat a salt as a secret.
- Bind encrypted records with authenticated associated data including wallet public key, format version, and environment/cluster. Define nonce generation, rotation, backup, recovery, and deletion.
- Minimize secret lifetime and copies. Use zeroizing secret buffers where supported; do not claim that all `Keypair` allocations are zeroized unless the selected Solana key type and every copy are verified to do so.
- Keep secrets out of logs, crash dumps, telemetry, environment dumps, and the order database. Restrict signer access with service identity, network policy, and operator audit.

### Provisioning and revocation

Provisioning requires an authenticated wallet-signed consent that identifies the dedicated wallet, cluster, purpose, policy version, and the user's acknowledgement of server signing authority. The server generates the wallet and returns only its public key. The user funds the dedicated wallet separately.

Revocation must be authenticated and durable. Define whether revocation blocks new signatures only or also cancels active orders, and provide a route for withdrawing remaining assets with the user's available recovery method. A server-side kill switch must work even if the desktop is offline.

## 3. Transaction preparation, validation, signing, and broadcast

The order API and keeper must not send arbitrary unsigned transactions directly to a key. For every execution:

1. Load the authoritative persisted order and verify it is active, unexpired, not cancelled/revoked, and not already claimed by another worker.
2. Fetch fresh pool state and a new quote for the exact order size. Recalculate the trigger and execution floor from fresh state; do not trust a keeper-provided price or quote.
3. Prepare the unsigned swap through the existing transaction preparation service.
4. Re-fetch and validate required Address Lookup Tables from authoritative RPC state where the transaction uses ALTs.
5. Run native transaction validation against the order's mint, side, amount cap, pool, allowed program, slippage, minimum output, fee policy, treasury, and required account bindings.
6. Check recent blockhash validity and message binding. Simulate before signing, with correct treatment of simulation errors and account state.
7. Sign only the authorized signer slot in the serialized transaction. Preserve required signature-slot count and reject unexpected signers; never blindly replace the entire signatures vector.
8. Submit via RPC and persist the signature and attempt state before returning success to the keeper.
9. Poll/reconcile confirmation. If submission is ambiguous, mark `Unknown`, retain the signature, query chain status, and do not retry or create a replacement transaction until the previous attempt is resolved or its blockhash expires and chain state proves it did not execute.

An error from preparation, validation, signing, or submission must not mark an order filled. Distinguish deterministic rejection, retryable state/quote failures, and ambiguous submission.

## 4. Background keeper

Run the keeper as a managed asynchronous service started during application startup. It must resume persisted orders after restart and use a durable worker lease/claim so two workers or two VM instances cannot execute the same order concurrently.

For each order, the keeper:

1. Loads only active orders and checks expiry, consent, execution mode, and revocation.
2. Obtains fresh pool/vault state and evaluates the trigger for the full order size using the verified PumpSwap math and current applicable venue fees.
3. Rechecks the trigger and output floor immediately before execution.
4. In local-signing mode, dispatches a fresh candidate only while the authenticated desktop heartbeat is valid; otherwise leaves the order open and re-evaluates later.
5. In server-authorized mode, calls the isolated signer only after the full validation pipeline above succeeds.
6. Persists every transition and execution signature, then reconciles it with Solana.
7. Expires/refunds or marks expired orders according to the defined product behavior; do not silently discard them.

Do not implement an independent 1.5-second RPC request per order as the production scaling strategy. Group orders by pool, batch compatible account reads, bound concurrency, observe provider quotas, and use a documented polling/WebSocket strategy with reconnect and polling fallback. Define backpressure and keeper health alerts.

### State machine and concurrency

Document legal transitions, including `Open`, `TriggerDetected`, `AwaitingLocalSignature`, `Submitted`, `Confirmed`, `FailedRetryable`, `Unknown`, `Cancelled`, and `Expired`. Use transactional compare-and-set/claims to ensure only one execution attempt owns an active order at a time. TP/SL OCO siblings must share one atomic group so confirmation of one side disables the other. Define cancellation versus submitted-transaction races and require chain reconciliation before reporting a final state.

## 5. Durable persistence and audit trail

Do not use a collection of JSON files as the production multi-service database. For a single-VM prototype, use SQLite with transactions and migrations. Use PostgreSQL when running multiple service instances or requiring managed high availability.

Persist at minimum:

- orders, owner, sequence/ID, immutable authorized parameters, mode, consent version, and status;
- replay nonces/idempotency keys;
- execution claims/leases, attempts, transaction signatures, and confirmation state;
- revocations and signer-wallet references (never plaintext key material);
- append-only security audit events.

Use database constraints for unique `(owner, order_id)` and idempotency keys. Increment per-user order IDs with checked arithmetic inside the same transaction as order creation. On startup, recover expired worker leases, query Solana for unresolved signatures, and reconcile order state before resuming execution.

Protect the audit trail against silent alteration: append-only database permissions plus a hash-chained event sequence and periodic export to a separate immutable log destination. Define retention, access, encryption, backup, and restore tests. A mutable JSON file is not an immutable audit log.

## 6. API and deployment boundary

For the initial deployment, one VM may host separate transaction, order/keeper, and signer processes/containers. Use separate service identities and credentials, private internal endpoints, firewall/network restrictions, TLS for external API traffic, and no public signer-management endpoint. Do not expose database or signer sockets publicly.

The signer should be isolated from the public API and keeper. Prefer a managed key service; if it is a separate process, only accept authenticated, narrowly scoped signing requests and return signatures, not key material. Split services across VMs when traffic, availability, or threat isolation requires it; physical separation without access controls is not sufficient.

## 7. Verification plan

Use deterministic local fixtures and mocks only. Do not use real keys or mainnet transactions in automated tests.

Required tests include:

- valid signature, tampered payload, wrong owner/action/cluster, expired/future timestamp, duplicate nonce, and idempotent retry;
- unauthorized list/cancel/heartbeat/pending-signature/audit access;
- server-mode consent absent, malformed, revoked, wrong wallet, wrong cluster, and outside its policy;
- primary wallet prohibited as Mode 2 signer; signer key unavailable/revoked; rate limits and audit events;
- arbitrary or stale candidate, wrong mint/pool/side/program, excess input, weak floor, fee/treasury tampering, unapproved signer, invalid ALT, and changed blockhash;
- trigger not met, stale pool/vault reads, price crosses then reverses, threshold boundary, slippage floor breach, and concurrent worker claim;
- simulation failure, confirmed submission, RPC timeout after send, unknown signature reconciliation, and no duplicate retry;
- persistence restart/recovery, database transaction rollback, schema migration, expired lease recovery, sequence overflow, and OCO sibling transitions;
- local-mode offline/heartbeat expiration/reconnect behavior;
- key encryption/decryption, KMS unavailability, key rotation, revocation, backup/restore, and secret absence from logs/crash reports.

## 8. Implementation sequence

1. **Authentication and authorization:** signed envelopes, nonce/replay table, endpoint policy, and shared test vectors.
2. **Persistence:** transactional order store, state machine, idempotency, revocation, and restart reconciliation.
3. **Execution pipeline:** connect trusted preparation, fresh trigger evaluation, ALT/blockhash validation, simulation, signing, RPC broadcast, and confirmation handling.
4. **Keeper:** durable claims, grouped pool reads, bounded scheduling, local-mode dispatch, and server-mode execution.
5. **Signer hardening:** integrate KMS/isolated signer, provision dedicated wallets, explicit consent, revocation, and audit.
6. **UI and rollout:** disclose mode-specific authority and offline requirements; test with local validator/devnet and mocks before any separately approved mainnet pilot.

## Production readiness gates

Do not enable unattended server-authorized trading until all of the following are true:

- wallet ownership and endpoint authorization are enforced server-side;
- a dedicated wallet and isolated signing backend are provisioned without primary-wallet keys;
- the order store and audit trail survive restarts and reconcile against chain state;
- the keeper enforces fresh trigger/output conditions and distributed idempotency;
- every candidate passes existing native validation and successful simulation before signing;
- signed transactions are broadcast and confirmed/reconciled without duplicate execution;
- adversarial tests pass and deployment monitoring, emergency stop, backups, and incident response are documented.

Passing `cargo check` or unit tests alone is not a production-readiness claim.
