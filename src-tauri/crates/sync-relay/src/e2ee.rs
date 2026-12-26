//! E2EE account/key-bundle metadata.
//!
//! This store shares the relay metadata SQLite database with accounts,
//! orders, mailbox tables and remote leases. The relay only ever sees wrapped
//! keys and public device keys; no root key, recovery code or plaintext
//! content is stored here.

use anyhow::Context;
use base64::Engine;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS e2ee_accounts (
    user_id         TEXT PRIMARY KEY,
    state           TEXT NOT NULL,
    key_version     INTEGER NOT NULL,
    fingerprint     TEXT NOT NULL,
    created_at      INTEGER NOT NULL,
    updated_at      INTEGER NOT NULL,
    activated_at    INTEGER
);
CREATE TABLE IF NOT EXISTS e2ee_recovery_wraps (
    user_id         TEXT NOT NULL,
    key_version     INTEGER NOT NULL,
    version         INTEGER NOT NULL,
    salt            TEXT NOT NULL,
    nonce           TEXT NOT NULL,
    ciphertext      TEXT NOT NULL,
    created_at      INTEGER NOT NULL,
    PRIMARY KEY (user_id, key_version)
);
CREATE TABLE IF NOT EXISTS e2ee_device_wraps (
    user_id         TEXT NOT NULL,
    key_version     INTEGER NOT NULL,
    device_id       TEXT NOT NULL,
    version         INTEGER NOT NULL,
    ephemeral_public TEXT NOT NULL,
    nonce           TEXT NOT NULL,
    ciphertext      TEXT NOT NULL,
    wrapped_at      INTEGER NOT NULL,
    PRIMARY KEY (user_id, key_version, device_id)
);
CREATE TABLE IF NOT EXISTS e2ee_devices (
    user_id         TEXT NOT NULL,
    device_id       TEXT NOT NULL,
    public_key      TEXT NOT NULL,
    created_at      INTEGER NOT NULL,
    revoked_at      INTEGER,
    PRIMARY KEY (user_id, device_id)
);
CREATE TABLE IF NOT EXISTS e2ee_enroll_requests (
    id               TEXT PRIMARY KEY,
    user_id          TEXT NOT NULL,
    device_id        TEXT NOT NULL,
    device_public_key TEXT NOT NULL,
    nonce            TEXT NOT NULL,
    status           TEXT NOT NULL,
    created_at       INTEGER NOT NULL,
    expires_at       INTEGER NOT NULL,
    approved_by_device_id TEXT,
    approved_at      INTEGER,
    wrap_version     INTEGER,
    ephemeral_public TEXT,
    wrap_nonce       TEXT,
    wrap_ciphertext  TEXT
);
CREATE INDEX IF NOT EXISTS idx_e2ee_enroll_user_status
    ON e2ee_enroll_requests(user_id, status, expires_at);
