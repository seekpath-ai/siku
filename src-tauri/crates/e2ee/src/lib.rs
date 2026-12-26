//! Strict account-level E2EE primitives.
//!
//! The account root key is generated on a client and is never sent to the
//! relay in the clear. It is shipped in small "wrapped" envelopes which only
//! a recovery secret or a target device can open:
//!
//! - recovery wrap: HKDF(recovery_secret, salt) -> AES-256-GCM(ARK)
//! - device wrap:   ephemeral X25519(ephemeral, device_public) -> HKDF -> AEAD(ARK)
//!
//! Serialization of the *user-facing* recovery phrase is deliberately kept
//! outside this module; the phrase codec can be changed without changing the
//! sealed key format.

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::Engine;
use hkdf::Hkdf;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use zeroize::ZeroizeOnDrop;
use x25519_dalek::{PublicKey, StaticSecret};

pub const ROOT_KEY_LEN: usize = 32;
pub const RECOVERY_SECRET_LEN: usize = 32;
pub const DEVICE_KEY_LEN: usize = 32;
pub const NONCE_LEN: usize = 12;
pub const SALT_LEN: usize = 16;
const WRAP_VERSION: u8 = 1;
const AAD_PREFIX: &[u8] = b"siku-e2ee-v1";

/// Account encryption root key. It is generated locally and must never be
/// logged or sent to the relay unwrapped.
#[derive(Clone, ZeroizeOnDrop)]
pub struct AccountRootKey([u8; ROOT_KEY_LEN]);

impl AccountRootKey {
    pub fn generate() -> Self {
        let mut key = [0u8; ROOT_KEY_LEN];
        rand::thread_rng().fill_bytes(&mut key);
        Self(key)
    }

    pub fn from_bytes(bytes: [u8; ROOT_KEY_LEN]) -> Self {
        Self(bytes)
    }

    pub fn to_bytes(&self) -> [u8; ROOT_KEY_LEN] {
        self.0
    }

    /// Stable, non-reversible display/verification id. It is safe to show to
    /// the user and to store alongside the wrapped key; it is not a secret.
    pub fn fingerprint(&self) -> String {
        let mut h = Sha256::new();
        h.update(AAD_PREFIX);
        h.update(b":fingerprint:");
        h.update(self.0);
        hex::encode(&h.finalize()[..12])
    }
}

/// High-entropy recovery material. Its human-readable encoding is a separate
/// concern; decode the phrase to these 32 bytes on the client and pass them
/// only to the functions in this module.
#[derive(Clone, ZeroizeOnDrop)]
pub struct RecoverySecret([u8; RECOVERY_SECRET_LEN]);

impl RecoverySecret {
    pub fn generate() -> Self {
        let mut bytes = [0u8; RECOVERY_SECRET_LEN];
        rand::thread_rng().fill_bytes(&mut bytes);
        Self(bytes)
    }

    pub fn from_bytes(bytes: [u8; RECOVERY_SECRET_LEN]) -> Self {
        Self(bytes)
    }

    pub fn to_bytes(&self) -> [u8; RECOVERY_SECRET_LEN] {
        self.0
    }
}

/// An ARK sealed by a recovery secret. The relay may store this structure.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecoveryKeyWrap {
    pub version: u8,
    pub salt: String,
    pub nonce: String,
    pub ciphertext: String,
}

/// An ARK sealed for one target device. `ephemeral_public` is needed by the
/// target device to perform the ECDH operation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceKeyWrap {
    pub version: u8,
    pub ephemeral_public: String,
    pub nonce: String,
    pub ciphertext: String,
}

/// Ephemeral public key + private key pair for targeting one device.
pub struct DeviceTarget {
    public: [u8; DEVICE_KEY_LEN],
}

impl DeviceTarget {
    pub fn from_bytes(public: [u8; DEVICE_KEY_LEN]) -> Self {
        Self { public }
    }

