//! Envelope-Encrypted Key Vault and Isolated Signer for Mode 2 Dedicated Sub-Wallets.
//!
//! Enforces:
//! 1. Envelope encryption: Data Encryption Key (DEK) encrypted by a Key Encryption Key (KEK).
//! 2. Pluggable `KeyVaultProvider` trait (ready for Cloud KMS / Vault).
//! 3. Authenticated Associated Data (AAD) binding ciphertext to cluster, wallet_pubkey, and owner.
//! 4. Ephemeral zeroized secret handling (`zeroize::Zeroizing`).
//! 5. Rate limiting (max 5 signatures per minute per sub-wallet).
//! 6. Emergency revocation check before every signature operation.

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::Engine;
use ed25519_dalek::{
    Keypair as DalekKeypair, PublicKey as DalekPublicKey, SecretKey as DalekSecretKey,
    Signer as DalekSigner,
};
use parking_lot::RwLock;
use rand::RngCore;
use solana_sdk::pubkey::Pubkey;
use solana_sdk::signature::Signature;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use thiserror::Error;
use zeroize::{Zeroize, Zeroizing};

use super::db::LimitOrderDb;
use shared_types::limit_order::{
    LimitOrderAuditAction, LimitOrderAuditEntry, LimitOrderMode, LimitOrderStatus,
};

#[derive(Debug, Error)]
pub enum VaultError {
    #[error("AES encryption failed: {0}")]
    EncryptionFailed(String),
    #[error("AES decryption failed: {0}")]
    DecryptionFailed(String),
    #[error("Wallet {0} not found in secure vault")]
    WalletNotFound(String),
    #[error("Wallet {0} has been emergency-revoked")]
    WalletRevoked(String),
    #[error("Rate limit exceeded for wallet {0} (max 5 operations per minute)")]
    RateLimitExceeded(String),
    #[error("Database error: {0}")]
    Database(String),
    #[error("Invalid keypair bytes: {0}")]
    InvalidKeypair(String),
    #[error("KMS master root key missing: {0}")]
    MasterKeyMissing(String),
    #[error("KMS key version {0} not found")]
    KeyVersionNotFound(u32),
    #[error("Order signing authorization rejected: {0}")]
    AuthorizationRejected(String),
}

/// Pluggable interface for Key Encryption Key (KEK) management (e.g. AWS KMS, GCP Cloud KMS, HashiCorp Vault).
pub trait KeyVaultProvider: Send + Sync {
    /// Active version number of the root KEK.
    fn active_key_version(&self) -> u32;
    /// Reference identifier for the root KMS key (e.g. "aws:kms:arn:...", "file://secrets/master.key").
    fn key_reference(&self) -> &str;
    /// Encrypts a Data Encryption Key (DEK) using the active root KEK. Returns (ciphertext, key_version).
    fn encrypt_dek(&self, dek: &[u8; 32]) -> Result<(Vec<u8>, u32), VaultError>;
    /// Decrypts an encrypted Data Encryption Key (DEK) using the specified root KEK version.
    fn decrypt_dek(
        &self,
        encrypted_dek: &[u8],
        key_version: u32,
    ) -> Result<Zeroizing<[u8; 32]>, VaultError>;
}

/// Local/single-VM KMS simulation using a 256-bit KEK loaded from environment or secure config.
pub struct LocalKmsKeyVaultProvider {
    keys: parking_lot::RwLock<HashMap<u32, Zeroizing<[u8; 32]>>>,
    active_version: parking_lot::RwLock<u32>,
    key_reference: String,
}

impl LocalKmsKeyVaultProvider {
    pub fn new(kek_bytes: [u8; 32], version: u32, key_ref: impl Into<String>) -> Self {
        let mut map = HashMap::new();
        map.insert(version, Zeroizing::new(kek_bytes));
        Self {
            keys: parking_lot::RwLock::new(map),
            active_version: parking_lot::RwLock::new(version),
            key_reference: key_ref.into(),
        }
    }

    /// Adds a key version for rotation or legacy decryption.
    pub fn add_key_version(&self, version: u32, kek_bytes: [u8; 32]) {
        self.keys.write().insert(version, Zeroizing::new(kek_bytes));
    }