CREATE TABLE IF NOT EXISTS e2ee_objects (
    user_id         TEXT NOT NULL,
    object_id       TEXT NOT NULL,
    key_version     INTEGER NOT NULL,
    size            INTEGER NOT NULL,
    created_at      INTEGER NOT NULL,
    backend         TEXT NOT NULL DEFAULT 'local',
    ciphertext_sha256 TEXT NOT NULL DEFAULT '',
    PRIMARY KEY (user_id, object_id)
);
CREATE TABLE IF NOT EXISTS e2ee_manifests (
    user_id         TEXT NOT NULL,
    manifest_id     TEXT NOT NULL,
    key_version     INTEGER NOT NULL,
    ciphertext      TEXT NOT NULL,
    size            INTEGER NOT NULL,
    created_at      INTEGER NOT NULL,
    -- When this manifest stopped being latest. GC retains retired manifests
    -- for a grace window so offline devices can still finish a sync.
    retired_at      INTEGER,
    PRIMARY KEY (user_id, manifest_id)
);
CREATE TABLE IF NOT EXISTS e2ee_latest_manifests (
    user_id         TEXT PRIMARY KEY,
    manifest_id     TEXT NOT NULL,
    updated_at      INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS e2ee_manifest_refs (
    user_id         TEXT NOT NULL,
    manifest_id     TEXT NOT NULL,
    object_id       TEXT NOT NULL,
    PRIMARY KEY (user_id, manifest_id, object_id)
);
CREATE TABLE IF NOT EXISTS e2ee_rotation_sessions (
    id                    TEXT PRIMARY KEY,
    user_id               TEXT NOT NULL,
    from_key_version      INTEGER NOT NULL,
    to_key_version        INTEGER NOT NULL,
    initiator_device_id   TEXT NOT NULL,
    mode                  TEXT NOT NULL,
    status                TEXT NOT NULL,
    fingerprint           TEXT NOT NULL,
    device_public_key     TEXT NOT NULL,
    recovery_wrap         TEXT NOT NULL,
    device_wrap           TEXT NOT NULL,
    manifest_id           TEXT,
    created_at            INTEGER NOT NULL,
    expires_at            INTEGER NOT NULL,
    committed_at          INTEGER
);
CREATE INDEX IF NOT EXISTS idx_e2ee_rotation_user_status
    ON e2ee_rotation_sessions(user_id, status, expires_at);
CREATE TABLE IF NOT EXISTS e2ee_rotation_wraps (
    rotation_id      TEXT NOT NULL,
    user_id          TEXT NOT NULL,
    device_id        TEXT NOT NULL,
    public_key       TEXT NOT NULL,
    device_wrap      TEXT NOT NULL,
    PRIMARY KEY (rotation_id, device_id)
);
-- Root-authenticated, client-encrypted device roster. The relay stores only
-- opaque bytes and cannot substitute public keys for all-device rotation.
CREATE TABLE IF NOT EXISTS e2ee_rosters (
    user_id          TEXT PRIMARY KEY,
    key_version      INTEGER NOT NULL,
    ciphertext       TEXT NOT NULL,
    updated_at       INTEGER NOT NULL
);
-- Pre-rotation flush/ready barrier. While a preflight is sealed, normal
-- data writes are blocked until the initiator starts a rotation, aborts, or
-- the preflight expires.
CREATE TABLE IF NOT EXISTS e2ee_rotation_preflights (
    id                   TEXT PRIMARY KEY,
    user_id              TEXT NOT NULL,
    initiator_device_id  TEXT NOT NULL,
    created_at           INTEGER NOT NULL,
    expires_at           INTEGER NOT NULL,
    sealed_at            INTEGER,
    aborted_at           INTEGER
);
CREATE TABLE IF NOT EXISTS e2ee_rotation_preflight_targets (
    preflight_id  TEXT NOT NULL,
    user_id       TEXT NOT NULL,
    device_id     TEXT NOT NULL,
    ready_at      INTEGER,
    PRIMARY KEY (preflight_id, device_id)
);
CREATE INDEX IF NOT EXISTS idx_preflight_user
    ON e2ee_rotation_preflights(user_id, aborted_at, expires_at);
";

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecoveryKeyWrap {
    pub version: u8,
    pub salt: String,
    pub nonce: String,
    pub ciphertext: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceKeyWrap {
    pub version: u8,
    pub ephemeral_public: String,
    pub nonce: String,
    pub ciphertext: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountE2ee {
    pub state: String,
    pub key_version: u32,
    pub fingerprint: String,
    pub created_at: u64,
    pub updated_at: u64,
    pub activated_at: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct StoredDeviceWrap {
    pub wrap: DeviceKeyWrap,
    pub wrapped_at: u64,
}

#[derive(Debug, Clone)]
pub struct StoredRecoveryWrap {
    pub wrap: RecoveryKeyWrap,
    pub created_at: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct DeviceInfo {
    pub device_id: String,
    pub public_key: String,
    pub has_wrap: bool,
    pub revoked: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ObjectMeta {
    pub object_id: String,
    pub key_version: u32,
    pub size: u64,
    pub created_at: u64,
    pub backend: String,
    pub ciphertext_sha256: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ManifestRecord {
    pub manifest_id: String,
    pub key_version: u32,
    pub ciphertext: String,
    pub size: u64,
    pub created_at: u64,
    pub objects: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct ManifestGcInfo {
    pub manifest_id: String,
    pub retired_at: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RotationPreflightView {
    pub id: String,
    pub status: String,
    pub target_count: u32,
    pub ready_count: u32,
    pub expires_at: u64,
    pub initiator_device_id: String,
    pub is_target: bool,
    pub ready: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct StoredRoster {
    pub key_version: u32,
    pub ciphertext: String,
    pub updated_at: u64,
}

#[derive(Debug, Clone)]
pub struct RotationTarget {
    pub device_id: String,
    pub public_key: String,
    pub device_wrap: DeviceKeyWrap,
}

#[derive(Debug, Clone)]
pub struct RotationSession {
    pub id: String,
    pub user_id: String,
    pub from_key_version: u32,
    pub to_key_version: u32,
    pub initiator_device_id: String,
    pub mode: String,
    pub status: String,
    pub fingerprint: String,
    pub device_public_key: String,
    pub recovery_wrap: RecoveryKeyWrap,
    pub device_wrap: DeviceKeyWrap,
    pub manifest_id: Option<String>,
    pub created_at: u64,
    pub expires_at: u64,
    pub committed_at: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct EnrollRequest {
    pub id: String,
    pub device_id: String,
    pub device_public_key: String,
    pub nonce: String,
    pub status: String,
    pub created_at: u64,
    pub expires_at: u64,
    pub approved_by_device_id: Option<String>,
    pub approved_at: Option<u64>,
    pub wrap: Option<DeviceKeyWrap>,
}

pub fn validate_object_id(id: &str) -> Result<(), String> {
    if id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(())
    } else {
        Err("invalid object id".to_string())
    }
}

pub struct E2eeStore {
    conn: Mutex<Connection>,
}

fn is_base64_len(value: &str, expected_len: usize) -> bool {
    base64::engine::general_purpose::STANDARD
        .decode(value)
        .map(|b| b.len() == expected_len)
        .unwrap_or(false)
}

fn validate_recovery_wrap(w: &RecoveryKeyWrap) -> Result<(), String> {
    if w.version != 1 {
        return Err("unsupported recovery key wrap version".to_string());
    }
    if !is_base64_len(&w.salt, 16) {
        return Err("invalid recovery salt".to_string());
    }
    if !is_base64_len(&w.nonce, 12) {
        return Err("invalid recovery nonce".to_string());
    }
    if !is_base64_len(&w.ciphertext, 48) {
        return Err("invalid recovery ciphertext".to_string());
    }
    Ok(())
}

fn validate_device_wrap(w: &DeviceKeyWrap) -> Result<(), String> {
    if w.version != 1 {
        return Err("unsupported device key wrap version".to_string());
    }
    if !is_base64_len(&w.ephemeral_public, 32) {
        return Err("invalid device ephemeral key".to_string());
    }
    if !is_base64_len(&w.nonce, 12) {
        return Err("invalid device nonce".to_string());
    }
    if !is_base64_len(&w.ciphertext, 48) {
        return Err("invalid device ciphertext".to_string());
    }
    Ok(())
}

fn validate_public_key(key: &str) -> Result<(), String> {
    if !is_base64_len(key, 32) {
        return Err("invalid device public key".to_string());
    }
    Ok(())
}

impl E2eeStore {
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        let conn = Connection::open(path).context("open e2ee metadata db")?;
        conn.busy_timeout(std::time::Duration::from_secs(10))
            .context("configure e2ee metadata db timeout")?;
        conn.execute_batch(SCHEMA).context("initialize e2ee schema")?;
        let has_retired_at: i64 = conn
            .prepare("SELECT count(*) FROM pragma_table_info('e2ee_manifests') WHERE name = 'retired_at'")?
            .query_map([], |r| r.get(0))?
            .next()
            .transpose()?
            .unwrap_or(0);
        if has_retired_at == 0 {
            conn.execute_batch("ALTER TABLE e2ee_manifests ADD COLUMN retired_at INTEGER")?;
        }
        for column in ["backend", "ciphertext_sha256"] {
            let present: i64 = conn
                .prepare("SELECT count(*) FROM pragma_table_info('e2ee_objects') WHERE name = ?1")?
                .query_map([column], |r| r.get(0))?
                .next()
                .transpose()?
                .unwrap_or(0);
            if present == 0 {
                let statement = if column == "backend" {
                    "ALTER TABLE e2ee_objects ADD COLUMN backend TEXT NOT NULL DEFAULT 'local'"
                } else {
                    "ALTER TABLE e2ee_objects ADD COLUMN ciphertext_sha256 TEXT NOT NULL DEFAULT ''"
                };
                conn.execute_batch(statement)?;
            }
        }
        // Existing historical manifests have no retirement timestamp. Treat
        // them as retired now so they get the same grace period rather than
        // being deleted immediately on the first GC run.
        conn.execute(
            "UPDATE e2ee_manifests SET retired_at = ?1
             WHERE retired_at IS NULL AND NOT EXISTS (
                 SELECT 1 FROM e2ee_latest_manifests l
                 WHERE l.user_id = e2ee_manifests.user_id
                   AND l.manifest_id = e2ee_manifests.manifest_id
             )",
            params![now() as i64],
        )?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    pub fn account(&self, user_id: &str) -> Option<AccountE2ee> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT state, key_version, fingerprint, created_at, updated_at, activated_at
             FROM e2ee_accounts WHERE user_id = ?1",
            params![user_id],
            |r| {
                Ok(AccountE2ee {
                    state: r.get(0)?,
                    key_version: r.get(1)?,
                    fingerprint: r.get(2)?,
                    created_at: r.get(3)?,
                    updated_at: r.get(4)?,
                    activated_at: r.get(5)?,
                })
            },
        )
        .optional()
        .unwrap_or(None)
    }

    /// Replace the account's recovery wrapper after a trusted device
    /// generates and confirms a new recovery code. Only one wrapper is
    /// active; the old recovery code stops working immediately.
    pub fn replace_recovery_wrap(
        &self,
        user_id: &str,
        key_version: u32,
        wrap: &RecoveryKeyWrap,
    ) -> Result<(), String> {
        validate_recovery_wrap(wrap)?;
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction().map_err(|e| e.to_string())?;
        let account_version: Option<u32> = tx
            .query_row(
                "SELECT key_version FROM e2ee_accounts WHERE user_id = ?1",
                params![user_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        let Some(account_version) = account_version else {
            return Err("e2ee is not initialized".to_string());
        };
        if account_version != key_version {
            return Err("key version mismatch".to_string());
        }
        let ts = now();
        tx.execute(
            "UPDATE e2ee_recovery_wraps
             SET version = ?3, salt = ?4, nonce = ?5, ciphertext = ?6, created_at = ?7
             WHERE user_id = ?1 AND key_version = ?2",
            params![
                user_id,
                key_version,
                wrap.version,
                wrap.salt,
                wrap.nonce,
                wrap.ciphertext,
                ts
            ],
        )
        .map_err(|e| e.to_string())?;
        tx.execute(
            "UPDATE e2ee_accounts SET updated_at = ?2 WHERE user_id = ?1",
            params![user_id, ts],
        )
        .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn recovery_wrap(&self, user_id: &str, key_version: u32) -> Option<StoredRecoveryWrap> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT version, salt, nonce, ciphertext, created_at
             FROM e2ee_recovery_wraps WHERE user_id = ?1 AND key_version = ?2",
            params![user_id, key_version],
            |r| {
                Ok(StoredRecoveryWrap {
                    wrap: RecoveryKeyWrap {
                        version: r.get(0)?,
                        salt: r.get(1)?,
                        nonce: r.get(2)?,
                        ciphertext: r.get(3)?,
                    },
                    created_at: r.get(4)?,
                })
            },
        )
        .optional()
        .unwrap_or(None)
    }

    pub fn device_wrap(
        &self,
        user_id: &str,
        key_version: u32,
        device_id: &str,
    ) -> Option<StoredDeviceWrap> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT version, ephemeral_public, nonce, ciphertext, wrapped_at
             FROM e2ee_device_wraps
             WHERE user_id = ?1 AND key_version = ?2 AND device_id = ?3",
            params![user_id, key_version, device_id],
            |r| {
                Ok(StoredDeviceWrap {
                    wrap: DeviceKeyWrap {
                        version: r.get(0)?,
                        ephemeral_public: r.get(1)?,
                        nonce: r.get(2)?,
                        ciphertext: r.get(3)?,
                    },
                    wrapped_at: r.get(4)?,
                })
            },
        )
        .optional()
        .unwrap_or(None)
    }

    pub fn device_public_key(&self, user_id: &str, device_id: &str) -> Option<String> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT public_key FROM e2ee_devices WHERE user_id = ?1 AND device_id = ?2",
            params![user_id, device_id],
            |r| r.get(0),
        )
        .optional()
        .unwrap_or(None)
    }

    /// Install the first account key bundle. Only one device may create the
    /// account's initial root-key bundle; later devices must be approved by an
    /// online device or use the recovery code.
    pub fn bootstrap(
        &self,
        user_id: &str,
        device_id: &str,
        device_public_key: &str,
        key_version: u32,
        fingerprint: &str,
        recovery_wrap: &RecoveryKeyWrap,
        device_wrap: &DeviceKeyWrap,
    ) -> Result<AccountE2ee, String> {
        if key_version == 0 {
            return Err("key_version must be positive".to_string());
        }
        validate_public_key(device_public_key)?;
        validate_recovery_wrap(recovery_wrap)?;
        validate_device_wrap(device_wrap)?;
        if fingerprint.is_empty() || fingerprint.len() > 128 {
            return Err("invalid key fingerprint".to_string());
        }
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction().map_err(|e| e.to_string())?;
        let exists: Option<i64> = tx
            .query_row(
                "SELECT 1 FROM e2ee_accounts WHERE user_id = ?1",
                params![user_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        if exists.is_some() {
            return Err("e2ee already initialized".to_string());
        }
        let ts = now();
        tx.execute(
            "INSERT INTO e2ee_accounts
             (user_id, state, key_version, fingerprint, created_at, updated_at, activated_at)
             VALUES (?1, 'pending', ?2, ?3, ?4, ?4, NULL)",
            params![user_id, key_version, fingerprint, ts],
        )
        .map_err(|e| e.to_string())?;
        tx.execute(
            "INSERT INTO e2ee_recovery_wraps
             (user_id, key_version, version, salt, nonce, ciphertext, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                user_id,
                key_version,
                recovery_wrap.version,
                recovery_wrap.salt,
                recovery_wrap.nonce,
                recovery_wrap.ciphertext,
                ts
            ],
        )
        .map_err(|e| e.to_string())?;
        tx.execute(
            "INSERT INTO e2ee_device_wraps
             (user_id, key_version, device_id, version, ephemeral_public, nonce, ciphertext, wrapped_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                user_id,
                key_version,
                device_id,
                device_wrap.version,
                device_wrap.ephemeral_public,
                device_wrap.nonce,
                device_wrap.ciphertext,
                ts
            ],
        )
        .map_err(|e| e.to_string())?;
        tx.execute(
            "INSERT INTO e2ee_devices (user_id, device_id, public_key, created_at, revoked_at)
             VALUES (?1, ?2, ?3, ?4, NULL)
             ON CONFLICT(user_id, device_id) DO UPDATE SET public_key = excluded.public_key, revoked_at = NULL",
            params![user_id, device_id, device_public_key, ts],
        )
        .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok(AccountE2ee {
            state: "pending".to_string(),
            key_version,
            fingerprint: fingerprint.to_string(),
            created_at: ts,
            updated_at: ts,
            activated_at: None,
        })
    }

    /// Move an account from pending to active. The caller must have already
    /// committed the new encrypted data; this method deliberately does not
    /// verify payloads.
    pub fn activate(&self, user_id: &str) -> Result<(), String> {
        let conn = self.conn.lock().unwrap();
        let ts = now();
        let changed = conn
            .execute(
                "UPDATE e2ee_accounts
                 SET state = 'active', activated_at = ?2, updated_at = ?2
                 WHERE user_id = ?1 AND state = 'pending'",
                params![user_id, ts],
            )
            .map_err(|e| e.to_string())?;
        if changed == 1 {
            Ok(())
        } else {
            Err("e2ee account not pending".to_string())
        }
    }

    /// Create a new-device enrollment request. The new device's public key is
    /// only a request; an already-trusted device must approve it or the user
    /// must recover with the recovery code.
    pub fn begin_enroll(
        &self,
        user_id: &str,
        device_id: &str,
        device_public_key: &str,
        account: &AccountE2ee,
        ttl_seconds: u64,
    ) -> Result<EnrollRequest, String> {
        validate_public_key(device_public_key)?;
        let conn = self.conn.lock().unwrap();
        let ts = now();
        // A device with an existing wrap does not need enrollment.
        let existing: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM e2ee_device_wraps
                 WHERE user_id = ?1 AND key_version = ?2 AND device_id = ?3",
                params![user_id, account.key_version, device_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        if existing.is_some() {
            return Err("device already has a key wrap".to_string());
        }
        let request_id = Uuid::new_v4().to_string();
        let nonce = Uuid::new_v4().to_string();
        let expires_at = ts + ttl_seconds;
        conn.execute(
            "INSERT INTO e2ee_enroll_requests
             (id, user_id, device_id, device_public_key, nonce, status, created_at, expires_at)
             VALUES (?1, ?2, ?3, ?4, ?5, 'pending', ?6, ?7)",
            params![
                request_id,
                user_id,
                device_id,
                device_public_key,
                nonce,
                ts,
                expires_at
            ],
        )
        .map_err(|e| e.to_string())?;
        Ok(EnrollRequest {
            id: request_id,
            device_id: device_id.to_string(),
            device_public_key: device_public_key.to_string(),
            nonce,
            status: "pending".to_string(),
            created_at: ts,
            expires_at,
            approved_by_device_id: None,
            approved_at: None,
            wrap: None,
        })
    }

    fn read_enroll(
        conn: &Connection,
        request_id: &str,
    ) -> Result<Option<EnrollRequest>, String> {
        conn.query_row(
            "SELECT id, device_id, device_public_key, nonce, status, created_at,
                    expires_at, approved_by_device_id, approved_at,
                    wrap_version, ephemeral_public, wrap_nonce, wrap_ciphertext
             FROM e2ee_enroll_requests WHERE id = ?1",
            params![request_id],
            |r| {
                let wrap_version: Option<u8> = r.get(9)?;
                let wrap = if let Some(version) = wrap_version {
                    Some(DeviceKeyWrap {
                        version,
                        ephemeral_public: r.get(10)?,
                        nonce: r.get(11)?,
                        ciphertext: r.get(12)?,
                    })
                } else {
                    None
                };
                Ok(EnrollRequest {
                    id: r.get(0)?,
                    device_id: r.get(1)?,
                    device_public_key: r.get(2)?,
                    nonce: r.get(3)?,
                    status: r.get(4)?,
                    created_at: r.get(5)?,
                    expires_at: r.get(6)?,
                    approved_by_device_id: r.get(7)?,
                    approved_at: r.get(8)?,
                    wrap,
                })
            },
        )
        .optional()
        .map_err(|e| e.to_string())
    }

    pub fn devices(&self, user_id: &str) -> Vec<DeviceInfo> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = match conn.prepare(
            "SELECT d.device_id, d.public_key, d.revoked_at,
                    CASE WHEN w.device_id IS NULL THEN 0 ELSE 1 END
             FROM e2ee_devices d
             LEFT JOIN e2ee_device_wraps w
               ON w.user_id = d.user_id AND w.device_id = d.device_id
             WHERE d.user_id = ?1
             ORDER BY d.created_at ASC, d.device_id ASC",
        ) {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        stmt.query_map(params![user_id], |r| {
            Ok(DeviceInfo {
                device_id: r.get(0)?,
                public_key: r.get(1)?,
                revoked: r.get::<_, Option<i64>>(2)?.is_some(),
                has_wrap: r.get::<_, i64>(3)? != 0,
            })
        })
        .ok()
        .into_iter()
        .flatten()
        .filter_map(|r| r.ok())
        .collect()
    }

    pub fn object_meta(&self, user_id: &str, object_id: &str) -> Option<ObjectMeta> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT object_id, key_version, size, created_at, backend, ciphertext_sha256
             FROM e2ee_objects WHERE user_id = ?1 AND object_id = ?2",
            params![user_id, object_id],
            |r| {
                Ok(ObjectMeta {
                    object_id: r.get(0)?,
                    key_version: r.get(1)?,
                    size: r.get(2)?,
                    created_at: r.get(3)?,
                    backend: r.get(4)?,
                    ciphertext_sha256: r.get(5)?,
                })
            },
        )
        .optional()
        .unwrap_or(None)
    }

    pub fn object_used_bytes(&self, user_id: &str) -> u64 {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT COALESCE(SUM(size), 0) FROM e2ee_objects WHERE user_id = ?1",
            params![user_id],
            |r| r.get::<_, i64>(0),
        )
        .optional()
        .ok()
        .flatten()
        .unwrap_or(0)
        .max(0) as u64
    }

    pub fn manifest_used_bytes(&self, user_id: &str) -> u64 {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT COALESCE(SUM(size), 0) FROM e2ee_manifests WHERE user_id = ?1",
            params![user_id],
            |r| r.get::<_, i64>(0),
        )
        .optional()
        .ok()
        .flatten()
        .unwrap_or(0)
        .max(0) as u64
    }

    /// Record an already-written object. Returns Ok(false) when the same
    /// object id was already recorded; a conflicting size/key version is an
    /// error because object ids are content-addressed and immutable.
    pub fn record_object(
        &self,
        user_id: &str,
        object_id: &str,
        key_version: u32,
        size: u64,
        backend: &str,
        ciphertext_sha256: &str,
    ) -> Result<bool, String> {
        if backend.is_empty() || ciphertext_sha256.is_empty() {
            return Err("object backend and digest are required".to_string());
        }
        validate_object_id(object_id)?;
        if size == 0 {
            return Err("empty object".to_string());
        }
        let conn = self.conn.lock().unwrap();
        let existing: Option<(u32, u64)> = conn
            .query_row(
                "SELECT key_version, size FROM e2ee_objects
                 WHERE user_id = ?1 AND object_id = ?2",
                params![user_id, object_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        if let Some((existing_version, existing_size)) = existing {
            if existing_version == key_version && existing_size == size {
                return Ok(false);
            }
            return Err("object id already exists with different metadata".to_string());
        }
        conn.execute(
            "INSERT INTO e2ee_objects
             (user_id, object_id, key_version, size, created_at, backend, ciphertext_sha256)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                user_id,
                object_id,
                key_version,
                size as i64,
                now(),
                backend,
                ciphertext_sha256
            ],
        )
        .map_err(|e| e.to_string())?;
        Ok(true)
    }

    /// Update the durable storage location and ciphertext digest after an
    /// object has been copied and verified against another backend.
    pub fn mark_object_stored(
        &self,
        user_id: &str,
        object_id: &str,
        backend: &str,
        ciphertext_sha256: &str,
        size: u64,
    ) -> Result<(), String> {
        validate_object_id(object_id)?;
        if backend.is_empty() || ciphertext_sha256.is_empty() || size == 0 {
            return Err("invalid object storage metadata".to_string());
        }
        let conn = self.conn.lock().unwrap();
        let existing: Option<u64> = conn
            .query_row(
                "SELECT size FROM e2ee_objects WHERE user_id = ?1 AND object_id = ?2",
                params![user_id, object_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        let Some(existing_size) = existing else {
            return Err("object metadata not found".to_string());
        };
        if existing_size != size {
            return Err("object size does not match metadata".to_string());
        }
        conn.execute(
            "UPDATE e2ee_objects SET backend = ?1, ciphertext_sha256 = ?2
             WHERE user_id = ?3 AND object_id = ?4",
            params![backend, ciphertext_sha256, user_id, object_id],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn save_manifest(
        &self,
        user_id: &str,
        manifest_id: &str,
        key_version: u32,
        ciphertext: &str,
        size: u64,
        objects: &[String],
    ) -> Result<ManifestRecord, String> {
        self.save_manifest_inner(user_id, manifest_id, key_version, ciphertext, size, objects, None)
    }

    /// Save a manifest revision only if it was built on top of the current
    /// latest manifest. Used by blob-catalog updates, where two devices may
    /// publish concurrently and a last-writer-wins overwrite would drop blobs.
    pub fn save_manifest_cas(
        &self,
        user_id: &str,
        manifest_id: &str,
        key_version: u32,
        ciphertext: &str,
        size: u64,
        objects: &[String],
        base_manifest_id: &str,
    ) -> Result<ManifestRecord, String> {
        self.save_manifest_inner(
            user_id,
            manifest_id,
            key_version,
            ciphertext,
            size,
            objects,
            Some(base_manifest_id),
        )
    }

    fn save_manifest_inner(
        &self,
        user_id: &str,
        manifest_id: &str,
        key_version: u32,
        ciphertext: &str,
        size: u64,
        objects: &[String],
        base_manifest_id: Option<&str>,
    ) -> Result<ManifestRecord, String> {
        validate_object_id(manifest_id)?;
        if objects.is_empty() {
            return Err("manifest has no objects".to_string());
        }
        for object_id in objects {
            validate_object_id(object_id)?;
        }
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction().map_err(|e| e.to_string())?;
        for object_id in objects {
            let exists: Option<i64> = tx
                .query_row(
                    "SELECT 1 FROM e2ee_objects WHERE user_id = ?1 AND object_id = ?2",
                    params![user_id, object_id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| e.to_string())?;
            if exists.is_none() {
                return Err(format!("manifest references missing object {object_id}"));
            }
        }
        let ts = now();
        let previous_latest: Option<String> = tx
            .query_row(
                "SELECT manifest_id FROM e2ee_latest_manifests WHERE user_id = ?1",
                params![user_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        if let Some(base) = base_manifest_id {
            if previous_latest.as_deref() != Some(base) {
                return Err(format!(
                    "manifest base conflict: latest is {}",
                    previous_latest.as_deref().unwrap_or("none")
                ));
            }
        }
        if let Some(previous) = previous_latest.filter(|previous| previous != manifest_id) {
            tx.execute(
                "UPDATE e2ee_manifests SET retired_at = ?1
                 WHERE user_id = ?2 AND manifest_id = ?3 AND retired_at IS NULL",
                params![ts as i64, user_id, previous],
            )
            .map_err(|e| e.to_string())?;
        }
        tx.execute(
            "INSERT INTO e2ee_manifests
             (user_id, manifest_id, key_version, ciphertext, size, created_at, retired_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL)
             ON CONFLICT(user_id, manifest_id) DO UPDATE SET
                 key_version = excluded.key_version,
                 ciphertext = excluded.ciphertext,
                 size = excluded.size,
                 created_at = excluded.created_at,
                 retired_at = NULL",
            params![user_id, manifest_id, key_version, ciphertext, size as i64, ts],
        )
        .map_err(|e| e.to_string())?;
        tx.execute(
            "DELETE FROM e2ee_manifest_refs WHERE user_id = ?1 AND manifest_id = ?2",
            params![user_id, manifest_id],
        )
        .map_err(|e| e.to_string())?;
        for object_id in objects {
            tx.execute(
                "INSERT OR IGNORE INTO e2ee_manifest_refs (user_id, manifest_id, object_id)
                 VALUES (?1, ?2, ?3)",
                params![user_id, manifest_id, object_id],
            )
            .map_err(|e| e.to_string())?;
        }
        tx.execute(
            "INSERT INTO e2ee_latest_manifests (user_id, manifest_id, updated_at)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(user_id) DO UPDATE SET
                 manifest_id = excluded.manifest_id,
                 updated_at = excluded.updated_at",
            params![user_id, manifest_id, ts],
        )
        .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok(ManifestRecord {
            manifest_id: manifest_id.to_string(),
            key_version,
            ciphertext: ciphertext.to_string(),
            size,
            created_at: ts,
            objects: objects.to_vec(),
        })
    }

    pub fn objects(&self, user_id: &str) -> Vec<ObjectMeta> {
        let conn = self.conn.lock().unwrap();
        let Ok(mut stmt) = conn.prepare(
            "SELECT object_id, key_version, size, created_at, backend, ciphertext_sha256
             FROM e2ee_objects WHERE user_id = ?1 ORDER BY created_at ASC, object_id ASC",
        ) else {
            return Vec::new();
        };
        stmt.query_map(params![user_id], |r| {
            Ok(ObjectMeta {
                object_id: r.get(0)?,
                key_version: r.get(1)?,
                size: r.get(2)?,
                created_at: r.get(3)?,
                backend: r.get(4)?,
                ciphertext_sha256: r.get(5)?,
            })
        })
        .map(|rows| rows.filter_map(|r| r.ok()).collect())
        .unwrap_or_default()
    }

    pub fn manifests(&self, user_id: &str) -> Vec<ManifestGcInfo> {
        let conn = self.conn.lock().unwrap();
        let Ok(mut stmt) = conn.prepare(
            "SELECT manifest_id, retired_at
             FROM e2ee_manifests WHERE user_id = ?1 ORDER BY created_at ASC, manifest_id ASC",
        ) else {
            return Vec::new();
        };
        stmt.query_map(params![user_id], |r| {
            Ok(ManifestGcInfo {
                manifest_id: r.get(0)?,
                retired_at: r.get(1)?,
            })
        })
        .map(|rows| rows.filter_map(|r| r.ok()).collect())
        .unwrap_or_default()
    }

    /// Object ids referenced by a set of retained manifests. The caller holds
    /// the GC decision; this method only reads the current reference table.
    pub fn manifest_object_ids(&self, user_id: &str, manifest_id: &str) -> Vec<String> {
        let conn = self.conn.lock().unwrap();
        let Ok(mut stmt) = conn.prepare(
            "SELECT object_id FROM e2ee_manifest_refs
             WHERE user_id = ?1 AND manifest_id = ?2",
        ) else {
            return Vec::new();
        };
        stmt.query_map(params![user_id, manifest_id], |r| r.get::<_, String>(0))
            .map(|rows| rows.filter_map(|r| r.ok()).collect())
            .unwrap_or_default()
    }

    /// Remove a retired manifest and its object references. The latest
    /// manifest is never removable through this method.
    pub fn delete_manifest(&self, user_id: &str, manifest_id: &str) -> Result<bool, String> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction().map_err(|e| e.to_string())?;
        let is_latest: bool = tx
            .query_row(
                "SELECT 1 FROM e2ee_latest_manifests
                 WHERE user_id = ?1 AND manifest_id = ?2",
                params![user_id, manifest_id],
                |_| Ok(true),
            )
            .optional()
            .map_err(|e| e.to_string())?
            .unwrap_or(false);
        if is_latest {
            return Err("cannot delete the latest manifest".to_string());
        }
        tx.execute(
            "DELETE FROM e2ee_manifest_refs WHERE user_id = ?1 AND manifest_id = ?2",
            params![user_id, manifest_id],
        )
        .map_err(|e| e.to_string())?;
        let deleted = tx
            .execute(
                "DELETE FROM e2ee_manifests WHERE user_id = ?1 AND manifest_id = ?2",
                params![user_id, manifest_id],
            )
            .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok(deleted > 0)
    }

    pub fn delete_object_metadata(&self, user_id: &str, object_id: &str) -> bool {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "DELETE FROM e2ee_objects WHERE user_id = ?1 AND object_id = ?2",
            params![user_id, object_id],
        )
        .map(|deleted| deleted > 0)
        .unwrap_or(false)
    }

    fn read_rotation(
        conn: &Connection,
        user_id: &str,
        rotation_id: &str,
    ) -> Result<Option<RotationSession>, String> {
        let row = conn
            .query_row(
                "SELECT id, user_id, from_key_version, to_key_version,
                        initiator_device_id, mode, status, fingerprint,
                        device_public_key, recovery_wrap, device_wrap,
                        manifest_id, created_at, expires_at, committed_at
                 FROM e2ee_rotation_sessions
                 WHERE user_id = ?1 AND id = ?2",
                params![user_id, rotation_id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, u32>(2)?,
                        r.get::<_, u32>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, String>(5)?,
                        r.get::<_, String>(6)?,
                        r.get::<_, String>(7)?,
                        r.get::<_, String>(8)?,
                        r.get::<_, String>(9)?,
                        r.get::<_, String>(10)?,
                        r.get::<_, Option<String>>(11)?,
                        r.get::<_, u64>(12)?,
                        r.get::<_, u64>(13)?,
                        r.get::<_, Option<u64>>(14)?,
                    ))
                },
            )
            .optional()
            .map_err(|e| e.to_string())?;
        let Some((
            id,
            user_id,
            from_key_version,
            to_key_version,
            initiator_device_id,
            mode,
            status,
            fingerprint,
            device_public_key,
            recovery_wrap,
            device_wrap,
            manifest_id,
            created_at,
            expires_at,
            committed_at,
        )) = row
        else {
            return Ok(None);
        };
        let recovery_wrap: RecoveryKeyWrap =
            serde_json::from_str(&recovery_wrap).map_err(|e| e.to_string())?;
        let device_wrap: DeviceKeyWrap =
            serde_json::from_str(&device_wrap).map_err(|e| e.to_string())?;
        Ok(Some(RotationSession {
            id,
            user_id,
            from_key_version,
            to_key_version,
            initiator_device_id,
            mode,
            status,
            fingerprint,
            device_public_key,
            recovery_wrap,
            device_wrap,
            manifest_id,
            created_at,
            expires_at,
            committed_at,
        }))
    }

    fn read_rotation_targets(
        conn: &Connection,
        user_id: &str,
        rotation_id: &str,
    ) -> Result<Vec<RotationTarget>, String> {
        let mut stmt = conn
            .prepare(
                "SELECT device_id, public_key, device_wrap FROM e2ee_rotation_wraps
                 WHERE user_id = ?1 AND rotation_id = ?2 ORDER BY device_id ASC",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(params![user_id, rotation_id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
            })
            .map_err(|e| e.to_string())?;
        let mut targets = Vec::new();
        for row in rows {
            let (device_id, public_key, wrap) = row.map_err(|e| e.to_string())?;
            let device_wrap: DeviceKeyWrap =
                serde_json::from_str(&wrap).map_err(|e| e.to_string())?;
            targets.push(RotationTarget {
                device_id,
                public_key,
                device_wrap,
            });
        }
        Ok(targets)
    }

    fn read_preflight_view(
        conn: &Connection,
        user_id: &str,
        preflight_id: &str,
        device_id: &str,
    ) -> Result<Option<RotationPreflightView>, String> {
        let row: Option<(String, String, i64, i64, Option<i64>, i64)> = conn
            .query_row(
                "SELECT initiator_device_id, id, target_count, ready_count, sealed_at, expires_at
                 FROM (
                     SELECT p.initiator_device_id, p.id,
                            (SELECT COUNT(*) FROM e2ee_rotation_preflight_targets t
                              WHERE t.preflight_id = p.id) AS target_count,
                            (SELECT COUNT(*) FROM e2ee_rotation_preflight_targets t
                              WHERE t.preflight_id = p.id AND t.ready_at IS NOT NULL) AS ready_count,
                            p.sealed_at, p.expires_at, p.aborted_at
                     FROM e2ee_rotation_preflights p
                     WHERE p.user_id = ?1 AND p.id = ?2
                 )
                 WHERE aborted_at IS NULL",
                params![user_id, preflight_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        let Some((initiator_device_id, id, target_count, ready_count, sealed_at, expires_at)) = row
        else {
            return Ok(None);
        };
        let target: Option<(Option<i64>,)> = conn
            .query_row(
                "SELECT ready_at FROM e2ee_rotation_preflight_targets
                 WHERE preflight_id = ?1 AND device_id = ?2",
                params![preflight_id, device_id],
                |r| Ok((r.get(0)?,)),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        let now_ts = now();
        let status = if expires_at <= now_ts as i64 {
            "expired"
        } else if sealed_at.is_some() {
            "sealed"
        } else {
            "collecting"
        };
        Ok(Some(RotationPreflightView {
            id,
            status: status.to_string(),
            target_count: target_count.max(0) as u32,
            ready_count: ready_count.max(0) as u32,
            expires_at: expires_at.max(0) as u64,
            initiator_device_id,
            is_target: target.is_some(),
            ready: target.and_then(|value| value.0).is_some(),
        }))
    }

    fn active_preflight_id(&self, user_id: &str) -> Option<String> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT id FROM e2ee_rotation_preflights
             WHERE user_id = ?1 AND aborted_at IS NULL AND expires_at > ?2
             ORDER BY created_at DESC LIMIT 1",
            params![user_id, now() as i64],
            |r| r.get(0),
        )
        .optional()
        .ok()
        .flatten()
    }

    pub fn begin_preflight(
        &self,
        user_id: &str,
        initiator_device_id: &str,
        ttl_seconds: u64,
    ) -> Result<RotationPreflightView, String> {
        let mut conn = self.conn.lock().unwrap();
        let ts = now();
        let existing: Option<(String, String)> = conn
            .query_row(
                "SELECT id, initiator_device_id FROM e2ee_rotation_preflights
                 WHERE user_id = ?1 AND aborted_at IS NULL AND expires_at > ?2
                 ORDER BY created_at DESC LIMIT 1",
                params![user_id, ts],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        if let Some((existing_id, existing_initiator)) = existing {
            if existing_initiator != initiator_device_id {
                return Err("another device is preparing a rotation".to_string());
            }
            // The same device may retry after a crash or timeout. Replace its
            // own stale preflight rather than leaving a sealed barrier behind.
            conn.execute(
                "UPDATE e2ee_rotation_preflights SET aborted_at = ?1
                 WHERE user_id = ?2 AND id = ?3",
                params![ts, user_id, existing_id],
            )
            .map_err(|e| e.to_string())?;
        }
        let active_rotation: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM e2ee_rotation_sessions
                 WHERE user_id = ?1 AND status = 'staging' AND expires_at > ?2 LIMIT 1",
                params![user_id, ts],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        if active_rotation.is_some() {
            return Err("rotation already in progress".to_string());
        }
        let account: Option<u32> = conn
            .query_row(
                "SELECT key_version FROM e2ee_accounts WHERE user_id = ?1 AND state = 'active'",
                params![user_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        let Some(key_version) = account else {
            return Err("only active E2EE accounts can rotate".to_string());
        };
        let targets: Vec<String> = {
            let mut stmt = conn
                .prepare(
                    "SELECT d.device_id FROM e2ee_devices d
                     JOIN e2ee_device_wraps w
                       ON w.user_id = d.user_id AND w.device_id = d.device_id
                      AND w.key_version = ?2
                     WHERE d.user_id = ?1 AND d.revoked_at IS NULL",
                )
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map(params![user_id, key_version], |r| r.get::<_, String>(0))
                .map_err(|e| e.to_string())?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| e.to_string())?;
            rows
        };
        if targets.is_empty() {
            return Err("no approved devices for rotation".to_string());
        }
        let id = Uuid::new_v4().to_string();
        let tx = conn.transaction().map_err(|e| e.to_string())?;
        tx.execute(
            "INSERT INTO e2ee_rotation_preflights
             (id, user_id, initiator_device_id, created_at, expires_at, sealed_at, aborted_at)
             VALUES (?1, ?2, ?3, ?4, ?5, NULL, NULL)",
            params![id, user_id, initiator_device_id, ts, ts + ttl_seconds],
        )
        .map_err(|e| e.to_string())?;
        for target in &targets {
            tx.execute(
                "INSERT INTO e2ee_rotation_preflight_targets
                 (preflight_id, user_id, device_id, ready_at)
                 VALUES (?1, ?2, ?3, ?4)",
                params![
                    id,
                    user_id,
                    target,
                    if target == initiator_device_id { Some(ts) } else { None }
                ],
            )
            .map_err(|e| e.to_string())?;
        }
        // The initiator contributes its own local state to the upcoming
        // snapshot, so its flush step is complete by starting the preflight.
        let ready: u32 = tx
            .query_row(
                "SELECT COUNT(*) FROM e2ee_rotation_preflight_targets
                 WHERE preflight_id = ?1 AND ready_at IS NOT NULL",
                params![id],
                |r| r.get(0),
            )
            .map_err(|e| e.to_string())?;
        let target_count = targets.len() as u32;
        if ready == target_count {
            tx.execute(
                "UPDATE e2ee_rotation_preflights SET sealed_at = ?1 WHERE id = ?2",
                params![ts, id],
            )
            .map_err(|e| e.to_string())?;
        }
        tx.commit().map_err(|e| e.to_string())?;
        Self::read_preflight_view(&conn, user_id, &id, initiator_device_id)?
            .ok_or_else(|| "rotation preflight missing".to_string())
    }

    pub fn active_preflight_view(
        &self,
        user_id: &str,
        device_id: &str,
    ) -> Option<RotationPreflightView> {
        let id = self.active_preflight_id(user_id)?;
        let conn = self.conn.lock().unwrap();
        Self::read_preflight_view(&conn, user_id, &id, device_id)
            .ok()
            .flatten()
    }

    pub fn preflight_view(
        &self,
        user_id: &str,
        preflight_id: &str,
        device_id: &str,
    ) -> Option<RotationPreflightView> {
        let conn = self.conn.lock().unwrap();
        Self::read_preflight_view(&conn, user_id, preflight_id, device_id)
            .ok()
            .flatten()
    }

    pub fn mark_preflight_ready(
        &self,
        user_id: &str,
        preflight_id: &str,
        device_id: &str,
    ) -> Result<RotationPreflightView, String> {
        let mut conn = self.conn.lock().unwrap();
        let ts = now();
        let (expires_at, aborted_at): (i64, Option<i64>) = conn
            .query_row(
                "SELECT expires_at, aborted_at FROM e2ee_rotation_preflights
                 WHERE user_id = ?1 AND id = ?2",
                params![user_id, preflight_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "rotation preflight not found".to_string())?;
        if aborted_at.is_some() || expires_at <= ts as i64 {
            return Err("rotation preflight is no longer active".to_string());
        }
        let is_target: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM e2ee_rotation_preflight_targets
                 WHERE preflight_id = ?1 AND device_id = ?2",
                params![preflight_id, device_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        if is_target.is_none() {
            return Err("device is not part of this rotation preflight".to_string());
        }
        let tx = conn.transaction().map_err(|e| e.to_string())?;
        tx.execute(
            "UPDATE e2ee_rotation_preflight_targets SET ready_at = COALESCE(ready_at, ?1)
             WHERE preflight_id = ?2 AND device_id = ?3",
            params![ts, preflight_id, device_id],
        )
        .map_err(|e| e.to_string())?;
        let (target_count, ready_count): (i64, i64) = tx
            .query_row(
                "SELECT
                    (SELECT COUNT(*) FROM e2ee_rotation_preflight_targets WHERE preflight_id = ?1),
                    (SELECT COUNT(*) FROM e2ee_rotation_preflight_targets
                      WHERE preflight_id = ?1 AND ready_at IS NOT NULL)",
                params![preflight_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(|e| e.to_string())?;
        if ready_count >= target_count {
            tx.execute(
                "UPDATE e2ee_rotation_preflights
                 SET sealed_at = COALESCE(sealed_at, ?1) WHERE id = ?2",
                params![ts, preflight_id],
            )
            .map_err(|e| e.to_string())?;
        }
        tx.commit().map_err(|e| e.to_string())?;
        Self::read_preflight_view(&conn, user_id, preflight_id, device_id)?
            .ok_or_else(|| "rotation preflight missing".to_string())
    }

    pub fn abort_preflight(
        &self,
        user_id: &str,
        preflight_id: &str,
        initiator_device_id: &str,
    ) -> Result<(), String> {
        let conn = self.conn.lock().unwrap();
        let changed = conn
            .execute(
                "UPDATE e2ee_rotation_preflights SET aborted_at = ?1
                 WHERE user_id = ?2 AND id = ?3 AND initiator_device_id = ?4
                   AND aborted_at IS NULL",
                params![now(), user_id, preflight_id, initiator_device_id],
            )
            .map_err(|e| e.to_string())?;
        if changed == 0 {
            return Err("rotation preflight is not active for this initiator".to_string());
        }
        Ok(())
    }

    pub fn sealed_preflight(&self, user_id: &str) -> Option<String> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT id FROM e2ee_rotation_preflights
             WHERE user_id = ?1 AND sealed_at IS NOT NULL AND aborted_at IS NULL
               AND expires_at > ?2
             ORDER BY created_at DESC LIMIT 1",
            params![user_id, now() as i64],
            |r| r.get(0),
        )
        .optional()
        .ok()
        .flatten()
    }

    pub fn roster(&self, user_id: &str) -> Option<StoredRoster> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT key_version, ciphertext, updated_at FROM e2ee_rosters WHERE user_id = ?1",
            params![user_id],
            |r| {
                Ok(StoredRoster {
                    key_version: r.get(0)?,
                    ciphertext: r.get(1)?,
                    updated_at: r.get(2)?,
                })
            },
        )
        .optional()
        .unwrap_or(None)
    }

    pub fn save_roster(
        &self,
        user_id: &str,
        key_version: u32,
        ciphertext: &str,
    ) -> Result<StoredRoster, String> {
        if ciphertext.is_empty() || ciphertext.len() > 2 * 1024 * 1024 {
            return Err("invalid roster ciphertext".to_string());
        }
        let ts = now();
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO e2ee_rosters (user_id, key_version, ciphertext, updated_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(user_id) DO UPDATE SET
                 key_version = excluded.key_version,
                 ciphertext = excluded.ciphertext,
                 updated_at = excluded.updated_at",
            params![user_id, key_version, ciphertext, ts],
        )
        .map_err(|e| e.to_string())?;
        Ok(StoredRoster {
            key_version,
            ciphertext: ciphertext.to_string(),
            updated_at: ts,
        })
    }

    pub fn rotation(&self, user_id: &str, rotation_id: &str) -> Option<RotationSession> {
        let conn = self.conn.lock().unwrap();
        Self::read_rotation(&conn, user_id, rotation_id)
            .ok()
            .flatten()
    }

    pub fn active_rotation(&self, user_id: &str) -> Option<RotationSession> {
        let conn = self.conn.lock().unwrap();
        let row: Option<String> = conn
            .query_row(
                "SELECT id FROM e2ee_rotation_sessions
                 WHERE user_id = ?1 AND status = 'staging' AND expires_at > ?2
                 ORDER BY created_at DESC LIMIT 1",
                params![user_id, now()],
                |r| r.get(0),
            )
            .optional()
            .ok()
            .flatten();
        row.and_then(|id| Self::read_rotation(&conn, user_id, &id).ok().flatten())
    }

    pub fn begin_rotation(
        &self,
        user_id: &str,
        device_id: &str,
        mode: &str,
        fingerprint: &str,
        recovery_wrap: &RecoveryKeyWrap,
        targets: &[RotationTarget],
        ttl_seconds: u64,
    ) -> Result<RotationSession, String> {
        if mode != "current_device_only" && mode != "all_devices" {
            return Err("unsupported rotation mode".to_string());
        }
        if fingerprint.is_empty() || fingerprint.len() > 128 {
            return Err("invalid key fingerprint".to_string());
        }
        validate_recovery_wrap(recovery_wrap)?;
        if targets.is_empty() || targets.len() > 4096 {
            return Err("rotation targets are invalid".to_string());
        }
        let mut seen = std::collections::HashSet::new();
        for target in targets {
            if target.device_id.is_empty() || !seen.insert(target.device_id.clone()) {
                return Err("duplicate or empty rotation device".to_string());
            }
            validate_public_key(&target.public_key)?;
            validate_device_wrap(&target.device_wrap)?;
        }
        if mode == "current_device_only"
            && (targets.len() != 1 || targets[0].device_id != device_id)
        {
            return Err("current-device rotation must target only the initiating device".to_string());
        }
        if !targets.iter().any(|target| target.device_id == device_id) {
            return Err("rotation must include the initiating device".to_string());
        }
        let mut conn = self.conn.lock().unwrap();
        let ts = now();
        let account: Option<(String, u32)> = conn
            .query_row(
                "SELECT state, key_version FROM e2ee_accounts WHERE user_id = ?1",
                params![user_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        let Some((state, from_key_version)) = account else {
            return Err("e2ee is not initialized".to_string());
        };
        if state != "active" {
            return Err("only active E2EE accounts can rotate".to_string());
        }
        // Collect the devices currently approved for this key version. The
        // all-devices mode must cover exactly this set; the current-device
        // mode intentionally revokes the rest.
        let active_devices: Vec<(String, String)> = {
            let mut stmt = conn
                .prepare(
                    "SELECT d.device_id, d.public_key
                     FROM e2ee_devices d
                     JOIN e2ee_device_wraps w
                       ON w.user_id = d.user_id AND w.device_id = d.device_id
                      AND w.key_version = ?2
                     WHERE d.user_id = ?1 AND d.revoked_at IS NULL",
                )
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map(params![user_id, from_key_version], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })
                .map_err(|e| e.to_string())?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| e.to_string())?;
            rows
        };
        if mode == "all_devices" {
            let target_ids: std::collections::HashSet<&str> =
                targets.iter().map(|target| target.device_id.as_str()).collect();
            if target_ids.len() != active_devices.len()
                || !active_devices
                    .iter()
                    .all(|(id, _)| target_ids.contains(id.as_str()))
            {
                return Err("all-devices rotation must include every active device".to_string());
            }
            for (active_id, active_public_key) in &active_devices {
                if active_id == device_id {
                    // The initiating device may rotate its own device key.
                    continue;
                }
                let target = targets
                    .iter()
                    .find(|target| &target.device_id == active_id)
                    .ok_or_else(|| "rotation target missing".to_string())?;
                if &target.public_key != active_public_key {
                    return Err(format!(
                        "rotation public key does not match device {active_id}"
                    ));
                }
            }
        }
        conn.execute(
            "UPDATE e2ee_rotation_sessions SET status = 'aborted'
             WHERE user_id = ?1 AND status = 'staging' AND expires_at <= ?2",
            params![user_id, ts],
        )
        .map_err(|e| e.to_string())?;
        let existing: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM e2ee_rotation_sessions
                 WHERE user_id = ?1 AND status = 'staging' AND expires_at > ?2
                 LIMIT 1",
                params![user_id, ts],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        if existing.is_some() {
            return Err("rotation already in progress".to_string());
        }
        let initiating = targets
            .iter()
            .find(|target| target.device_id == device_id)
            .ok_or_else(|| "initiating device missing".to_string())?;
        let id = Uuid::new_v4().to_string();
        let to_key_version = from_key_version
            .checked_add(1)
            .ok_or_else(|| "key version overflow".to_string())?;
        let tx = conn.transaction().map_err(|e| e.to_string())?;
        tx.execute(
            "INSERT INTO e2ee_rotation_sessions
             (id, user_id, from_key_version, to_key_version, initiator_device_id,
              mode, status, fingerprint, device_public_key, recovery_wrap, device_wrap,
              created_at, expires_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'staging', ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                id,
                user_id,
                from_key_version,
                to_key_version,
                device_id,
                mode,
                fingerprint,
                initiating.public_key,
                serde_json::to_string(recovery_wrap).map_err(|e| e.to_string())?,
                serde_json::to_string(&initiating.device_wrap).map_err(|e| e.to_string())?,
                ts,
                ts + ttl_seconds,
            ],
        )
        .map_err(|e| e.to_string())?;
        for target in targets {
            tx.execute(
                "INSERT INTO e2ee_rotation_wraps
                 (rotation_id, user_id, device_id, public_key, device_wrap)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    id,
                    user_id,
                    target.device_id,
                    target.public_key,
                    serde_json::to_string(&target.device_wrap).map_err(|e| e.to_string())?,
                ],
            )
            .map_err(|e| e.to_string())?;
        }
        // A sealed preflight barrier is replaced by the rotation staging
        // barrier. Abort it only after the rotation session exists, so a
        // failed begin cannot leave writes unblocked with a sealed preflight.
        tx.execute(
            "UPDATE e2ee_rotation_preflights SET aborted_at = ?1
             WHERE user_id = ?2 AND aborted_at IS NULL",
            params![ts, user_id],
        )
        .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
        Self::read_rotation(&conn, user_id, &id)?
            .ok_or_else(|| "rotation session missing".to_string())
    }

    pub fn abort_rotation(
        &self,
        user_id: &str,
        rotation_id: &str,
        device_id: &str,
    ) -> Result<(), String> {
        let conn = self.conn.lock().unwrap();
        let session = Self::read_rotation(&conn, user_id, rotation_id)?
            .ok_or_else(|| "rotation not found".to_string())?;
        if session.initiator_device_id != device_id {
            return Err("rotation belongs to another device".to_string());
        }
        if session.status != "staging" {
            return Err("rotation is not in staging".to_string());
        }
        conn.execute(
            "UPDATE e2ee_rotation_sessions SET status = 'aborted'
             WHERE user_id = ?1 AND id = ?2",
            params![user_id, rotation_id],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn save_staged_manifest(
        &self,
        user_id: &str,
        manifest_id: &str,
        key_version: u32,
        ciphertext: &str,
        size: u64,
        objects: &[String],
    ) -> Result<ManifestRecord, String> {
        validate_object_id(manifest_id)?;
        if objects.is_empty() {
            return Err("manifest has no objects".to_string());
        }
        for object_id in objects {
            validate_object_id(object_id)?;
        }
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction().map_err(|e| e.to_string())?;
        for object_id in objects {
            let exists: Option<i64> = tx
                .query_row(
                    "SELECT 1 FROM e2ee_objects WHERE user_id = ?1 AND object_id = ?2",
                    params![user_id, object_id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| e.to_string())?;
            if exists.is_none() {
                return Err(format!("manifest references missing object {object_id}"));
            }
        }
        let ts = now();
        tx.execute(
            "INSERT INTO e2ee_manifests
             (user_id, manifest_id, key_version, ciphertext, size, created_at, retired_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)
             ON CONFLICT(user_id, manifest_id) DO UPDATE SET
                 key_version = excluded.key_version,
                 ciphertext = excluded.ciphertext,
                 size = excluded.size,
                 created_at = excluded.created_at,
                 retired_at = excluded.retired_at",
            params![user_id, manifest_id, key_version, ciphertext, size as i64, ts],
        )
        .map_err(|e| e.to_string())?;
        tx.execute(
            "DELETE FROM e2ee_manifest_refs WHERE user_id = ?1 AND manifest_id = ?2",
            params![user_id, manifest_id],
        )
        .map_err(|e| e.to_string())?;
        for object_id in objects {
            tx.execute(
                "INSERT OR IGNORE INTO e2ee_manifest_refs (user_id, manifest_id, object_id)
                 VALUES (?1, ?2, ?3)",
                params![user_id, manifest_id, object_id],
            )
            .map_err(|e| e.to_string())?;
        }
        tx.commit().map_err(|e| e.to_string())?;
        Ok(ManifestRecord {
            manifest_id: manifest_id.to_string(),
            key_version,
            ciphertext: ciphertext.to_string(),
            size,
            created_at: ts,
            objects: objects.to_vec(),
        })
    }

    pub fn commit_rotation(
        &self,
        user_id: &str,
        rotation_id: &str,
        device_id: &str,
        manifest_id: &str,
    ) -> Result<AccountE2ee, String> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction().map_err(|e| e.to_string())?;
        let session = Self::read_rotation(&tx, user_id, rotation_id)?
            .ok_or_else(|| "rotation not found".to_string())?;
        if session.initiator_device_id != device_id {
            return Err("rotation belongs to another device".to_string());
        }
        if session.status == "committed" && session.manifest_id.as_deref() == Some(manifest_id) {
            let account = tx
                .query_row(
                    "SELECT state, key_version, fingerprint, created_at, updated_at, activated_at
                     FROM e2ee_accounts WHERE user_id = ?1",
                    params![user_id],
                    |r| {
                        Ok(AccountE2ee {
                            state: r.get(0)?,
                            key_version: r.get(1)?,
                            fingerprint: r.get(2)?,
                            created_at: r.get(3)?,
                            updated_at: r.get(4)?,
                            activated_at: r.get(5)?,
                        })
                    },
                )
                .map_err(|e| e.to_string())?;
            tx.commit().map_err(|e| e.to_string())?;
            return Ok(account);
        }
        if session.status != "staging" {
            return Err("rotation is not in staging".to_string());
        }
        let ts = now();
        if session.expires_at <= ts {
            return Err("rotation expired".to_string());
        }
        let account: Option<(String, u32, u64, Option<u64>)> = tx
            .query_row(
                "SELECT state, key_version, created_at, activated_at
                 FROM e2ee_accounts WHERE user_id = ?1",
                params![user_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        let Some((state, key_version, created_at, activated_at)) = account else {
            return Err("e2ee is not initialized".to_string());
        };
        if state != "active" || key_version != session.from_key_version {
            return Err("account state changed during rotation".to_string());
        }
        let manifest_key_version: Option<u32> = tx
            .query_row(
                "SELECT key_version FROM e2ee_manifests WHERE user_id = ?1 AND manifest_id = ?2",
                params![user_id, manifest_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        if manifest_key_version != Some(session.to_key_version) {
            return Err("staged manifest missing or wrong key version".to_string());
        }
        let previous_latest: Option<String> = tx
            .query_row(
                "SELECT manifest_id FROM e2ee_latest_manifests WHERE user_id = ?1",
                params![user_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        if let Some(previous) = previous_latest.filter(|previous| previous != manifest_id) {
            tx.execute(
                "UPDATE e2ee_manifests SET retired_at = ?1
                 WHERE user_id = ?2 AND manifest_id = ?3 AND retired_at IS NULL",
                params![ts as i64, user_id, previous],
            )
            .map_err(|e| e.to_string())?;
        }
        tx.execute(
            "UPDATE e2ee_manifests SET retired_at = NULL
             WHERE user_id = ?1 AND manifest_id = ?2",
            params![user_id, manifest_id],
        )
        .map_err(|e| e.to_string())?;
        tx.execute(
            "INSERT INTO e2ee_latest_manifests (user_id, manifest_id, updated_at)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(user_id) DO UPDATE SET
                 manifest_id = excluded.manifest_id,
                 updated_at = excluded.updated_at",
            params![user_id, manifest_id, ts],
        )
        .map_err(|e| e.to_string())?;
        tx.execute(
            "DELETE FROM e2ee_recovery_wraps WHERE user_id = ?1",
            params![user_id],
        )
        .map_err(|e| e.to_string())?;
        tx.execute(
            "INSERT INTO e2ee_recovery_wraps
             (user_id, key_version, version, salt, nonce, ciphertext, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                user_id,
                session.to_key_version,
                session.recovery_wrap.version,
                session.recovery_wrap.salt,
                session.recovery_wrap.nonce,
                session.recovery_wrap.ciphertext,
                ts,
            ],
        )
        .map_err(|e| e.to_string())?;
        tx.execute(
            "DELETE FROM e2ee_device_wraps WHERE user_id = ?1",
            params![user_id],
        )
        .map_err(|e| e.to_string())?;
        let targets = Self::read_rotation_targets(&tx, user_id, rotation_id)?;
        let targets = if targets.is_empty() {
            vec![RotationTarget {
                device_id: device_id.to_string(),
                public_key: session.device_public_key.clone(),
                device_wrap: session.device_wrap.clone(),
            }]
        } else {
            targets
        };
        for target in targets {
            tx.execute(
                "INSERT INTO e2ee_device_wraps
                 (user_id, key_version, device_id, version, ephemeral_public, nonce, ciphertext, wrapped_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    user_id,
                    session.to_key_version,
                    target.device_id,
                    target.device_wrap.version,
                    target.device_wrap.ephemeral_public,
                    target.device_wrap.nonce,
                    target.device_wrap.ciphertext,
                    ts,
                ],
            )
            .map_err(|e| e.to_string())?;
            tx.execute(
                "INSERT INTO e2ee_devices (user_id, device_id, public_key, created_at, revoked_at)
                 VALUES (?1, ?2, ?3, ?4, NULL)
                 ON CONFLICT(user_id, device_id) DO UPDATE SET
                     public_key = excluded.public_key,
                     revoked_at = NULL",
                params![user_id, target.device_id, target.public_key, ts],
            )
            .map_err(|e| e.to_string())?;
        }
        tx.execute(
            "UPDATE e2ee_accounts
             SET state = 'active', key_version = ?2, fingerprint = ?3, updated_at = ?4
             WHERE user_id = ?1",
            params![
                user_id,
                session.to_key_version,
                session.fingerprint,
                ts
            ],
        )
        .map_err(|e| e.to_string())?;
        tx.execute(
            "UPDATE e2ee_rotation_sessions
             SET status = 'committed', manifest_id = ?3, committed_at = ?4
             WHERE user_id = ?1 AND id = ?2",
            params![user_id, rotation_id, manifest_id, ts],
        )
        .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok(AccountE2ee {
            state: "active".to_string(),
            key_version: session.to_key_version,
            fingerprint: session.fingerprint,
            created_at,
            updated_at: ts,
            activated_at,
        })
    }

    pub fn latest_manifest_id(&self, user_id: &str) -> Option<String> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT manifest_id FROM e2ee_latest_manifests WHERE user_id = ?1",
            params![user_id],
            |r| r.get(0),
        )
        .optional()
        .ok()
        .flatten()
    }

    pub fn latest_manifest(&self, user_id: &str) -> Option<ManifestRecord> {
        let manifest_id = self.latest_manifest_id(user_id)?;
        self.manifest(user_id, &manifest_id)
    }

    pub fn manifest(&self, user_id: &str, manifest_id: &str) -> Option<ManifestRecord> {
        let conn = self.conn.lock().unwrap();
        let record: Option<(String, u32, String, u64, u64)> = conn
            .query_row(
                "SELECT manifest_id, key_version, ciphertext, size, created_at
                 FROM e2ee_manifests WHERE user_id = ?1 AND manifest_id = ?2",
                params![user_id, manifest_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()
            .unwrap_or(None);
        let (manifest_id, key_version, ciphertext, size, created_at) = record?;
        let mut stmt = conn
            .prepare(
                "SELECT object_id FROM e2ee_manifest_refs
                 WHERE user_id = ?1 AND manifest_id = ?2 ORDER BY object_id ASC",
            )
            .ok()?;
        let objects = stmt
            .query_map(params![user_id, manifest_id], |r| r.get::<_, String>(0))
            .ok()?
            .filter_map(|r| r.ok())
            .collect::<Vec<_>>();
        Some(ManifestRecord {
            manifest_id,
            key_version,
            ciphertext,
            size,
            created_at,
            objects,
        })
    }

    pub fn pending_enrollments(&self, user_id: &str) -> Vec<EnrollRequest> {
        let conn = self.conn.lock().unwrap();
        let ts = now();
        let mut stmt = match conn.prepare(
            "SELECT id FROM e2ee_enroll_requests
             WHERE user_id = ?1 AND status = 'pending' AND expires_at > ?2
             ORDER BY created_at ASC",
        ) {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        let ids: Vec<String> = stmt
            .query_map(params![user_id, ts], |r| r.get(0))
            .ok()
            .into_iter()
            .flatten()
            .filter_map(|r| r.ok())
            .collect();
        ids.into_iter()
            .filter_map(|id| Self::read_enroll(&conn, &id).ok().flatten())
            .collect()
    }

    pub fn enroll_status(&self, user_id: &str, request_id: &str) -> Option<EnrollRequest> {
        let conn = self.conn.lock().unwrap();
        let owner: Option<String> = conn
            .query_row(
                "SELECT user_id FROM e2ee_enroll_requests WHERE id = ?1",
                params![request_id],
                |r| r.get(0),
            )
            .optional()
            .ok()
            .flatten();
        if owner.as_deref() != Some(user_id) {
            return None;
        }
        let req = Self::read_enroll(&conn, request_id).ok().flatten()?;
        if req.status == "pending" && req.expires_at <= now() {
            return None;
        }
        Some(req)
    }

    /// Approve an enrollment request and store the device wrap supplied by an
    /// already-trusted device. The relay does not verify the wrap contents; a
    /// wrong/malicious server cannot forge one without the account root key.
    pub fn approve_enroll(
        &self,
        user_id: &str,
        request_id: &str,
        approving_device_id: &str,
        wrap: &DeviceKeyWrap,
    ) -> Result<DeviceKeyWrap, String> {
        validate_device_wrap(wrap)?;
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction().map_err(|e| e.to_string())?;
        let req: Option<(String, String, String, u64)> = tx
            .query_row(
                "SELECT device_id, device_public_key, status, expires_at
                 FROM e2ee_enroll_requests WHERE id = ?1 AND user_id = ?2",
                params![request_id, user_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        let Some((device_id, public_key, status, expires_at)) = req else {
            return Err("enrollment request not found".to_string());
        };
        if status != "pending" {
            return Err("enrollment request is not pending".to_string());
        }
        if expires_at <= now() {
            return Err("enrollment request expired".to_string());
        }
        if validate_public_key(&public_key).is_err() {
            return Err("invalid new device public key".to_string());
        }
        let account = tx
            .query_row(
                "SELECT key_version FROM e2ee_accounts WHERE user_id = ?1",
                params![user_id],
                |r| r.get::<_, u32>(0),
            )
            .optional()
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "e2ee is not initialized".to_string())?;
        let ts = now();
        tx.execute(
            "UPDATE e2ee_enroll_requests
             SET status = 'approved', approved_by_device_id = ?2, approved_at = ?3,
                 wrap_version = ?4, ephemeral_public = ?5, wrap_nonce = ?6, wrap_ciphertext = ?7
             WHERE id = ?1",
            params![
                request_id,
                approving_device_id,
                ts,
                wrap.version,
                wrap.ephemeral_public,
                wrap.nonce,
                wrap.ciphertext
            ],
        )
        .map_err(|e| e.to_string())?;
        tx.execute(
            "INSERT INTO e2ee_device_wraps
             (user_id, key_version, device_id, version, ephemeral_public, nonce, ciphertext, wrapped_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(user_id, key_version, device_id) DO UPDATE SET
                 version = excluded.version,
                 ephemeral_public = excluded.ephemeral_public,
                 nonce = excluded.nonce,
                 ciphertext = excluded.ciphertext,
                 wrapped_at = excluded.wrapped_at",
            params![
                user_id,
                account,
                device_id,
                wrap.version,
                wrap.ephemeral_public,
                wrap.nonce,
                wrap.ciphertext,
                ts
            ],
        )
        .map_err(|e| e.to_string())?;
        tx.execute(
            "INSERT INTO e2ee_devices (user_id, device_id, public_key, created_at, revoked_at)
             VALUES (?1, ?2, ?3, ?4, NULL)
             ON CONFLICT(user_id, device_id) DO UPDATE SET public_key = excluded.public_key, revoked_at = NULL",
            params![user_id, device_id, public_key, ts],
        )
        .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok(wrap.clone())
    }

    /// Install a device wrap after the client proved possession of the
    /// recovery secret locally. The relay cannot (and must not) verify the
    /// recovery phrase itself; a random wrap cannot decrypt the account data.
    pub fn recover_device(
        &self,
        user_id: &str,
        device_id: &str,
        device_public_key: &str,
        wrap: &DeviceKeyWrap,
    ) -> Result<(), String> {
        validate_public_key(device_public_key)?;
        validate_device_wrap(wrap)?;
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction().map_err(|e| e.to_string())?;
        let key_version: Option<u32> = tx
            .query_row(
                "SELECT key_version FROM e2ee_accounts WHERE user_id = ?1",
                params![user_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        let Some(key_version) = key_version else {
            return Err("e2ee is not initialized".to_string());
        };
        let ts = now();
        tx.execute(
            "INSERT INTO e2ee_device_wraps
             (user_id, key_version, device_id, version, ephemeral_public, nonce, ciphertext, wrapped_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(user_id, key_version, device_id) DO UPDATE SET
                 version = excluded.version,
                 ephemeral_public = excluded.ephemeral_public,
                 nonce = excluded.nonce,
                 ciphertext = excluded.ciphertext,
                 wrapped_at = excluded.wrapped_at",
            params![
                user_id,
                key_version,
                device_id,
                wrap.version,
                wrap.ephemeral_public,
                wrap.nonce,
                wrap.ciphertext,
                ts
            ],
        )
        .map_err(|e| e.to_string())?;
        tx.execute(
            "INSERT INTO e2ee_devices (user_id, device_id, public_key, created_at, revoked_at)
             VALUES (?1, ?2, ?3, ?4, NULL)
             ON CONFLICT(user_id, device_id) DO UPDATE SET public_key = excluded.public_key, revoked_at = NULL",
            params![user_id, device_id, device_public_key, ts],
        )
        .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Revoke a device's E2EE authorization. The caller is also deleting the
    /// device record, so its token can no longer authenticate. Any pending
    /// enrollment for it is rejected and all wrapped copies of the root key
    /// for that device are removed.
    pub fn revoke_device(&self, user_id: &str, device_id: &str) -> Result<(), String> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction().map_err(|e| e.to_string())?;
        let ts = now();
        tx.execute(
            "DELETE FROM e2ee_device_wraps WHERE user_id = ?1 AND device_id = ?2",
            params![user_id, device_id],
        )
        .map_err(|e| e.to_string())?;
        tx.execute(
            "UPDATE e2ee_devices SET revoked_at = ?3
             WHERE user_id = ?1 AND device_id = ?2",
            params![user_id, device_id, ts],
        )
        .map_err(|e| e.to_string())?;
        tx.execute(
            "UPDATE e2ee_enroll_requests SET status = 'rejected'
             WHERE user_id = ?1 AND device_id = ?2 AND status = 'pending'",
            params![user_id, device_id],
        )
        .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn reject_enroll(&self, user_id: &str, request_id: &str) -> Result<(), String> {
        let conn = self.conn.lock().unwrap();
        let changed = conn
            .execute(
                "UPDATE e2ee_enroll_requests SET status = 'rejected'
                 WHERE id = ?1 AND user_id = ?2 AND status = 'pending'",
                params![request_id, user_id],
            )
            .map_err(|e| e.to_string())?;
        if changed == 1 {
            Ok(())
        } else {
            Err("pending enrollment request not found".to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wraps() -> (RecoveryKeyWrap, DeviceKeyWrap) {
        let b64 = |len: usize| {
            base64::engine::general_purpose::STANDARD.encode(vec![7u8; len])
        };
        (
            RecoveryKeyWrap {
                version: 1,
                salt: b64(16),
                nonce: b64(12),
                ciphertext: b64(48),
            },
            DeviceKeyWrap {
                version: 1,
                ephemeral_public: b64(32),
                nonce: b64(12),
                ciphertext: b64(48),
            },
        )
    }

    #[test]
    fn bootstrap_and_account_lookup() {
        let store = E2eeStore::open(Path::new(":memory:")).unwrap();
        let (recovery, device) = wraps();
        let public_key = base64::engine::general_purpose::STANDARD.encode([9u8; 32]);
        let account = store
            .bootstrap("acct", "dev-a", &public_key, 1, "fingerprint", &recovery, &device)
            .unwrap();
        assert_eq!(account.state, "pending");
        assert_eq!(store.account("acct").unwrap().key_version, 1);
        assert!(store.recovery_wrap("acct", 1).is_some());
        assert!(store.device_wrap("acct", 1, "dev-a").is_some());
        assert!(store
            .bootstrap("acct", "dev-b", &public_key, 1, "fingerprint", &recovery, &device)
            .is_err());
    }

    #[test]
    fn manifest_cas_rejects_stale_base() {
        let store = E2eeStore::open(Path::new(":memory:")).unwrap();
        let object_id = "11".repeat(32);
        store
            .record_object("acct", &object_id, 1, 12, "local", "digest")
            .unwrap();
        let objects = vec![object_id];
        let m1 = "21".repeat(32);
        let m2 = "22".repeat(32);
        let m3 = "23".repeat(32);
        store
            .save_manifest("acct", &m1, 1, "cipher-one", 10, &objects)
            .unwrap();
        store
            .save_manifest_cas("acct", &m2, 1, "cipher-two", 10, &objects, &m1)
            .unwrap();
        assert_eq!(store.latest_manifest_id("acct").as_deref(), Some(m2.as_str()));
        let stale = store.save_manifest_cas("acct", &m3, 1, "cipher-three", 10, &objects, &m1);
        assert!(stale.is_err());
        assert_eq!(store.latest_manifest_id("acct").as_deref(), Some(m2.as_str()));
    }

    #[test]
    fn recovery_wrap_can_be_rotated() {
        let store = E2eeStore::open(Path::new(":memory:")).unwrap();
        let (mut recovery, device_wrap) = wraps();
        let public_key = base64::engine::general_purpose::STANDARD.encode([9u8; 32]);
        store
            .bootstrap("acct", "dev-a", &public_key, 1, "fp", &recovery, &device_wrap)
            .unwrap();
        recovery.ciphertext = base64::engine::general_purpose::STANDARD.encode([3u8; 48]);
        store.replace_recovery_wrap("acct", 1, &recovery).unwrap();
        let stored = store.recovery_wrap("acct", 1).unwrap();
        assert_eq!(stored.wrap.ciphertext, recovery.ciphertext);
    }

    #[test]
    fn device_revoke_removes_wrap_and_marks_revoked() {
        let store = E2eeStore::open(Path::new(":memory:")).unwrap();
        let (recovery, device_wrap) = wraps();
        let public_key = base64::engine::general_purpose::STANDARD.encode([9u8; 32]);
        store
            .bootstrap("acct", "dev-a", &public_key, 1, "fp", &recovery, &device_wrap)
            .unwrap();
        store.revoke_device("acct", "dev-a").unwrap();
        assert!(store.device_wrap("acct", 1, "dev-a").is_none());
        let devices = store.devices("acct");
        assert_eq!(devices.len(), 1);
        assert!(devices[0].revoked);
        assert!(!devices[0].has_wrap);
    }

    #[test]
    fn recovery_installs_device_wrap() {
        let store = E2eeStore::open(Path::new(":memory:")).unwrap();
        let (recovery, device_wrap) = wraps();
        let public_key = base64::engine::general_purpose::STANDARD.encode([9u8; 32]);
        store
            .bootstrap("acct", "dev-a", &public_key, 1, "fp", &recovery, &device_wrap)
            .unwrap();
        let new_public = base64::engine::general_purpose::STANDARD.encode([8u8; 32]);
        store
            .recover_device("acct", "dev-b", &new_public, &device_wrap)
            .unwrap();
        assert!(store.device_wrap("acct", 1, "dev-b").is_some());
        assert!(store.device_public_key("acct", "dev-b").is_some());
    }

    #[test]
    fn enrollment_requires_pending_request_and_stores_wrap() {
        let store = E2eeStore::open(Path::new(":memory:")).unwrap();
        let (recovery, device) = wraps();
        let public_key = base64::engine::general_purpose::STANDARD.encode([9u8; 32]);
        let account = store
            .bootstrap("acct", "dev-a", &public_key, 1, "fp", &recovery, &device)
            .unwrap();
        let new_public = base64::engine::general_purpose::STANDARD.encode([8u8; 32]);
        let req = store
            .begin_enroll("acct", "dev-b", &new_public, &account, 60)
            .unwrap();
        assert_eq!(store.pending_enrollments("acct").len(), 1);
        assert!(store.device_wrap("acct", 1, "dev-b").is_none());
        let approved = store.approve_enroll("acct", &req.id, "dev-a", &device).unwrap();
        assert_eq!(approved.ciphertext, device.ciphertext);
        assert!(store.device_wrap("acct", 1, "dev-b").is_some());
        assert!(store.pending_enrollments("acct").is_empty());
        assert!(store.enroll_status("acct", &req.id).is_some());
    }
}