    pub fn public_bytes(&self) -> [u8; DEVICE_KEY_LEN] {
        self.public
    }
}

/// A device's static X25519 keypair. In production the private half belongs
/// in the OS credential store, not in the application database in clear.
pub struct DeviceKeypair {
    secret: StaticSecret,
    public: [u8; DEVICE_KEY_LEN],
}

impl DeviceKeypair {
    pub fn generate() -> Self {
        let mut bytes = [0u8; 32];
        rand::thread_rng().fill_bytes(&mut bytes);
        let secret = StaticSecret::from(bytes);
        let public = PublicKey::from(&secret).to_bytes();
        Self { secret, public }
    }

    pub fn public_bytes(&self) -> [u8; DEVICE_KEY_LEN] {
        self.public
    }

    pub fn secret_bytes(&self) -> [u8; 32] {
        self.secret.to_bytes()
    }

    pub fn from_secret_bytes(bytes: [u8; 32]) -> Self {
        let secret = StaticSecret::from(bytes);
        let public = PublicKey::from(&secret).to_bytes();
        Self { secret, public }
    }
}

fn aad(account_id: &str, key_version: u32, kind: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(AAD_PREFIX.len() + kind.len() + account_id.len() + 8);
    out.extend_from_slice(AAD_PREFIX);
    out.extend_from_slice(b":");
    out.extend_from_slice(kind.as_bytes());
    out.extend_from_slice(b":");
    out.extend_from_slice(account_id.as_bytes());
    out.extend_from_slice(b":");
    out.extend_from_slice(&key_version.to_be_bytes());
    out
}

fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn unb64(s: &str) -> Result<Vec<u8>, String> {
    base64::engine::general_purpose::STANDARD
        .decode(s)
        .map_err(|e| format!("invalid base64: {e}"))
}

fn derive_recovery_kek(secret: &[u8], salt: &[u8]) -> Result<[u8; 32], String> {
    let hkdf = Hkdf::<Sha256>::new(Some(salt), secret);
    let mut kek = [0u8; 32];
    hkdf.expand(b"siku-e2ee-v1:recovery-wrap", &mut kek)
        .map_err(|_| "recovery KDF failed".to_string())?;
    Ok(kek)
}

fn derive_device_kek(shared: &[u8], ephemeral_public: &[u8]) -> Result<[u8; 32], String> {
    let hkdf = Hkdf::<Sha256>::new(Some(ephemeral_public), shared);
    let mut kek = [0u8; 32];
    hkdf.expand(b"siku-e2ee-v1:device-wrap", &mut kek)
        .map_err(|_| "device KDF failed".to_string())?;
    Ok(kek)
}

pub fn wrap_root_key_with_recovery(
    root: &AccountRootKey,
    recovery: &RecoverySecret,
    account_id: &str,
    key_version: u32,
) -> Result<RecoveryKeyWrap, String> {
    let mut salt = [0u8; SALT_LEN];
    rand::thread_rng().fill_bytes(&mut salt);
    let kek = derive_recovery_kek(&recovery.0, &salt)?;
    let cipher = Aes256Gcm::new_from_slice(&kek).map_err(|e| format!("key init: {e}"))?;
    let mut nonce = [0u8; NONCE_LEN];
    rand::thread_rng().fill_bytes(&mut nonce);
    let ct = cipher
        .encrypt(
            Nonce::from_slice(&nonce),
            Payload {
                msg: &root.0,
                aad: &aad(account_id, key_version, "recovery"),
            },
        )
        .map_err(|e| format!("wrap failed: {e}"))?;
    Ok(RecoveryKeyWrap {
        version: WRAP_VERSION,
        salt: b64(&salt),
        nonce: b64(&nonce),
        ciphertext: b64(&ct),
    })
}