    /// Sets the active key version used for new encryption operations.
    pub fn set_active_version(&self, version: u32) {
        *self.active_version.write() = version;
    }

    /// Loads a stable KMS master key from environment variables or a protected secret file.
    /// Fails startup closed if no key is configured. Never silently generates a random key.
    pub fn load_from_env_or_file() -> Result<Self, VaultError> {
        let version = std::env::var("KMS_KEY_VERSION")
            .ok()
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(1);

        // 1. Check environment variable KMS_KEY_SECRET or VAULT_ROOT_KEY_HEX
        if let Ok(val) =
            std::env::var("KMS_KEY_SECRET").or_else(|_| std::env::var("VAULT_ROOT_KEY_HEX"))
        {
            let trimmed = val.trim();
            if trimmed.len() == 64 {
                if let Ok(bytes) = decode_hex_str(trimmed) {
                    if bytes.len() == 32 {
                        let mut kek = [0u8; 32];
                        kek.copy_from_slice(&bytes);
                        return Ok(Self::new(kek, version, "env://KMS_KEY_SECRET"));
                    }
                }
            } else if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(trimmed) {
                if bytes.len() == 32 {
                    let mut kek = [0u8; 32];
                    kek.copy_from_slice(&bytes);
                    return Ok(Self::new(kek, version, "env://KMS_KEY_SECRET"));
                }
            }
            return Err(VaultError::MasterKeyMissing(
                "KMS_KEY_SECRET or VAULT_ROOT_KEY_HEX was provided but invalid (must be 64-char hex or 32-byte base64)".to_string(),
            ));
        }

        // 2. Check secret file from KMS_KEY_FILE or default "secrets/master.key"
        let key_file_path =
            std::env::var("KMS_KEY_FILE").unwrap_or_else(|_| "secrets/master.key".to_string());
        let path = std::path::Path::new(&key_file_path);
        if path.exists() {
            let contents = std::fs::read_to_string(path).map_err(|e| {
                VaultError::MasterKeyMissing(format!("Failed to read {}: {}", key_file_path, e))
            })?;
            let trimmed = contents.trim();
            let mut kek = [0u8; 32];
            if trimmed.len() == 64 {
                let bytes = decode_hex_str(trimmed).map_err(|e| {
                    VaultError::MasterKeyMissing(format!("Invalid hex in {}: {}", key_file_path, e))
                })?;
                if bytes.len() != 32 {
                    return Err(VaultError::MasterKeyMissing(format!(
                        "Hex key in {} is not 32 bytes",
                        key_file_path
                    )));
                }
                kek.copy_from_slice(&bytes);
            } else if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(trimmed) {
                if bytes.len() == 32 {
                    kek.copy_from_slice(&bytes);
                } else {
                    return Err(VaultError::MasterKeyMissing(format!(
                        "Key in {} is not 32 bytes",
                        key_file_path
                    )));
                }
            } else {
                return Err(VaultError::MasterKeyMissing(format!(
                    "Invalid key format in {}",
                    key_file_path
                )));
            }
            return Ok(Self::new(kek, version, format!("file://{}", key_file_path)));
        }

        Err(VaultError::MasterKeyMissing(
            "No KMS master root key configured. Set KMS_KEY_SECRET, VAULT_ROOT_KEY_HEX, or provide secrets/master.key. Refusing to boot with ephemeral key.".to_string(),
        ))
    }

    /// Generates a random KEK for ephemeral unit tests only.
    pub fn new_ephemeral_for_tests() -> Self {
        let mut kek = [0u8; 32];
        rand::thread_rng().fill_bytes(&mut kek);
        Self::new(kek, 1, "test://ephemeral-kek")
    }
}

fn decode_hex_str(s: &str) -> Result<Vec<u8>, String> {
    if s.len() % 2 != 0 {
        return Err("Hex string must have even length".to_string());
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).map_err(|e| e.to_string()))
        .collect()
}

impl KeyVaultProvider for LocalKmsKeyVaultProvider {
    fn active_key_version(&self) -> u32 {
        *self.active_version.read()
    }

    fn key_reference(&self) -> &str {
        &self.key_reference
    }

    fn encrypt_dek(&self, dek: &[u8; 32]) -> Result<(Vec<u8>, u32), VaultError> {
        let active_ver = *self.active_version.read();
        let keys_guard = self.keys.read();
        let kek = keys_guard
            .get(&active_ver)
            .ok_or_else(|| VaultError::KeyVersionNotFound(active_ver))?;

        let cipher = Aes256Gcm::new_from_slice(&**kek)
            .map_err(|e| VaultError::EncryptionFailed(e.to_string()))?;

        let mut nonce_bytes = [0u8; 12];
        rand::thread_rng().fill_bytes(&mut nonce_bytes);
        let nonce = Nonce::from_slice(&nonce_bytes);

        let ciphertext = cipher
            .encrypt(nonce, dek.as_ref())
            .map_err(|e| VaultError::EncryptionFailed(e.to_string()))?;

        // Format: [12 bytes nonce] + [ciphertext + tag]
        let mut out = Vec::with_capacity(12 + ciphertext.len());
        out.extend_from_slice(&nonce_bytes);
        out.extend_from_slice(&ciphertext);
        Ok((out, active_ver))
    }

    fn decrypt_dek(
        &self,
        encrypted_dek: &[u8],
        key_version: u32,
    ) -> Result<Zeroizing<[u8; 32]>, VaultError> {
        if encrypted_dek.len() < 12 {
            return Err(VaultError::DecryptionFailed(
                "Ciphertext too short".to_string(),
            ));
        }

        let keys_guard = self.keys.read();
        let kek = keys_guard
            .get(&key_version)
            .ok_or_else(|| VaultError::KeyVersionNotFound(key_version))?;

        let (nonce_bytes, ciphertext) = encrypted_dek.split_at(12);
        let cipher = Aes256Gcm::new_from_slice(&**kek)
            .map_err(|e| VaultError::DecryptionFailed(e.to_string()))?;
        let nonce = Nonce::from_slice(nonce_bytes);

        let decrypted = cipher
            .decrypt(nonce, ciphertext)
            .map_err(|e| VaultError::DecryptionFailed(e.to_string()))?;

        if decrypted.len() != 32 {
            return Err(VaultError::DecryptionFailed(
                "Invalid DEK length".to_string(),
            ));
        }

        let mut dek = [0u8; 32];
        dek.copy_from_slice(&decrypted);
        Ok(Zeroizing::new(dek))
    }
}

/// Sliding-window rate limiter per wallet pubkey.
struct RateLimiter {
    history: RwLock<HashMap<String, Vec<Instant>>>,
    max_requests: usize,
    window: Duration,
}

impl RateLimiter {
    fn new(max_requests: usize, window: Duration) -> Self {
        Self {
            history: RwLock::new(HashMap::new()),
            max_requests,
            window,
        }
    }

    fn check_and_record(&self, wallet: &str) -> bool {
        let now = Instant::now();
        let mut hist = self.history.write();
        let entries = hist.entry(wallet.to_string()).or_default();
        entries.retain(|&t| now.duration_since(t) < self.window);
        if entries.len() >= self.max_requests {
            false
        } else {
            entries.push(now);
            true
        }
    }
}

/// A secure zeroizing Ed25519 keypair that signs directly from secret bytes
/// held in a supported zeroizing key container (`Zeroizing<[u8; 32]>` and `ed25519_dalek::SecretKey`).
/// Guarantees safe, compiler-enforced secret wiping on drop without unsafe memory manipulation.
pub struct ZeroizedKeypair {
    secret_seed: Zeroizing<[u8; 32]>,
    public: Pubkey,
    #[cfg(test)]
    on_drop_zeroed: Option<Arc<std::sync::atomic::AtomicBool>>,
}