pub fn unwrap_root_key_with_recovery(
    wrapped: &RecoveryKeyWrap,
    recovery: &RecoverySecret,
    account_id: &str,
    key_version: u32,
) -> Result<AccountRootKey, String> {
    if wrapped.version != WRAP_VERSION {
        return Err(format!("unsupported recovery wrap version {}", wrapped.version));
    }
    let salt = unb64(&wrapped.salt)?;
    let nonce = unb64(&wrapped.nonce)?;
    if nonce.len() != NONCE_LEN {
        return Err("bad recovery nonce".to_string());
    }
    let kek = derive_recovery_kek(&recovery.0, &salt)?;
    let cipher = Aes256Gcm::new_from_slice(&kek).map_err(|e| format!("key init: {e}"))?;
    let plain = cipher
        .decrypt(
            Nonce::from_slice(&nonce),
            Payload {
                msg: &unb64(&wrapped.ciphertext)?,
                aad: &aad(account_id, key_version, "recovery"),
            },
        )
        .map_err(|_| "recovery code or account identity is incorrect".to_string())?;
    let bytes: [u8; ROOT_KEY_LEN] = plain
        .try_into()
        .map_err(|_| "wrapped root key has invalid length".to_string())?;
    Ok(AccountRootKey(bytes))
}

pub fn wrap_root_key_for_device(
    root: &AccountRootKey,
    target: &DeviceTarget,
    account_id: &str,
    key_version: u32,
) -> Result<DeviceKeyWrap, String> {
    let mut ephemeral_bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut ephemeral_bytes);
    let ephemeral = StaticSecret::from(ephemeral_bytes);
    let ephemeral_public = PublicKey::from(&ephemeral).to_bytes();
    let target_public = PublicKey::from(target.public);
    let shared = ephemeral.diffie_hellman(&target_public);
    let kek = derive_device_kek(shared.as_bytes(), &ephemeral_public)?;
    let cipher = Aes256Gcm::new_from_slice(&kek).map_err(|e| format!("key init: {e}"))?;
    let mut nonce = [0u8; NONCE_LEN];
    rand::thread_rng().fill_bytes(&mut nonce);
    let ct = cipher
        .encrypt(
            Nonce::from_slice(&nonce),
            Payload {
                msg: &root.0,
                aad: &aad(account_id, key_version, "device"),
            },
        )
        .map_err(|e| format!("wrap failed: {e}"))?;
    Ok(DeviceKeyWrap {
        version: WRAP_VERSION,
        ephemeral_public: b64(&ephemeral_public),
        nonce: b64(&nonce),
        ciphertext: b64(&ct),
    })
}

pub fn unwrap_root_key_for_device(
    wrapped: &DeviceKeyWrap,
    device: &DeviceKeypair,
    account_id: &str,
    key_version: u32,
) -> Result<AccountRootKey, String> {
    if wrapped.version != WRAP_VERSION {
        return Err(format!("unsupported device wrap version {}", wrapped.version));
    }
    let ephemeral_public: [u8; 32] = unb64(&wrapped.ephemeral_public)?
        .try_into()
        .map_err(|_| "bad ephemeral public key".to_string())?;
    let nonce = unb64(&wrapped.nonce)?;
    if nonce.len() != NONCE_LEN {
        return Err("bad device nonce".to_string());
    }
    let shared = device
        .secret
        .diffie_hellman(&PublicKey::from(ephemeral_public));
    let kek = derive_device_kek(shared.as_bytes(), &ephemeral_public)?;
    let cipher = Aes256Gcm::new_from_slice(&kek).map_err(|e| format!("key init: {e}"))?;
    let plain = cipher
        .decrypt(
            Nonce::from_slice(&nonce),
            Payload {
                msg: &unb64(&wrapped.ciphertext)?,
                aad: &aad(account_id, key_version, "device"),
            },
        )
        .map_err(|_| "device wrap could not be opened".to_string())?;
    let bytes: [u8; ROOT_KEY_LEN] = plain
        .try_into()
        .map_err(|_| "wrapped root key has invalid length".to_string())?;
    Ok(AccountRootKey(bytes))
}