impl ZeroizedKeypair {
    /// Constructs a `ZeroizedKeypair` from a 32-byte seed or 64-byte keypair slice.
    pub fn from_seed(seed: &[u8]) -> Result<Self, VaultError> {
        let mut secret_seed = Zeroizing::new([0u8; 32]);
        if seed.len() == 32 {
            secret_seed.copy_from_slice(seed);
        } else if seed.len() >= 64 {
            // Solana 64-byte keypair format: first 32 bytes are seed
            secret_seed.copy_from_slice(&seed[..32]);
        } else {
            return Err(VaultError::InvalidKeypair(
                "Invalid seed length: expected 32 or 64 bytes".to_string(),
            ));
        }

        let dalek_secret = DalekSecretKey::from_bytes(&*secret_seed)
            .map_err(|e| VaultError::InvalidKeypair(e.to_string()))?;
        let dalek_public = DalekPublicKey::from(&dalek_secret);
        let public = Pubkey::new_from_array(dalek_public.to_bytes());

        Ok(Self {
            secret_seed,
            public,
            #[cfg(test)]
            on_drop_zeroed: None,
        })
    }

    /// Alias for `from_seed`.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, VaultError> {
        Self::from_seed(bytes)
    }

    /// Signs an arbitrary message directly from the zeroized secret key material.
    pub fn sign_message(&self, message: &[u8]) -> Signature {
        let dalek_secret =
            DalekSecretKey::from_bytes(&*self.secret_seed).expect("Valid 32-byte secret seed");
        let dalek_public = DalekPublicKey::from(&dalek_secret);
        let dalek_keypair = DalekKeypair {
            secret: dalek_secret,
            public: dalek_public,
        };
        let dalek_sig = dalek_keypair.sign(message);
        Signature::from(dalek_sig.to_bytes())
    }

    /// Returns the public key corresponding to this keypair.
    pub fn pubkey(&self) -> Pubkey {
        self.public
    }

    /// Returns true when the secret seed buffer contains all zeros.
    pub fn is_zeroized(&self) -> bool {
        self.secret_seed.iter().all(|&b| b == 0)
    }
}

impl Zeroize for ZeroizedKeypair {
    fn zeroize(&mut self) {
        self.secret_seed.zeroize();
    }
}

impl Drop for ZeroizedKeypair {
    fn drop(&mut self) {
        self.zeroize();
        #[cfg(test)]
        if let Some(flag) = &self.on_drop_zeroed {
            flag.store(
                self.secret_seed.iter().all(|&b| b == 0),
                std::sync::atomic::Ordering::SeqCst,
            );
        }
    }
}

/// Isolated Key Vault and Signer for Mode 2 Dedicated Sub-Wallets.
pub struct Mode2VaultSigner {
    db: LimitOrderDb,
    vault_provider: Arc<dyn KeyVaultProvider>,
    rate_limiter: RateLimiter,
    revocations_cache: RwLock<HashSet<String>>,
    cluster: String,
}

impl Mode2VaultSigner {
    pub fn new(
        db: LimitOrderDb,
        vault_provider: Arc<dyn KeyVaultProvider>,
        cluster: impl Into<String>,
    ) -> Self {
        Self {
            db,
            vault_provider,
            rate_limiter: RateLimiter::new(5, Duration::from_secs(60)),
            revocations_cache: RwLock::new(HashSet::new()),
            cluster: cluster.into(),
        }
    }

    /// Provisions a new dedicated trading sub-wallet for Mode 2.
    ///
    /// 1. Generates 32 bytes of secure cryptographic entropy directly into a Zeroizing container.
    /// 2. Derives the public key directly from the zeroized seed using supported `ed25519-dalek`.
    /// 3. Generates a unique DEK and encrypts it with the root KEK.
    /// 4. Encrypts the secret seed using DEK with AAD binding.
    /// 5. Persists the encrypted record to SQLite.
    /// 6. Returns only the public key, automatically wiping all plaintext secrets on drop.
    pub fn provision_dedicated_wallet(&self, owner_pubkey: &str) -> Result<Pubkey, VaultError> {
        // Generate 32 bytes of cryptographic entropy directly into a zeroizing buffer
        let mut seed = Zeroizing::new([0u8; 32]);
        rand::thread_rng().fill_bytes(&mut *seed);

        // Derive public key directly from zeroized seed using supported ed25519-dalek
        let dalek_secret = DalekSecretKey::from_bytes(&*seed)
            .map_err(|e| VaultError::InvalidKeypair(e.to_string()))?;
        let dalek_public = DalekPublicKey::from(&dalek_secret);
        let wallet_pubkey = Pubkey::new_from_array(dalek_public.to_bytes());
        let wallet_str = wallet_pubkey.to_string();

        // Generate unique random DEK directly into a zeroizing buffer
        let mut dek = Zeroizing::new([0u8; 32]);
        rand::thread_rng().fill_bytes(&mut *dek);

        // Encrypt DEK using KEK
        let (encrypted_dek, key_version) = self.vault_provider.encrypt_dek(&dek)?;

        // Encrypt seed using DEK with AAD
        let cipher = Aes256Gcm::new_from_slice(&*dek)
            .map_err(|e| VaultError::EncryptionFailed(e.to_string()))?;

        let mut nonce_bytes = [0u8; 12];
        rand::thread_rng().fill_bytes(&mut nonce_bytes);
        let nonce = Nonce::from_slice(&nonce_bytes);

        let aad = format!("{}:{}:{}", self.cluster, wallet_str, owner_pubkey);
        let payload = aes_gcm::aead::Payload {
            msg: &*seed,
            aad: aad.as_bytes(),
        };

        let encrypted_key_material = cipher
            .encrypt(nonce, payload)
            .map_err(|e| VaultError::EncryptionFailed(e.to_string()))?;

        // Save to transactional database with key_version
        self.db
            .save_dedicated_wallet(
                &wallet_str,
                owner_pubkey,
                &encrypted_key_material,
                &encrypted_dek,
                &nonce_bytes,
                key_version,
            )
            .map_err(|e| VaultError::Database(e.to_string()))?;

        // Log audit event
        let _ = self.db.record_audit_entry(&LimitOrderAuditEntry {
            timestamp_ms: now_millis(),
            wallet_pubkey: wallet_str,
            order_id: 0,
            candidate_id: None,
            action: LimitOrderAuditAction::SignatureApproved,
            reason: format!(
                "Dedicated sub-wallet provisioned for owner {}",
                owner_pubkey
            ),
        });

        Ok(wallet_pubkey)
    }