/// SHA-256 of a chunk plaintext, used client-side before keyed object naming.
pub fn plaintext_chunk_hash(data: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(data);
    h.finalize().into()
}

/// Keyed object id for content-addressed encrypted chunks. The server sees an
/// opaque id but cannot derive the plaintext hash or link it across accounts.
pub fn object_id(root: &AccountRootKey, key_version: u32, plaintext_hash: &[u8; 32]) -> String {
    let hkdf = Hkdf::<Sha256>::new(Some(&key_version.to_be_bytes()), &root.0);
    let mut id = [0u8; 32];
    // HKDF expand is infallible for 32 bytes.
    hkdf.expand(plaintext_hash, &mut id).unwrap_or_default();
    hex::encode(id)
}

/// Encrypt one content-addressed object. Output is `nonce || ciphertext` so
/// the relay can store a single opaque byte string. The derived key and AAD
/// are bound to the key version and object id.
pub fn encrypt_object(
    root: &AccountRootKey,
    key_version: u32,
    object_id: &str,
    plaintext: &[u8],
) -> Result<Vec<u8>, String> {
    let hkdf = Hkdf::<Sha256>::new(Some(&key_version.to_be_bytes()), &root.0);
    let mut key = [0u8; 32];
    hkdf.expand(
        format!("siku-e2ee-v1:object:{object_id}").as_bytes(),
        &mut key,
    )
    .map_err(|_| "object KDF failed".to_string())?;
    let cipher = Aes256Gcm::new_from_slice(&key).map_err(|e| format!("key init: {e}"))?;
    let mut nonce = [0u8; NONCE_LEN];
    rand::thread_rng().fill_bytes(&mut nonce);
    let aad = format!("siku-e2ee-v1:object:{key_version}:{object_id}");
    let ciphertext = cipher
        .encrypt(
            Nonce::from_slice(&nonce),
            Payload {
                msg: plaintext,
                aad: aad.as_bytes(),
            },
        )
        .map_err(|e| format!("object encrypt failed: {e}"))?;
    let mut out = Vec::with_capacity(NONCE_LEN + ciphertext.len());
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&ciphertext);
    Ok(out)
}

pub fn decrypt_object(
    root: &AccountRootKey,
    key_version: u32,
    object_id: &str,
    sealed: &[u8],
) -> Result<Vec<u8>, String> {
    if sealed.len() <= NONCE_LEN {
        return Err("sealed object is too short".to_string());
    }
    let hkdf = Hkdf::<Sha256>::new(Some(&key_version.to_be_bytes()), &root.0);
    let mut key = [0u8; 32];
    hkdf.expand(
        format!("siku-e2ee-v1:object:{object_id}").as_bytes(),
        &mut key,
    )
    .map_err(|_| "object KDF failed".to_string())?;
    let cipher = Aes256Gcm::new_from_slice(&key).map_err(|e| format!("key init: {e}"))?;
    let aad = format!("siku-e2ee-v1:object:{key_version}:{object_id}");
    cipher
        .decrypt(
            Nonce::from_slice(&sealed[..NONCE_LEN]),
            Payload {
                msg: &sealed[NONCE_LEN..],
                aad: aad.as_bytes(),
            },
        )
        .map_err(|_| "object decrypt failed (wrong key or tampered data)".to_string())
}

// ── User-facing recovery code ───────────────────────────────────────────────
//
// The recovery secret is 256 bits of random data. We encode 32 bytes plus a
// 2-byte checksum in Crockford-friendly base32 (A-Z, 2-7) so a user can save
// or type it without ambiguous 0/O/1/I characters. The user-facing phrase is
// not the root key; it is only the input to the HKDF that opens a sealed ARK.

const RECOVERY_CODE_GROUP: usize = 4;
const RECOVERY_CODE_CHECKSUM_DOMAIN: &[u8] = b"siku-e2ee-v1:recovery-code-checksum";