    /// Signs an authorized transaction message with the dedicated sub-wallet.
    ///
    /// The secret key is decrypted into an ephemeral zeroizing buffer, signs the message,
    /// and is dropped immediately.
    pub fn sign_message(
        &self,
        wallet_pubkey: &Pubkey,
        owner_pubkey: &str,
        message_bytes: &[u8],
        order_id: u64,
        candidate_id: Option<String>,
    ) -> Result<Signature, VaultError> {
        let wallet_str = wallet_pubkey.to_string();

        // 1. Check emergency revocation
        if self.is_revoked(&wallet_str) {
            let _ = self.db.record_audit_entry(&LimitOrderAuditEntry {
                timestamp_ms: now_millis(),
                wallet_pubkey: wallet_str.clone(),
                order_id,
                candidate_id: candidate_id.clone(),
                action: LimitOrderAuditAction::AuthorityRevoked,
                reason: "Signature rejected: wallet is revoked".to_string(),
            });
            return Err(VaultError::WalletRevoked(wallet_str));
        }

        // 2. Check rate limit
        if !self.rate_limiter.check_and_record(&wallet_str) {
            let _ = self.db.record_audit_entry(&LimitOrderAuditEntry {
                timestamp_ms: now_millis(),
                wallet_pubkey: wallet_str.clone(),
                order_id,
                candidate_id: candidate_id.clone(),
                action: LimitOrderAuditAction::RateLimitExceeded,
                reason: "Signature rejected: 5/min rate limit exceeded".to_string(),
            });
            return Err(VaultError::RateLimitExceeded(wallet_str));
        }

        // 3. Load encrypted record from database
        let record = self
            .db
            .get_dedicated_wallet(&wallet_str)
            .map_err(|e| VaultError::Database(e.to_string()))?
            .ok_or_else(|| VaultError::WalletNotFound(wallet_str.clone()))?;

        if record.owner_pubkey != owner_pubkey {
            return Err(VaultError::WalletNotFound(wallet_str.clone()));
        }

        if record.revoked {
            self.revocations_cache.write().insert(wallet_str.clone());
            return Err(VaultError::WalletRevoked(wallet_str));
        }

        // Re-fetch authoritative order and consent state immediately before decrypting key
        // material. Do not rely on a caller-supplied owner string or stale in-memory order.
        let order = self
            .db
            .get_order_for_user(order_id, owner_pubkey)
            .map_err(|e| VaultError::Database(e.to_string()))?
            .ok_or_else(|| {
                VaultError::AuthorizationRejected(
                    "order does not belong to authenticated owner".into(),
                )
            })?;
        let consent = order.consent_record.as_ref().ok_or_else(|| {
            VaultError::AuthorizationRejected("order has no recorded server-signing consent".into())
        })?;
        let now = now_millis() as i64 / 1000;
        let min_floors = order.required_floors();
        let pool_ok = match order.execution_provider {
            shared_types::limit_order::ExecutionProvider::PumpSwap => {
                consent.allowed_pool == order.pool_address
            }
            shared_types::limit_order::ExecutionProvider::LaunchLab => {
                order.pool_address.is_empty() || consent.allowed_pool == order.pool_address
            }
            shared_types::limit_order::ExecutionProvider::Jupiter
            | shared_types::limit_order::ExecutionProvider::Auto => true,
        };
        if order.execution_mode != LimitOrderMode::ServerAuthorized
            || order.status != LimitOrderStatus::TriggerDetected
            || order.user_pubkey != owner_pubkey
            || order.authorized_signer_pubkey.as_deref() != Some(wallet_str.as_str())
            || order.effective_signer_pubkey() != wallet_str
            || consent.user_pubkey != owner_pubkey
            || consent.dedicated_wallet_pubkey != wallet_str
            || consent.allowed_order_id != order_id
            || consent.allowed_provider != order.execution_provider
            || !pool_ok
            || consent.side != order.order_type.trade_side()
            || consent.allowed_program != order.execution_provider.expected_program_id()
            || consent.max_input_spend_atomic < order.input_amount_atomic
            || min_floors
                .iter()
                .any(|floor| consent.min_output_atomic > *floor)
            || consent.consent_token.trim().is_empty()
            || consent.revoked
            || now >= consent.expiry_timestamp
            || now >= order.expiry_timestamp
        {
            return Err(VaultError::AuthorizationRejected(
                "stored order, signer, consent scope, or expiry does not authorize this signature"
                    .into(),
            ));
        }

        // 4. Decrypt DEK using KEK with recorded key_version
        let dek = self
            .vault_provider
            .decrypt_dek(&record.encrypted_dek, record.key_version)?;

        // 5. Decrypt seed using DEK with AAD
        let cipher = Aes256Gcm::new_from_slice(&*dek)
            .map_err(|e| VaultError::DecryptionFailed(e.to_string()))?;
        let nonce = Nonce::from_slice(&record.nonce);

        let aad = format!("{}:{}:{}", self.cluster, wallet_str, owner_pubkey);
        let payload = aes_gcm::aead::Payload {
            msg: &record.encrypted_key_material,
            aad: aad.as_bytes(),
        };

        let decrypted_seed = Zeroizing::new(
            cipher
                .decrypt(nonce, payload)
                .map_err(|e| VaultError::DecryptionFailed(e.to_string()))?,
        );

        // 6. Derive ephemeral keypair, sign, and zeroize via ZeroizedKeypair Drop
        let keypair = ZeroizedKeypair::from_bytes(decrypted_seed.as_slice())?;
        let signature = keypair.sign_message(message_bytes);
        drop(keypair);

        // 7. Record success in audit log
        let _ = self.db.record_audit_entry(&LimitOrderAuditEntry {
            timestamp_ms: now_millis(),
            wallet_pubkey: wallet_str,
            order_id,
            candidate_id,
            action: LimitOrderAuditAction::SignatureApproved,
            reason: format!("Signature approved for order #{}", order_id),
        });

        Ok(signature)
    }

    /// Emergency revocation: blocks all subsequent signature operations for this wallet.
    pub fn revoke_wallet(
        &self,
        wallet_pubkey: &str,
        owner_pubkey: &str,
        reason: &str,
    ) -> Result<(), VaultError> {
        let revoked = self
            .db
            .revoke_dedicated_wallet_for_owner(wallet_pubkey, owner_pubkey)
            .map_err(|e| VaultError::Database(e.to_string()))?;
        if !revoked {
            return Err(VaultError::WalletNotFound(wallet_pubkey.to_string()));
        }
        self.revocations_cache
            .write()
            .insert(wallet_pubkey.to_string());

        let _ = self.db.record_audit_entry(&LimitOrderAuditEntry {
            timestamp_ms: now_millis(),
            wallet_pubkey: wallet_pubkey.to_string(),
            order_id: 0,
            candidate_id: None,
            action: LimitOrderAuditAction::AuthorityRevoked,
            reason: format!("Emergency revocation: {}", reason),
        });

        Ok(())
    }

    pub fn is_revoked(&self, wallet_pubkey: &str) -> bool {
        self.revocations_cache.read().contains(wallet_pubkey)
    }

    pub fn get_audit_log_for_wallet(
        &self,
        wallet_pubkey: &str,
    ) -> Result<Vec<LimitOrderAuditEntry>, VaultError> {
        self.db
            .get_audit_log_for_wallet(wallet_pubkey)
            .map_err(|e| VaultError::Database(e.to_string()))
    }
}