fn recovery_code_checksum(secret: &[u8; RECOVERY_SECRET_LEN]) -> [u8; 2] {
    let mut h = Sha256::new();
    h.update(RECOVERY_CODE_CHECKSUM_DOMAIN);
    h.update(secret);
    let digest = h.finalize();
    [digest[0], digest[1]]
}

fn group_code(raw: &str) -> String {
    raw.as_bytes()
        .chunks(RECOVERY_CODE_GROUP)
        .map(|chunk| std::str::from_utf8(chunk).unwrap_or_default())
        .collect::<Vec<_>>()
        .join("-")
}

pub fn encode_recovery_code(secret: &RecoverySecret) -> String {
    let mut bytes = Vec::with_capacity(RECOVERY_SECRET_LEN + 2);
    bytes.extend_from_slice(&secret.0);
    bytes.extend_from_slice(&recovery_code_checksum(&secret.0));
    group_code(&data_encoding::BASE32_NOPAD.encode(&bytes))
}

pub fn decode_recovery_code(code: &str) -> Result<RecoverySecret, String> {
    let normalized: String = code
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .map(|c| c.to_ascii_uppercase())
        .collect();
    if normalized.is_empty() {
        return Err("恢复码为空".to_string());
    }
    let bytes = data_encoding::BASE32_NOPAD
        .decode(normalized.as_bytes())
        .map_err(|_| "恢复码格式不正确".to_string())?;
    if bytes.len() != RECOVERY_SECRET_LEN + 2 {
        return Err("恢复码长度不正确".to_string());
    }
    let secret: [u8; RECOVERY_SECRET_LEN] = bytes[..RECOVERY_SECRET_LEN]
        .try_into()
        .map_err(|_| "恢复码长度不正确".to_string())?;
    let expected = recovery_code_checksum(&secret);
    if bytes[RECOVERY_SECRET_LEN..] != expected {
        return Err("恢复码校验失败，请检查是否抄错".to_string());
    }
    Ok(RecoverySecret(secret))
}

// ── Device pairing short authentication string ─────────────────────────────
//
// A compromised relay could substitute the new device's public key in an
// enrollment request. Both devices therefore derive and display the same
// short code from the two public keys and the enrollment nonce. The user
// compares the two screens before approving. A 12-digit code is too large for
// a malicious relay to brute-force while remaining quick to compare.