fn now_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_envelope_encryption_roundtrip() {
        let provider = LocalKmsKeyVaultProvider::new_ephemeral_for_tests();
        let mut dek = [0u8; 32];
        rand::thread_rng().fill_bytes(&mut dek);

        let (encrypted, key_ver) = provider.encrypt_dek(&dek).unwrap();
        let decrypted = provider.decrypt_dek(&encrypted, key_ver).unwrap();
        assert_eq!(&dek, &*decrypted);
    }

    fn create_triggered_order_for_vault_test(
        db: &LimitOrderDb,
        owner: &str,
        dedicated_pk: &Pubkey,
    ) -> u64 {
        use shared_types::intent::TradeSide;
        use shared_types::limit_order::{
            CreateLimitOrderRequest, ExecutionProvider, LimitOrderMode, LimitOrderStatus,
            LimitOrderType, ServerAuthorizedConsent,
        };

        let now = (now_millis() / 1000) as i64;
        let order = db
            .create_order(CreateLimitOrderRequest {
                user_pubkey: owner.to_string(),
                authorized_signer_pubkey: Some(dedicated_pk.to_string()),
                execution_mode: LimitOrderMode::ServerAuthorized,
                execution_provider: ExecutionProvider::PumpSwap,
                order_type: LimitOrderType::LimitBuy,
                pool_address: protocol_pumpswap::addresses::PUMP_AMM_PROGRAM.to_string(),
                base_mint: "Token11111111111111111111111111111111111111".to_string(),
                quote_mint: "So11111111111111111111111111111111111111112".to_string(),
                input_amount_atomic: 100_000_000,
                target_price_fp: Some(10_000_000),
                minimum_output_atomic: 1_000_000,
                tp_trigger_price_fp: None,
                tp_min_output_atomic: None,
                sl_trigger_price_fp: None,
                sl_execution_floor_atomic: None,
                slippage_bps: 100,
                expiry_seconds: 3600,
                consent: Some(ServerAuthorizedConsent {
                    user_pubkey: owner.to_string(),
                    dedicated_wallet_pubkey: dedicated_pk.to_string(),
                    allowed_order_id: 0,
                    max_input_spend_atomic: 100_000_000,
                    min_output_atomic: 1_000_000,
                    allowed_pool: protocol_pumpswap::addresses::PUMP_AMM_PROGRAM.to_string(),
                    allowed_program: protocol_pumpswap::addresses::PUMP_AMM_PROGRAM.to_string(),
                    allowed_provider: ExecutionProvider::PumpSwap,
                    side: TradeSide::Buy,
                    expiry_timestamp: now + 3600,
                    consent_token: "test_consent_token".to_string(),
                    revoked: false,
                    created_at: now,
                }),
            })
            .unwrap();

        db.transition_status_for_user(
            order.order_id,
            owner,
            &[LimitOrderStatus::Open],
            LimitOrderStatus::TriggerDetected,
            None,
            None,
        )
        .unwrap();

        order.order_id
    }

    #[test]
    fn test_provision_and_sign_with_zeroization() {
        let db = LimitOrderDb::in_memory().unwrap();
        let provider = Arc::new(LocalKmsKeyVaultProvider::new_ephemeral_for_tests());
        let signer = Mode2VaultSigner::new(db.clone(), provider, "mainnet-beta");

        let owner = "11111111111111111111111111111111";
        let wallet_pubkey = signer.provision_dedicated_wallet(owner).unwrap();
        let order_id = create_triggered_order_for_vault_test(&db, owner, &wallet_pubkey);

        let message = b"test transaction message for signing";
        let signature = signer
            .sign_message(
                &wallet_pubkey,
                owner,
                message,
                order_id,
                Some("cand-1".to_string()),
            )
            .unwrap();

        // Verify signature against public key
        assert!(signature.verify(&wallet_pubkey.to_bytes(), message));
    }

    #[test]
    fn test_emergency_revocation_blocks_signing() {
        let db = LimitOrderDb::in_memory().unwrap();
        let provider = Arc::new(LocalKmsKeyVaultProvider::new_ephemeral_for_tests());
        let signer = Mode2VaultSigner::new(db, provider, "mainnet-beta");

        let owner = "11111111111111111111111111111111";
        let wallet_pubkey = signer.provision_dedicated_wallet(owner).unwrap();

        // Revoke
        signer
            .revoke_wallet(
                &wallet_pubkey.to_string(),
                owner,
                "User triggered kill switch",
            )
            .unwrap();

        // Attempt to sign should fail with WalletRevoked
        let err = signer
            .sign_message(&wallet_pubkey, owner, b"hello", 1, None)
            .unwrap_err();

        assert!(matches!(err, VaultError::WalletRevoked(_)));
    }

    #[test]
    fn test_rate_limiter_caps_at_5_per_minute() {
        let db = LimitOrderDb::in_memory().unwrap();
        let provider = Arc::new(LocalKmsKeyVaultProvider::new_ephemeral_for_tests());
        let signer = Mode2VaultSigner::new(db.clone(), provider, "mainnet-beta");

        let owner = "11111111111111111111111111111111";
        let wallet_pubkey = signer.provision_dedicated_wallet(owner).unwrap();

        // First 5 sign operations succeed (each backed by an authorized TriggerDetected order)
        for _ in 1..=5 {
            let order_id = create_triggered_order_for_vault_test(&db, owner, &wallet_pubkey);
            assert!(
                signer
                    .sign_message(&wallet_pubkey, owner, b"msg", order_id, None)
                    .is_ok()
            );
        }

        // 6th sign operation fails with RateLimitExceeded
        let order_id_6 = create_triggered_order_for_vault_test(&db, owner, &wallet_pubkey);
        let err = signer
            .sign_message(&wallet_pubkey, owner, b"msg", order_id_6, None)
            .unwrap_err();
        assert!(matches!(err, VaultError::RateLimitExceeded(_)));
    }

    #[test]
    fn test_zeroized_keypair_zeroizes_secret_buffer_on_drop() {
        use solana_sdk::signature::Keypair;
        use solana_sdk::signer::Signer;
        use std::sync::atomic::{AtomicBool, Ordering};

        let kp = Keypair::new();
        let seed = kp.to_bytes();
        let msg = b"verify zeroized keypair drop";
        let expected_sig = kp.sign_message(msg);

        let zeroed_on_drop = Arc::new(AtomicBool::new(false));
        let mut zk = ZeroizedKeypair::from_bytes(&seed).unwrap();
        zk.on_drop_zeroed = Some(zeroed_on_drop.clone());

        assert!(!zk.is_zeroized());
        assert_eq!(zk.pubkey(), kp.pubkey());
        assert_eq!(zk.sign_message(msg), expected_sig);

        drop(zk);
        assert!(
            zeroed_on_drop.load(Ordering::SeqCst),
            "ZeroizedKeypair Drop must wipe secret_seed buffer to all zeros"
        );
    }
}