pub fn device_pairing_sas(
    account_id: &str,
    device_a_public: &[u8; DEVICE_KEY_LEN],
    device_b_public: &[u8; DEVICE_KEY_LEN],
    request_nonce: &[u8],
) -> String {
    let (first, second) = if device_a_public <= device_b_public {
        (device_a_public, device_b_public)
    } else {
        (device_b_public, device_a_public)
    };
    let mut h = Sha256::new();
    h.update(AAD_PREFIX);
    h.update(b":device-pairing-sas:");
    h.update(account_id.as_bytes());
    h.update(b":");
    h.update(request_nonce);
    h.update(b":");
    h.update(first);
    h.update(second);
    let digest = h.finalize();
    // 6 bytes is ample for a 12-digit user-visible code.
    let mut value = 0u64;
    for b in &digest[..6] {
        value = (value << 8) | u64::from(*b);
    }
    format!("{:012}", value % 1_000_000_000_000)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_wrap_roundtrip() {
        let root = AccountRootKey::generate();
        let recovery = RecoverySecret::generate();
        let wrapped = wrap_root_key_with_recovery(&root, &recovery, "acct-1", 1).unwrap();
        let opened = unwrap_root_key_with_recovery(&wrapped, &recovery, "acct-1", 1).unwrap();
        assert_eq!(root.to_bytes(), opened.to_bytes());
        assert!(unwrap_root_key_with_recovery(&wrapped, &recovery, "acct-2", 1).is_err());
        assert!(unwrap_root_key_with_recovery(&wrapped, &RecoverySecret::generate(), "acct-1", 1).is_err());
    }

    #[test]
    fn device_wrap_roundtrip() {
        let root = AccountRootKey::generate();
        let device = DeviceKeypair::generate();
        let target = DeviceTarget::from_bytes(device.public_bytes());
        let wrapped = wrap_root_key_for_device(&root, &target, "acct-1", 1).unwrap();
        let opened = unwrap_root_key_for_device(&wrapped, &device, "acct-1", 1).unwrap();
        assert_eq!(root.to_bytes(), opened.to_bytes());
        let other = DeviceKeypair::generate();
        assert!(unwrap_root_key_for_device(&wrapped, &other, "acct-1", 1).is_err());
    }

    #[test]
    fn tampered_wrap_fails() {
        let root = AccountRootKey::generate();
        let recovery = RecoverySecret::generate();
        let mut wrapped = wrap_root_key_with_recovery(&root, &recovery, "acct-1", 1).unwrap();
        let mut ct = unb64(&wrapped.ciphertext).unwrap();
        ct[0] ^= 1;
        wrapped.ciphertext = b64(&ct);
        assert!(unwrap_root_key_with_recovery(&wrapped, &recovery, "acct-1", 1).is_err());
    }

    #[test]
    fn object_encrypt_roundtrip_and_binding() {
        let root = AccountRootKey::generate();
        let id = "01".repeat(32);
        let sealed = encrypt_object(&root, 1, &id, b"chunk payload").unwrap();
        let plain = decrypt_object(&root, 1, &id, &sealed).unwrap();
        assert_eq!(plain, b"chunk payload");
        assert!(decrypt_object(&root, 2, &id, &sealed).is_err());
        assert!(decrypt_object(&AccountRootKey::generate(), 1, &id, &sealed).is_err());
        assert!(decrypt_object(&root, 1, &"02".repeat(32), &sealed).is_err());
    }

    #[test]
    fn recovery_code_roundtrip_and_normalization() {
        let secret = RecoverySecret::generate();
        let code = encode_recovery_code(&secret);
        let decoded = decode_recovery_code(&code).unwrap();
        assert_eq!(secret.to_bytes(), decoded.to_bytes());
        let lowered = format!("  {}  ", code.to_ascii_lowercase().replace('-', " "));
        let decoded2 = decode_recovery_code(&lowered).unwrap();
        assert_eq!(secret.to_bytes(), decoded2.to_bytes());
    }

    #[test]
    fn recovery_code_rejects_typos() {
        let secret = RecoverySecret::generate();
        let mut code = encode_recovery_code(&secret);
        let last = code.pop().unwrap();
        code.push(if last == 'A' { 'B' } else { 'A' });
        assert!(decode_recovery_code(&code).is_err());
    }

    #[test]
    fn pairing_sas_is_symmetric_and_binding() {
        let a = DeviceKeypair::generate();
        let b = DeviceKeypair::generate();
        let s1 = device_pairing_sas("acct-1", &a.public_bytes(), &b.public_bytes(), b"req-1");
        let s2 = device_pairing_sas("acct-1", &b.public_bytes(), &a.public_bytes(), b"req-1");
        assert_eq!(s1, s2);
        assert_eq!(s1.len(), 12);
        let s3 = device_pairing_sas("acct-1", &a.public_bytes(), &b.public_bytes(), b"req-2");
        assert_ne!(s1, s3);
        assert!(s1.bytes().all(|c| c.is_ascii_digit()));
    }

    #[test]
    fn object_id_is_account_and_version_bound() {
        let root = AccountRootKey::generate();
        let h = plaintext_chunk_hash(b"hello");
        let a = object_id(&root, 1, &h);
        let b = object_id(&root, 2, &h);
        let other = object_id(&AccountRootKey::generate(), 1, &h);
        assert_ne!(a, b);
        assert_ne!(a, other);
    }
}
