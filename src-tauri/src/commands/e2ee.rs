//! Client-side E2EE key lifecycle commands.
//!
//! The account root key is generated here and is never sent to the relay in
//! the clear. Only wrapped copies travel over the wire. The local device key
//! protects the account root key on this device while it is not in memory.

use crate::commands::api_error::{ApiError, ApiErrorKind};
use crate::core::secret_store::{self, SecretKind};
use crate::core::settings_service;
use crate::sync::e2ee;
use crate::AppState;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use tauri::State;

pub const E2EE_STATE_SETTING: &str = "account.e2ee.state";
const E2EE_USER_ID_SETTING: &str = "account.e2ee.user_id";
const E2EE_KEY_VERSION_SETTING: &str = "account.e2ee.key_version";
const E2EE_FINGERPRINT_SETTING: &str = "account.e2ee.fingerprint";
const E2EE_DEVICE_SECRET_SETTING: &str = "account.e2ee.device_secret";
const E2EE_DEVICE_PUBLIC_SETTING: &str = "account.e2ee.device_public";
const E2EE_DEVICE_WRAP_SETTING: &str = "account.e2ee.device_wrap";
const E2EE_SNAPSHOT_READY_SETTING: &str = "account.e2ee.snapshot_ready";
const E2EE_RECOVERY_UPDATED_SETTING: &str = "account.e2ee.recovery_updated_at";
const E2EE_PENDING_RECOVERY_SETTING: &str = "account.e2ee.pending_recovery_code";
const E2EE_PENDING_RECOVERY_WRAP_SETTING: &str = "account.e2ee.pending_recovery_wrap";
const E2EE_ROTATION_ID_SETTING: &str = "account.e2ee.rotation_id";
const E2EE_ROTATION_KEY_VERSION_SETTING: &str = "account.e2ee.rotation_key_version";
const E2EE_ROTATION_FINGERPRINT_SETTING: &str = "account.e2ee.rotation_fingerprint";
const E2EE_ROTATION_DEVICE_SECRET_SETTING: &str = "account.e2ee.rotation_device_secret";
const E2EE_ROTATION_DEVICE_PUBLIC_SETTING: &str = "account.e2ee.rotation_device_public";
const E2EE_ROTATION_DEVICE_WRAP_SETTING: &str = "account.e2ee.rotation_device_wrap";
const E2EE_ROTATION_MANIFEST_SETTING: &str = "account.e2ee.rotation_manifest";
const E2EE_ROTATION_TARGETS_SETTING: &str = "account.e2ee.rotation_targets";
const E2EE_ROTATION_MODE_SETTING: &str = "account.e2ee.rotation_mode";
/// Fixed authenticated domain id for the encrypted device roster. The
/// server stores this ciphertext opaquely; it cannot substitute device keys.
const E2EE_ROSTER_OBJECT_ID: &str = "5706de279fe858f4315578556bb29487e05e4c681a2afcf3c78d9d4b000a1a3d";

/// Product policy for this client line: legacy server-key sync is retired.
/// A server that still reports `none` therefore appears to this client as
/// `required`; the user must bootstrap E2EE before sync can start.
pub fn client_requires_e2ee() -> bool {
    true
}

/// Map the server's legacy state for display/gating in this client. This is
/// intentionally a client policy, separate from the relay's global cutover
/// flag, so upgraded clients stop using the legacy sync path immediately while
/// older clients are still being blocked by the server rollout switch.
pub fn effective_client_e2ee_state(server_state: &str) -> String {
    if client_requires_e2ee() && (server_state.is_empty() || server_state == "none") {
        "required".to_string()
    } else {
        server_state.to_string()
    }
}

fn crypto_error(detail: impl Into<String>) -> ApiError {
    ApiError::new(ApiErrorKind::Unknown, "端到端加密操作失败").with_detail(detail.into())
}

async fn clear_pending_recovery_code(db: &sqlx::SqlitePool) {
    if let Ok(Some(raw)) = get_setting(db, E2EE_PENDING_RECOVERY_SETTING).await {
        secret_store::delete_reference(&raw);
    }
    let _ = set_setting(db, E2EE_PENDING_RECOVERY_SETTING, "").await;
}

async fn clear_rotation_state(db: &sqlx::SqlitePool) {
    clear_pending_recovery_code(db).await;
    if let Ok(Some(raw)) = get_setting(db, E2EE_ROTATION_DEVICE_SECRET_SETTING).await {
        secret_store::delete_reference(&raw);
    }
    for key in [
        E2EE_ROTATION_ID_SETTING,
        E2EE_ROTATION_KEY_VERSION_SETTING,
        E2EE_ROTATION_FINGERPRINT_SETTING,
        E2EE_ROTATION_DEVICE_SECRET_SETTING,
        E2EE_ROTATION_DEVICE_PUBLIC_SETTING,
        E2EE_ROTATION_DEVICE_WRAP_SETTING,
        E2EE_ROTATION_MANIFEST_SETTING,
        E2EE_ROTATION_TARGETS_SETTING,
        E2EE_ROTATION_MODE_SETTING,
    ] {
        let _ = set_setting(db, key, "").await;
    }
    let _ = set_setting(db, E2EE_PENDING_RECOVERY_WRAP_SETTING, "").await;
}

pub async fn rotation_in_progress(db: &sqlx::SqlitePool) -> bool {
    get_setting(db, E2EE_ROTATION_ID_SETTING)
        .await
        .ok()
        .flatten()
        .is_some_and(|value| !value.is_empty())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RosterDevice {
    device_id: String,
    public_key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DeviceRoster {
    version: u32,
    key_version: u32,
    devices: Vec<RosterDevice>,
}

#[derive(Debug, Deserialize)]
struct ServerRoster {
    key_version: u32,
    ciphertext: String,
}

fn validate_roster_device(device: &RosterDevice) -> Result<(), ApiError> {
    if device.device_id.is_empty() || device.device_id.len() > 256 {
        return Err(crypto_error("设备名册中的设备 ID 无效"));
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(device.public_key.as_bytes())
        .map_err(|_| crypto_error("设备名册中的公钥格式错误"))?;
    if bytes.len() != 32 {
        return Err(crypto_error("设备名册中的公钥长度错误"));
    }
    Ok(())
}

fn validate_roster(roster: &DeviceRoster, key_version: u32) -> Result<(), ApiError> {
    if roster.version != 1 || roster.key_version != key_version {
        return Err(crypto_error("设备名册版本不匹配"));
    }
    let mut seen = std::collections::HashSet::new();
    for device in &roster.devices {
        validate_roster_device(device)?;
        if !seen.insert(device.device_id.clone()) {
            return Err(crypto_error("设备名册包含重复设备"));
        }
    }
    Ok(())
}

async fn fetch_server_roster(
    db: &sqlx::SqlitePool,
) -> Result<Option<ServerRoster>, ApiError> {
    let value = api_json(db, reqwest::Method::GET, "api/e2ee/roster", None).await?;
    if value.is_null() {
        return Ok(None);
    }
    serde_json::from_value(value)
        .map(Some)
        .map_err(|e| crypto_error(format!("解析设备名册失败: {e}")))
}

async fn load_device_roster(
    db: &sqlx::SqlitePool,
    root: &e2ee::AccountRootKey,
    key_version: u32,
) -> Result<Option<DeviceRoster>, ApiError> {
    let Some(stored) = fetch_server_roster(db).await? else {
        return Ok(None);
    };
    if stored.key_version != key_version {
        return Err(crypto_error("设备名册密钥版本与当前版本不一致"));
    }
    let ciphertext = base64::engine::general_purpose::STANDARD
        .decode(stored.ciphertext.as_bytes())
        .map_err(|_| crypto_error("设备名册密文格式错误"))?;
    let plaintext = e2ee::decrypt_object(
        root,
        key_version,
        E2EE_ROSTER_OBJECT_ID,
        &ciphertext,
    )
    .map_err(crypto_error)?;
    let roster: DeviceRoster =
        serde_json::from_slice(&plaintext).map_err(|_| crypto_error("设备名册数据损坏"))?;
    validate_roster(&roster, key_version)?;
    Ok(Some(roster))
}

async fn save_device_roster(
    db: &sqlx::SqlitePool,
    root: &e2ee::AccountRootKey,
    key_version: u32,
    devices: Vec<RosterDevice>,
) -> Result<(), ApiError> {
    let roster = DeviceRoster {
        version: 1,
        key_version,
        devices,
    };
    validate_roster(&roster, key_version)?;
    let plaintext = serde_json::to_vec(&roster)
        .map_err(|e| crypto_error(format!("序列化设备名册失败: {e}")))?;
    let sealed = e2ee::encrypt_object(root, key_version, E2EE_ROSTER_OBJECT_ID, &plaintext)
        .map_err(crypto_error)?;
    let ciphertext = base64::engine::general_purpose::STANDARD.encode(sealed);
    let _ = api_json(
        db,
        reqwest::Method::PUT,
        "api/e2ee/roster",
        Some(json!({
            "key_version": key_version,
            "ciphertext": ciphertext,
        })),
    )
    .await?;
    Ok(())
}

async fn roster_device_current(db: &sqlx::SqlitePool) -> Result<RosterDevice, ApiError> {
    Ok(RosterDevice {
        device_id: crate::sync::onboarding::ensure_device_id(db)
            .await
            .map_err(|e| crypto_error(e.to_string()))?,
        public_key: local_device_public(db).await?,
    })
}

async fn roster_add_device(
    db: &sqlx::SqlitePool,
    root: &e2ee::AccountRootKey,
    key_version: u32,
    device: RosterDevice,
) -> Result<(), ApiError> {
    let mut devices = match load_device_roster(db, root, key_version).await? {
        Some(roster) => roster.devices,
        None => vec![roster_device_current(db).await?],
    };
    if let Some(existing) = devices
        .iter_mut()
        .find(|existing| existing.device_id == device.device_id)
    {
        existing.public_key = device.public_key;
    } else {
        devices.push(device);
    }
    save_device_roster(db, root, key_version, devices).await
}

async fn roster_replace_with_current(
    db: &sqlx::SqlitePool,
    root: &e2ee::AccountRootKey,
    key_version: u32,
) -> Result<(), ApiError> {
    save_device_roster(db, root, key_version, vec![roster_device_current(db).await?]).await
}

async fn roster_replace_with_targets(
    db: &sqlx::SqlitePool,
    root: &e2ee::AccountRootKey,
    key_version: u32,
    targets: &[RosterDevice],
) -> Result<(), ApiError> {
    let devices = if targets.is_empty() {
        vec![roster_device_current(db).await?]
    } else {
        targets.to_vec()
    };
    save_device_roster(db, root, key_version, devices).await
}

async fn start_rotation_preflight(db: &sqlx::SqlitePool) -> Result<ServerRotationPreflight, ApiError> {
    let value = api_json(
        db,
        reqwest::Method::POST,
        "api/e2ee/rotation/preflight",
        None,
    )
    .await?;
    serde_json::from_value(value)
        .map_err(|e| crypto_error(format!("解析轮换预检响应失败: {e}")))
}

async fn wait_for_rotation_preflight_sealed(
    db: &sqlx::SqlitePool,
    preflight_id: &str,
) -> Result<ServerRotationPreflight, ApiError> {
    for _ in 0..60 {
        let value = api_json(
            db,
            reqwest::Method::GET,
            &format!("api/e2ee/rotation/preflight/{preflight_id}"),
            None,
        )
        .await?;
        if value.is_null() {
            return Err(crypto_error("轮换预检已结束或已失效"));
        }
        let view: ServerRotationPreflight = serde_json::from_value(value)
            .map_err(|e| crypto_error(format!("解析轮换预检状态失败: {e}")))?;
        match view.status.as_str() {
            "sealed" => return Ok(view),
            "aborted" | "expired" => return Err(crypto_error("轮换预检已失效")),
            _ => {}
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
    Err(crypto_error("等待其他设备完成同步超时，请确认所有设备在线并重试"))
}

async fn abort_rotation_preflight(db: &sqlx::SqlitePool, preflight_id: &str) {
    let _ = api_json(
        db,
        reqwest::Method::POST,
        &format!("api/e2ee/rotation/preflight/{preflight_id}/abort"),
        None,
    )
    .await;
}

/// Background helper used by the auto-sync proxy. It marks this device ready
/// for an active R2 preflight once all local changes have been exported and
/// acknowledged into the account mailbox.
pub async fn e2ee_preflight_ready_if_needed(
    db: &sqlx::SqlitePool,
) -> Result<Option<String>, ApiError> {
    let value = api_json(
        db,
        reqwest::Method::GET,
        "api/e2ee/rotation/preflight",
        None,
    )
    .await?;
    if value.is_null() {
        return Ok(None);
    }
    let view: ServerRotationPreflight = serde_json::from_value(value)
        .map_err(|e| crypto_error(format!("解析轮换预检状态失败: {e}")))?;
    if view.status != "collecting" || !view.is_target || view.ready {
        return Ok(Some(view.status));
    }
    let pending_outbox: i64 = sqlx::query_scalar("SELECT count(*) FROM sync_outbox")
        .fetch_one(db)
        .await
        .unwrap_or(1);
    if pending_outbox > 0 {
        return Ok(Some(view.status));
    }
    let cursor = settings_service::get_device_setting(
        db,
        &crate::sync::engine::sent_cursor_key("account"),
    )
    .await
    .ok()
    .flatten()
    .and_then(|value| value.parse::<i64>().ok())
    .unwrap_or(0);
    let local_changes = crate::sync::crdt::export_own_changes_since(db, cursor)
        .await
        .map_err(|e| crypto_error(format!("检查本地待同步改动失败: {e}")))?;
    if !local_changes.changes.is_empty() {
        return Ok(Some(view.status));
    }
    let value = api_json(
        db,
        reqwest::Method::POST,
        &format!("api/e2ee/rotation/preflight/{}/ready", view.id),
        None,
    )
    .await?;
    let ready: ServerRotationPreflight = serde_json::from_value(value)
        .map_err(|e| crypto_error(format!("解析轮换预检就绪响应失败: {e}")))?;
    Ok(Some(ready.status))
}

async fn current_user_id(db: &sqlx::SqlitePool) -> Result<String, ApiError> {
    settings_service::get_device_setting(db, crate::commands::account::ACCOUNT_USER_ID_KEY)
        .await
        .map_err(|e| crypto_error(e))?
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ApiError::new(ApiErrorKind::Auth, "登录已过期，请重新登录"))
}

async fn relay_url(db: &sqlx::SqlitePool) -> Result<String, ApiError> {
    settings_service::get_device_setting(db, crate::commands::account::ACCOUNT_RELAY_URL_KEY)
        .await
        .map_err(crypto_error)?
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ApiError::new(ApiErrorKind::Config, "缺少同步服务器地址"))
}

async fn api_json(
    db: &sqlx::SqlitePool,
    method: reqwest::Method,
    path: &str,
    body: Option<serde_json::Value>,
) -> Result<serde_json::Value, ApiError> {
    let relay = relay_url(db).await?;
    let (_, text) = crate::commands::account::auth_request(db, &relay, method, path, body).await?;
    serde_json::from_str(&text)
        .map_err(|e| ApiError::new(ApiErrorKind::Unknown, "解析云端响应失败").with_detail(e.to_string()))
}

#[derive(Debug, Deserialize)]
struct ServerE2eeStatus {
    state: String,
    key_version: Option<u32>,
    fingerprint: Option<String>,
    #[serde(default)]
    has_device_wrap: bool,
}

#[derive(Debug, Deserialize)]
struct ServerAccount {
    state: String,
    key_version: u32,
    fingerprint: String,
}

#[derive(Debug, Deserialize)]
struct ServerDevice {
    device_id: String,
    public_key: String,
    has_wrap: bool,
    revoked: bool,
}

#[derive(Debug, Deserialize)]
struct ServerKeyBundle {
    account: ServerAccount,
    recovery_wrap: e2ee::RecoveryKeyWrap,
    device_wrap: Option<e2ee::DeviceKeyWrap>,
    devices: Vec<ServerDevice>,
}

#[derive(Debug, Deserialize, Clone)]
struct ServerRotationPreflight {
    id: String,
    status: String,
    target_count: u32,
    #[serde(default)]
    is_target: bool,
    #[serde(default)]
    ready: bool,
}

#[derive(Debug, Deserialize)]
struct ServerEnrollRequest {
    id: String,
    device_id: String,
    device_public_key: String,
    nonce: String,
    status: String,
    created_at: u64,
    expires_at: u64,
    wrap: Option<e2ee::DeviceKeyWrap>,
}

async fn fetch_status(db: &sqlx::SqlitePool) -> Result<ServerE2eeStatus, ApiError> {
    let v = api_json(db, reqwest::Method::GET, "api/e2ee/status", None).await?;
    serde_json::from_value(v)
        .map_err(|e| ApiError::new(ApiErrorKind::Unknown, "解析 E2EE 状态失败").with_detail(e.to_string()))
}

async fn fetch_key_bundle(db: &sqlx::SqlitePool) -> Result<ServerKeyBundle, ApiError> {
    let v = api_json(db, reqwest::Method::GET, "api/e2ee/key-bundle", None).await?;
    serde_json::from_value(v)
        .map_err(|e| ApiError::new(ApiErrorKind::Unknown, "解析 E2EE 密钥包失败").with_detail(e.to_string()))
}

async fn set_setting(db: &sqlx::SqlitePool, key: &str, value: &str) -> Result<(), ApiError> {
    settings_service::set_device_setting(db, key, value)
        .await
        .map_err(crypto_error)
}

async fn get_setting(db: &sqlx::SqlitePool, key: &str) -> Result<Option<String>, ApiError> {
    settings_service::get_device_setting(db, key)
        .await
        .map_err(crypto_error)
}

pub async fn local_e2ee_state(db: &sqlx::SqlitePool) -> String {
    get_setting(db, E2EE_STATE_SETTING)
        .await
        .ok()
        .flatten()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "none".to_string())
}

/// Remove queued legacy mailbox work and legacy peer/account progress when an
/// account migrates to E2EE. The initial E2EE snapshot contains the current
/// local state, so these old encrypted rows can no longer be useful; keeping
/// them would leak legacy ciphertext into the new data plane and could make
/// peers skip the new history on reconnect.
pub(crate) async fn clear_legacy_sync_transport_state(db: &sqlx::SqlitePool) {
    let outbox = sqlx::query("DELETE FROM sync_outbox")
        .execute(db)
        .await
        .map(|r| r.rows_affected())
        .unwrap_or(0);
    let progress = sqlx::query(
        "DELETE FROM device_settings
         WHERE key LIKE 'sync.cursor.sent.%'
            OR key LIKE 'sync.cursor.applied.account.%'
            OR key LIKE 'sync.snapshot.sent.%'
            OR key IN ('sync.snapshot.db_version', 'sync.snapshot.at')",
    )
    .execute(db)
    .await
    .map(|r| r.rows_affected())
    .unwrap_or(0);
    tracing::info!(
        outbox_rows = outbox,
        progress_rows = progress,
        "cleared legacy sync transport state for E2EE"
    );
}

pub async fn clear_local_e2ee_secrets(db: &sqlx::SqlitePool) {
    // Keychain entries are not part of the settings table. Delete them before
    // clearing the markers that identify them.
    let owner = get_setting(db, E2EE_USER_ID_SETTING).await.ok().flatten();
    for key in [
        E2EE_DEVICE_SECRET_SETTING,
        E2EE_PENDING_RECOVERY_SETTING,
        E2EE_ROTATION_DEVICE_SECRET_SETTING,
    ] {
        if let Ok(Some(raw)) = get_setting(db, key).await {
            secret_store::delete_reference(&raw);
        }
    }
    if let Some(owner) = owner.filter(|owner| !owner.is_empty()) {
        secret_store::delete_owner(&owner);
    }
    for key in [
        E2EE_DEVICE_SECRET_SETTING,
        E2EE_DEVICE_PUBLIC_SETTING,
        E2EE_DEVICE_WRAP_SETTING,
        E2EE_KEY_VERSION_SETTING,
        E2EE_FINGERPRINT_SETTING,
        E2EE_USER_ID_SETTING,
        E2EE_STATE_SETTING,
        E2EE_SNAPSHOT_READY_SETTING,
        E2EE_PENDING_RECOVERY_SETTING,
        E2EE_PENDING_RECOVERY_WRAP_SETTING,
        E2EE_ROTATION_ID_SETTING,
        E2EE_ROTATION_KEY_VERSION_SETTING,
        E2EE_ROTATION_FINGERPRINT_SETTING,
        E2EE_ROTATION_DEVICE_SECRET_SETTING,
        E2EE_ROTATION_DEVICE_PUBLIC_SETTING,
        E2EE_ROTATION_DEVICE_WRAP_SETTING,
        E2EE_ROTATION_MANIFEST_SETTING,
        E2EE_ROTATION_TARGETS_SETTING,
        E2EE_ROTATION_MODE_SETTING,
    ] {
        let _ = settings_service::set_device_setting(db, key, "").await;
    }
}

async fn load_device_keypair(db: &sqlx::SqlitePool) -> Result<e2ee::DeviceKeypair, ApiError> {
    let raw = get_setting(db, E2EE_DEVICE_SECRET_SETTING)
        .await?
        .filter(|s| !s.is_empty())
        .ok_or_else(|| crypto_error("本机没有 E2EE 设备密钥"))?;
    let bytes = secret_store::decode(&raw).map_err(crypto_error)?;
    if secret_store::needs_migration(&raw) {
        // Upgrade a legacy DPAPI/plain value the first time it is used. A
        // failure keeps the old value so an existing account is not locked out.
        if let Some(owner) = get_setting(db, E2EE_USER_ID_SETTING).await? {
            match secret_store::encode(&owner, SecretKind::DeviceSecret, &bytes) {
                Ok(marker) => {
                    let _ = set_setting(db, E2EE_DEVICE_SECRET_SETTING, &marker).await;
                }
                Err(error) => {
                    tracing::warn!(%error, "E2EE device key remains in legacy local storage");
                }
            }
        }
    }
    let bytes: [u8; 32] = bytes
        .try_into()
        .map_err(|_| crypto_error("设备密钥长度错误"))?;
    Ok(e2ee::DeviceKeypair::from_secret_bytes(bytes))
}

async fn load_device_wrap(db: &sqlx::SqlitePool) -> Result<e2ee::DeviceKeyWrap, ApiError> {
    let raw = get_setting(db, E2EE_DEVICE_WRAP_SETTING)
        .await?
        .filter(|s| !s.is_empty())
        .ok_or_else(|| crypto_error("本机尚未获得 E2EE 密钥授权"))?;
    serde_json::from_str(&raw).map_err(|e| crypto_error(format!("设备密钥包装格式错误: {e}")))
}

async fn local_device_public(db: &sqlx::SqlitePool) -> Result<String, ApiError> {
    get_setting(db, E2EE_DEVICE_PUBLIC_SETTING)
        .await?
        .filter(|s| !s.is_empty())
        .ok_or_else(|| crypto_error("本机没有 E2EE 设备密钥"))
}

async fn load_root_key(db: &sqlx::SqlitePool) -> Result<(e2ee::AccountRootKey, u32), ApiError> {
    let user_id = current_user_id(db).await?;
    let key_version = get_setting(db, E2EE_KEY_VERSION_SETTING)
        .await?
        .and_then(|v| v.parse::<u32>().ok())
        .ok_or_else(|| crypto_error("缺少 E2EE 密钥版本"))?;
    let keypair = load_device_keypair(db).await?;
    let wrap = load_device_wrap(db).await?;
    let root = e2ee::unwrap_root_key_for_device(&wrap, &keypair, &user_id, key_version)
        .map_err(crypto_error)?;
    Ok((root, key_version))
}

async fn local_key_ready(db: &sqlx::SqlitePool) -> bool {
    let Ok(user_id) = current_user_id(db).await else {
        return false;
    };
    let stored_user = get_setting(db, E2EE_USER_ID_SETTING).await.ok().flatten();
    if stored_user.as_deref() != Some(user_id.as_str()) {
        return false;
    }
    get_setting(db, E2EE_DEVICE_SECRET_SETTING)
        .await
        .ok()
        .flatten()
        .is_some()
        && get_setting(db, E2EE_DEVICE_WRAP_SETTING)
            .await
            .ok()
            .flatten()
            .is_some()
        && get_setting(db, E2EE_KEY_VERSION_SETTING)
            .await
            .ok()
            .flatten()
            .is_some()
        && load_root_key(db).await.is_ok()
}

pub(crate) async fn active_key_version(db: &sqlx::SqlitePool) -> Option<u32> {
    get_setting(db, E2EE_KEY_VERSION_SETTING)
        .await
        .ok()
        .flatten()
        .and_then(|v| v.parse::<u32>().ok())
}

pub async fn e2ee_local_ready(db: &sqlx::SqlitePool) -> bool {
    local_key_ready(db).await
}

pub async fn e2ee_snapshot_ready(db: &sqlx::SqlitePool) -> bool {
    get_setting(db, E2EE_SNAPSHOT_READY_SETTING)
        .await
        .ok()
        .flatten()
        .as_deref()
        == Some("1")
}

/// Supply the account root key to the existing mailbox transport when E2EE is
/// active. The relay never sees this bytes; it is only used for client-side
/// payload encryption.
pub async fn load_e2ee_sync_key(db: &sqlx::SqlitePool) -> Option<[u8; 32]> {
    if local_e2ee_state(db).await != "active" {
        return None;
    }
    load_root_key(db).await.ok().map(|(root, _)| root.to_bytes())
}

async fn resume_auto_sync(
    db: &sqlx::SqlitePool,
    sync_state: &crate::commands::sync::SyncState,
    app_state: &AppState,
) {
    let Ok(relay) = relay_url(db).await else {
        return;
    };
    let token = get_setting(db, crate::commands::account::ACCOUNT_TOKEN_KEY)
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    if token.is_empty() {
        return;
    }
    crate::commands::sync::spawn_auto_sync_proxy(sync_state, app_state, &relay, &token).await;
}

async fn store_identity(
    db: &sqlx::SqlitePool,
    user_id: &str,
    key_version: u32,
    fingerprint: &str,
    keypair: &e2ee::DeviceKeypair,
    wrap: &e2ee::DeviceKeyWrap,
    state: &str,
) -> Result<(), ApiError> {
    let device_secret = secret_store::encode(
        user_id,
        SecretKind::DeviceSecret,
        &keypair.secret_bytes(),
    )
    .map_err(crypto_error)?;
    set_setting(db, E2EE_DEVICE_SECRET_SETTING, &device_secret).await?;
    set_setting(
        db,
        E2EE_DEVICE_PUBLIC_SETTING,
        &base64::engine::general_purpose::STANDARD.encode(keypair.public_bytes()),
    )
    .await?;
    set_setting(
        db,
        E2EE_DEVICE_WRAP_SETTING,
        &serde_json::to_string(wrap).map_err(|e| crypto_error(e.to_string()))?,
    )
    .await?;
    set_setting(db, E2EE_KEY_VERSION_SETTING, &key_version.to_string()).await?;
    set_setting(db, E2EE_FINGERPRINT_SETTING, fingerprint).await?;
    set_setting(db, E2EE_USER_ID_SETTING, user_id).await?;
    set_setting(db, E2EE_STATE_SETTING, state).await?;
    Ok(())
}

#[derive(Debug, Serialize)]
pub struct E2eeClientStatus {
    pub state: String,
    pub key_version: Option<u32>,
    /// Local timestamp of the last confirmed/saved recovery code. Cosmetic:
    /// absent for accounts created before this field existed.
    pub recovery_updated_at: Option<String>,
    pub fingerprint: Option<String>,
    pub has_device_wrap: bool,
    pub local_ready: bool,
    pub snapshot_ready: bool,
    pub local_device_public_key: Option<String>,
    pub pending_recovery_code: Option<String>,
    /// Local at-rest backend in use (`keychain`, `dpapi`, or `plain`).
    pub secret_storage: String,
    pub secret_storage_available: bool,
    /// A local root-key rotation is awaiting recovery-code confirmation/commit.
    pub rotation_pending: bool,
    pub rotation_key_version: Option<u32>,
    pub rotation_mode: Option<String>,
}

/// Another device may have completed a R2 root rotation. The relay cannot
/// push secrets, so the device keeps its device key and adopts the newly
/// wrapped Root Key when it notices a newer server key version. The local
/// database is then marked "snapshot not ready" and the user restores the
/// latest encrypted snapshot before sync resumes.
pub async fn adopt_current_key_if_needed(db: &sqlx::SqlitePool) -> Result<bool, ApiError> {
    if rotation_in_progress(db).await {
        return Ok(false);
    }
    if local_e2ee_state(db).await != "active" {
        return Ok(false);
    }
    let Some(local_version) = get_setting(db, E2EE_KEY_VERSION_SETTING)
        .await?
        .and_then(|value| value.parse::<u32>().ok())
    else {
        return Ok(false);
    };
    let server = fetch_status(db).await?;
    if server.state != "active" || !server.has_device_wrap {
        return Ok(false);
    }
    let Some(server_version) = server.key_version else {
        return Ok(false);
    };
    if server_version <= local_version {
        if server_version < local_version {
            tracing::warn!(
                local_version,
                server_version,
                "local E2EE key version is newer than the relay account"
            );
        }
        return Ok(false);
    }
    let bundle = fetch_key_bundle(db).await?;
    if bundle.account.state != "active" || bundle.account.key_version != server_version {
        return Err(crypto_error("云端密钥包与账号状态不一致"));
    }
    let Some(new_wrap) = bundle.device_wrap else {
        return Err(crypto_error("云端没有为当前设备提供新版本密钥包装"));
    };
    let keypair = load_device_keypair(db).await?;
    let user_id = current_user_id(db).await?;
    let root = e2ee::unwrap_root_key_for_device(&new_wrap, &keypair, &user_id, server_version)
        .map_err(crypto_error)?;
    if root.fingerprint() != bundle.account.fingerprint {
        return Err(crypto_error("新 Root Key 指纹与云端账号不一致"));
    }
    set_setting(
        db,
        E2EE_DEVICE_WRAP_SETTING,
        &serde_json::to_string(&new_wrap).map_err(|e| crypto_error(e.to_string()))?,
    )
    .await?;
    set_setting(db, E2EE_KEY_VERSION_SETTING, &server_version.to_string()).await?;
    set_setting(db, E2EE_FINGERPRINT_SETTING, &bundle.account.fingerprint).await?;
    set_setting(db, E2EE_STATE_SETTING, "active").await?;
    set_setting(db, E2EE_SNAPSHOT_READY_SETTING, "0").await?;
    clear_pending_recovery_code(db).await;
    let _ = set_setting(db, E2EE_PENDING_RECOVERY_WRAP_SETTING, "").await;
    let _ = set_setting(db, E2EE_RECOVERY_UPDATED_SETTING, "").await;
    crate::sync::emit_e2ee_key_version_adopted(server_version);
    tracing::info!(
        from_version = local_version,
        to_version = server_version,
        "adopted new E2EE key version; snapshot restore required"
    );
    Ok(true)
}

#[tauri::command]
pub async fn e2ee_status(state: State<'_, AppState>) -> Result<E2eeClientStatus, ApiError> {
    let db = &state.db;
    if let Err(error) = adopt_current_key_if_needed(db).await {
        tracing::warn!(%error, "could not check/adopt a newer E2EE key version");
    }
    let server = fetch_status(db).await?;
    let state = effective_client_e2ee_state(&server.state);
    let rotation_pending = rotation_in_progress(db).await;
    let mut local_ready = local_key_ready(db).await;
    if server.state == "active" && !server.has_device_wrap && !rotation_pending && local_ready {
        // This device was revoked by a rotation or by another approved device.
        // Its old local key cannot decrypt current cloud data; drop it so the
        // UI can enter the normal approval/recovery flow instead of showing a
        // stale "ready" state.
        clear_local_e2ee_secrets(db).await;
        local_ready = false;
    }
    set_setting(db, E2EE_STATE_SETTING, &state).await?;
    Ok(E2eeClientStatus {
        state,
        key_version: server.key_version,
        recovery_updated_at: get_setting(db, E2EE_RECOVERY_UPDATED_SETTING)
            .await?
            .filter(|value| !value.is_empty()),
        fingerprint: server.fingerprint,
        has_device_wrap: server.has_device_wrap,
        local_ready,
        snapshot_ready: e2ee_snapshot_ready(db).await,
        local_device_public_key: get_setting(db, E2EE_DEVICE_PUBLIC_SETTING).await?,
        secret_storage: secret_store::backend_name().to_string(),
        secret_storage_available: secret_store::backend_available().is_ok(),
        rotation_pending,
        rotation_key_version: get_setting(db, E2EE_ROTATION_KEY_VERSION_SETTING)
            .await?
            .and_then(|value| value.parse::<u32>().ok()),
        rotation_mode: get_setting(db, E2EE_ROTATION_MODE_SETTING)
            .await?
            .filter(|value| !value.is_empty()),
        pending_recovery_code: match get_setting(db, E2EE_PENDING_RECOVERY_SETTING).await? {
            Some(raw) if !raw.is_empty() => {
                let plain = secret_store::decode(&raw).map_err(crypto_error)?;
                if secret_store::needs_migration(&raw) {
                    if let Some(owner) = get_setting(db, E2EE_USER_ID_SETTING).await? {
                        match secret_store::encode(
                            &owner,
                            SecretKind::PendingRecoveryCode,
                            &plain,
                        ) {
                            Ok(marker) => {
                                let _ = set_setting(
                                    db,
                                    E2EE_PENDING_RECOVERY_SETTING,
                                    &marker,
                                )
                                .await;
                            }
                            Err(error) => {
                                tracing::warn!(%error, "pending recovery code remains in legacy local storage");
                            }
                        }
                    }
                }
                Some(String::from_utf8(plain).map_err(|_| crypto_error("恢复码数据损坏"))?)
            }
            _ => None,
        },
    })
}

async fn send_raw(
    client: &reqwest::Client,
    method: &reqwest::Method,
    url: &str,
    token: &str,
    body: Option<Vec<u8>>,
) -> Result<reqwest::Response, reqwest::Error> {
    let mut req = client
        .request(method.clone(), url)
        .header("Authorization", format!("Bearer {token}"));
    if let Some(bytes) = body {
        req = req
            .header("Content-Type", "application/octet-stream")
            .body(bytes);
    }
    req.send().await
}

async fn e2ee_raw_request(
    db: &sqlx::SqlitePool,
    method: reqwest::Method,
    path: &str,
    body: Option<Vec<u8>>,
) -> Result<Vec<u8>, ApiError> {
    let relay = relay_url(db).await?;
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(180))
        .build()
        .map_err(|e| ApiError::new(ApiErrorKind::Config, "无法初始化网络客户端").with_detail(e.to_string()))?;
    let token = get_setting(db, crate::commands::account::ACCOUNT_TOKEN_KEY)
        .await?
        .filter(|t| !t.is_empty())
        .ok_or_else(|| ApiError::new(ApiErrorKind::Auth, "登录已过期，请重新登录"))?;
    let url = format!(
        "{}/{}",
        crate::sync::onboarding::normalize_http_base(&relay).trim_end_matches('/'),
        path
    );
    let mut resp = send_raw(&client, &method, &url, &token, body.clone())
        .await
        .map_err(|e| ApiError::from_reqwest(&e))?;
    if resp.status() == reqwest::StatusCode::UNAUTHORIZED {
        let new_token = crate::commands::account::refresh_access_token(db, &relay)
            .await
            .map_err(|e| ApiError::new(ApiErrorKind::Auth, e))?;
        resp = send_raw(&client, &method, &url, &new_token, body)
            .await
            .map_err(|e| ApiError::from_reqwest(&e))?;
    }
    let status = resp.status();
    let bytes = resp.bytes().await.unwrap_or_default().to_vec();
    if !status.is_success() {
        let text = String::from_utf8_lossy(&bytes);
        return Err(ApiError::from_status(status, &text));
    }
    Ok(bytes)
}

async fn upload_sealed_object(
    db: &sqlx::SqlitePool,
    key_version: u32,
    root: &e2ee::AccountRootKey,
    plaintext: &[u8],
    rotation_id: Option<&str>,
) -> Result<String, ApiError> {
    let hash = e2ee::plaintext_chunk_hash(plaintext);
    let object_id = e2ee::object_id(root, key_version, &hash);
    let sealed = e2ee::encrypt_object(root, key_version, &object_id, plaintext)
        .map_err(crypto_error)?;
    let mut path = format!("api/e2ee/objects/{object_id}?key_version={key_version}");
    if let Some(rotation_id) = rotation_id {
        path.push_str("&rotation_id=");
        path.push_str(rotation_id);
    }
    if let Err(error) = e2ee_raw_request(db, reqwest::Method::PUT, &path, Some(sealed)).await {
        if error.status == Some(413)
            || error
                .detail
                .as_deref()
                .is_some_and(|detail| detail.to_ascii_lowercase().contains("quota"))
        {
            // Surface cloud-storage exhaustion through the existing
            // account-level sync status instead of only logging it.
            crate::sync::engine::set_quota_exceeded(true);
        }
        return Err(error);
    }
    Ok(object_id)
}

pub(crate) struct SnapshotProgress {
    total: u64,
    done: std::sync::atomic::AtomicU64,
}

impl SnapshotProgress {
    fn new(total: u64) -> Self {
        crate::sync::emit_e2ee_snapshot_progress("uploading", 0, total);
        Self {
            total,
            done: std::sync::atomic::AtomicU64::new(0),
        }
    }

    fn advance(&self, bytes: u64) {
        let done = self
            .done
            .fetch_add(bytes, std::sync::atomic::Ordering::Relaxed)
            + bytes;
        crate::sync::emit_e2ee_snapshot_progress("uploading", done.min(self.total), self.total);
    }

    fn finish(&self) {
        self.done
            .store(self.total, std::sync::atomic::Ordering::Relaxed);
        crate::sync::emit_e2ee_snapshot_progress("finalizing", self.total, self.total);
    }
}

pub(crate) async fn upload_chunked(
    db: &sqlx::SqlitePool,
    key_version: u32,
    root: &e2ee::AccountRootKey,
    data: &[u8],
    chunk_size: usize,
    rotation_id: Option<&str>,
    progress: Option<&SnapshotProgress>,
) -> Result<Vec<String>, ApiError> {
    let mut ids = Vec::new();
    if data.is_empty() {
        return Ok(ids);
    }
    for chunk in data.chunks(chunk_size) {
        ids.push(upload_sealed_object(db, key_version, root, chunk, rotation_id).await?);
        if let Some(progress) = progress {
            progress.advance(chunk.len() as u64);
        }
    }
    Ok(ids)
}

#[derive(Debug, Serialize)]
pub struct E2eePublishSnapshotResult {
    pub manifest_id: String,
    pub state: String,
    pub object_count: usize,
    pub blob_count: usize,
    pub compressed_db_bytes: usize,
    pub encrypted_manifest_bytes: usize,
}

struct PreparedSnapshot {
    manifest_id: String,
    manifest_ciphertext: String,
    manifest_objects: Vec<String>,
    blob_count: usize,
    compressed_db_bytes: usize,
    encrypted_manifest_bytes: usize,
}

/// Streaming counterpart to `upload_chunked` for files. Keeps memory bounded
/// by the chunk size so a multi-GB attachment can be included in a snapshot.
async fn upload_file_chunked(
    db: &sqlx::SqlitePool,
    key_version: u32,
    root: &e2ee::AccountRootKey,
    path: &std::path::Path,
    chunk_size: usize,
    rotation_id: Option<&str>,
    progress: Option<&SnapshotProgress>,
) -> Result<Vec<String>, ApiError> {
    let mut file = std::fs::File::open(path).map_err(|e| blob_io_error(e.to_string()))?;
    let mut buffer = vec![0u8; chunk_size];
    let mut ids = Vec::new();
    loop {
        let mut read = 0usize;
        while read < buffer.len() {
            let n = file
                .read(&mut buffer[read..])
                .map_err(|e| blob_io_error(e.to_string()))?;
            if n == 0 {
                break;
            }
            read += n;
        }
        if read == 0 {
            break;
        }
        ids.push(upload_sealed_object(db, key_version, root, &buffer[..read], rotation_id).await?);
        if let Some(progress) = progress {
            progress.advance(read as u64);
        }
    }
    Ok(ids)
}

async fn prepare_snapshot(
    db: &sqlx::SqlitePool,
    app_data_dir: &std::path::Path,
    root: &e2ee::AccountRootKey,
    key_version: u32,
    rotation_id: Option<&str>,
) -> Result<PreparedSnapshot, ApiError> {
    crate::sync::emit_e2ee_snapshot_progress("preparing", 0, 0);
    let tables: Vec<&str> = crate::core::db::CORE_SYNC_TABLES
        .iter()
        .chain(crate::core::db::OPTIONAL_SYNC_TABLES.iter())
        .copied()
        .collect();
    let statements = crate::sync::crdt::export_full_snapshot(db, &tables)
        .await
        .map_err(|e| crypto_error(e.to_string()))?;
    let json = serde_json::to_vec(&statements).map_err(|e| crypto_error(e.to_string()))?;
    let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    enc.write_all(&json).map_err(|e| crypto_error(e.to_string()))?;
    let compressed = enc.finish().map_err(|e| crypto_error(e.to_string()))?;

    const CHUNK_BYTES: usize = 1024 * 1024;
    let blob_dir = crate::file_store::blob_dir(app_data_dir);
    let mut blob_files: Vec<(String, String, std::path::PathBuf, u64)> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&blob_dir) {
        for entry in entries.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if !file_type.is_file() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            let Some((hash, ext)) = name.rsplit_once('.') else {
                continue;
            };
            if hash.len() != 64 || ext.is_empty() {
                continue;
            }
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            blob_files.push((hash.to_string(), ext.to_string(), entry.path(), metadata.len()));
        }
    }
    let total_bytes = compressed.len() as u64
        + blob_files.iter().map(|(_, _, _, size)| *size).sum::<u64>();
    let progress = SnapshotProgress::new(total_bytes);
    let db_objects = upload_chunked(
        db,
        key_version,
        root,
        &compressed,
        CHUNK_BYTES,
        rotation_id,
        Some(&progress),
    )
    .await?;
    let mut blob_entries = Vec::new();
    let mut all_refs = db_objects.clone();
    for (hash, ext, path, size) in blob_files {
        let objects = upload_file_chunked(
            db,
            key_version,
            root,
            &path,
            CHUNK_BYTES,
            rotation_id,
            Some(&progress),
        )
        .await?;
        all_refs.extend(objects.iter().cloned());
        blob_entries.push(json!({
            "hash": hash,
            "ext": ext,
            "size": size,
            "objects": objects,
        }));
    }
    progress.finish();

    let manifest_id = {
        use rand::RngCore as _;
        let mut bytes = [0u8; 32];
        rand::thread_rng().fill_bytes(&mut bytes);
        hex::encode(bytes)
    };
    let created_at = crate::core::time::now_iso();
    let manifest_meta = json!({
        "format": "siku-e2ee-snapshot-v1",
        "key_version": key_version,
        "created_at": created_at,
        "chunk_size": CHUNK_BYTES,
        "database": {
            "objects": db_objects,
            "compressed_bytes": compressed.len(),
        },
        "blobs": blob_entries,
    });
    let manifest_plain = serde_json::to_vec(&manifest_meta)
        .map_err(|e| crypto_error(e.to_string()))?;
    let manifest_sealed = e2ee::encrypt_object(root, key_version, &manifest_id, &manifest_plain)
        .map_err(crypto_error)?;
    use base64::Engine as _;
    let manifest_ciphertext =
        base64::engine::general_purpose::STANDARD.encode(&manifest_sealed);
    Ok(PreparedSnapshot {
        manifest_id,
        manifest_ciphertext,
        manifest_objects: all_refs,
        blob_count: blob_entries.len(),
        compressed_db_bytes: compressed.len(),
        encrypted_manifest_bytes: manifest_sealed.len(),
    })
}

#[tauri::command]
pub async fn e2ee_publish_initial_snapshot(
    state: State<'_, AppState>,
    sync_state: State<'_, crate::commands::sync::SyncState>,
    recovery_saved: bool,
) -> Result<E2eePublishSnapshotResult, ApiError> {
    if !recovery_saved {
        return Err(crypto_error("请先保存恢复码，再上传首次加密快照"));
    }
    let db = &state.db;
    let status = fetch_status(db).await?;
    if status.state != "pending" {
        return Err(crypto_error(format!(
            "当前账号不处于待激活状态（{}）",
            status.state
        )));
    }
    let (root, key_version) = load_root_key(db).await?;
    let prepared = prepare_snapshot(db, &state.app_data_dir, &root, key_version, None).await?;
    let manifest_body = json!({
        "manifest_id": prepared.manifest_id,
        "key_version": key_version,
        "ciphertext": prepared.manifest_ciphertext,
        "objects": prepared.manifest_objects,
    });
    let _ = api_json(
        db,
        reqwest::Method::POST,
        "api/e2ee/manifests",
        Some(manifest_body),
    )
    .await?;
    let _ = api_json(
        db,
        reqwest::Method::POST,
        "api/e2ee/activate",
        Some(json!({ "manifest_id": prepared.manifest_id })),
    )
    .await?;
    set_setting(db, E2EE_STATE_SETTING, "active").await?;
    set_setting(db, E2EE_SNAPSHOT_READY_SETTING, "1").await?;
    if let Err(error) = roster_replace_with_current(db, &root, key_version).await {
        tracing::warn!(%error, "device roster upload failed during initial snapshot");
    }
    clear_pending_recovery_code(db).await;
    let _ = set_setting(db, E2EE_RECOVERY_UPDATED_SETTING, &crate::core::time::now_iso()).await;
    let _ = settings_service::set_device_setting(
        db,
        crate::sync::onboarding::ACCOUNT_SYNC_KEY_SETTING,
        "",
    )
    .await;
    crate::commands::sync::stop_all_sync(&sync_state).await;
    clear_legacy_sync_transport_state(db).await;
    resume_auto_sync(db, &sync_state, &state).await;
    Ok(E2eePublishSnapshotResult {
        manifest_id: prepared.manifest_id,
        state: "active".to_string(),
        object_count: prepared.manifest_objects.len(),
        blob_count: prepared.blob_count,
        compressed_db_bytes: prepared.compressed_db_bytes,
        encrypted_manifest_bytes: prepared.encrypted_manifest_bytes,
    })
}

#[derive(Debug, Serialize)]
pub struct E2eeRootRotationBeginResult {
    pub rotation_id: String,
    pub key_version: u32,
    pub fingerprint: String,
    pub manifest_id: String,
    pub recovery_code: String,
}

#[derive(Debug, Serialize)]
pub struct E2eeRootRotationCommitResult {
    pub state: String,
    pub key_version: u32,
    pub fingerprint: String,
}

async fn abort_rotation_attempt(
    db: &sqlx::SqlitePool,
    rotation_id: &str,
    sync_state: &crate::commands::sync::SyncState,
    state: &AppState,
) {
    if !rotation_id.is_empty() {
        let _ = api_json(
            db,
            reqwest::Method::POST,
            "api/e2ee/rotation/abort",
            Some(json!({ "rotation_id": rotation_id })),
        )
        .await;
    }
    clear_rotation_state(db).await;
    resume_auto_sync(db, sync_state, state).await;
}

#[tauri::command]
pub async fn e2ee_begin_root_rotation(
    state: State<'_, AppState>,
    sync_state: State<'_, crate::commands::sync::SyncState>,
    mode: Option<String>,
) -> Result<E2eeRootRotationBeginResult, ApiError> {
    let db = &state.db;
    if rotation_in_progress(db).await {
        return Err(crypto_error("已有待确认的根密钥轮换，请先保存恢复码并提交，或取消轮换"));
    }
    let status = fetch_status(db).await?;
    if status.state != "active" {
        return Err(crypto_error("只有已激活的端到端加密账号可以轮换根密钥"));
    }
    let user_id = current_user_id(db).await?;
    let (old_root, old_key_version) = load_root_key(db).await?;
    if status.key_version != Some(old_key_version) {
        return Err(crypto_error("本机密钥版本与云端不一致，请先恢复或重试轮换"));
    }
    if !e2ee_snapshot_ready(db).await {
        return Err(crypto_error("请先完成加密快照恢复，再轮换根密钥"));
    }
    if get_setting(db, E2EE_PENDING_RECOVERY_SETTING)
        .await?
        .is_some_and(|value| !value.is_empty())
    {
        return Err(crypto_error("请先完成或取消正在进行的恢复码更新，再轮换根密钥"));
    }
    secret_store::backend_available().map_err(crypto_error)?;
    let mode = mode.unwrap_or_else(|| "current_device_only".to_string());
    if mode != "current_device_only" && mode != "all_devices" {
        return Err(crypto_error("不支持的根密钥轮换模式"));
    }

    clear_pending_recovery_code(db).await;
    let _ = set_setting(db, E2EE_PENDING_RECOVERY_WRAP_SETTING, "").await;

    let new_key_version = old_key_version
        .checked_add(1)
        .ok_or_else(|| crypto_error("密钥版本溢出"))?;
    let new_root = e2ee::AccountRootKey::generate();
    let new_recovery = e2ee::RecoverySecret::generate();
    let recovery_code = e2ee::encode_recovery_code(&new_recovery);
    let new_device = e2ee::DeviceKeypair::generate();
    let new_recovery_wrap =
        e2ee::wrap_root_key_with_recovery(&new_root, &new_recovery, &user_id, new_key_version)
            .map_err(crypto_error)?;
    let new_target = e2ee::DeviceTarget::from_bytes(new_device.public_bytes());
    let new_device_wrap =
        e2ee::wrap_root_key_for_device(&new_root, &new_target, &user_id, new_key_version)
            .map_err(crypto_error)?;
    let local_device_id = crate::sync::onboarding::ensure_device_id(db)
        .await
        .map_err(|e| crypto_error(e.to_string()))?;
    let new_public = base64::engine::general_purpose::STANDARD.encode(new_device.public_bytes());
    let mut target_wraps: Vec<(RosterDevice, e2ee::DeviceKeyWrap)> = vec![(
        RosterDevice {
            device_id: local_device_id.clone(),
            public_key: new_public.clone(),
        },
        new_device_wrap.clone(),
    )];
    if mode == "all_devices" {
        let bundle = match fetch_key_bundle(db).await {
            Ok(bundle) => bundle,
            Err(error) => {
                resume_auto_sync(db, &sync_state, &state).await;
                return Err(error);
            }
        };
        let roster = match load_device_roster(db, &old_root, old_key_version).await {
            Ok(Some(roster)) => roster,
            Ok(None) => {
                resume_auto_sync(db, &sync_state, &state).await;
                return Err(crypto_error("缺少认证设备名册，无法执行全设备轮换"));
            }
            Err(error) => {
                resume_auto_sync(db, &sync_state, &state).await;
                return Err(error);
            }
        };
        let active_ids: Vec<String> = bundle
            .devices
            .iter()
            .filter(|device| device.has_wrap && !device.revoked)
            .map(|device| device.device_id.clone())
            .collect();
        if active_ids.is_empty() || !active_ids.contains(&local_device_id) {
            resume_auto_sync(db, &sync_state, &state).await;
            return Err(crypto_error("当前设备不在云端已批准设备列表中"));
        }
        let mut all_targets = Vec::new();
        for device_id in active_ids {
            if device_id == local_device_id {
                all_targets.push((
                    RosterDevice {
                        device_id: local_device_id.clone(),
                        public_key: new_public.clone(),
                    },
                    new_device_wrap.clone(),
                ));
                continue;
            }
            let Some(device) = roster
                .devices
                .iter()
                .find(|device| device.device_id == device_id)
            else {
                resume_auto_sync(db, &sync_state, &state).await;
                return Err(crypto_error("认证设备名册缺少当前已批准设备，请先重新批准设备"));
            };
            let public_bytes = base64::engine::general_purpose::STANDARD
                .decode(device.public_key.as_bytes())
                .map_err(|_| crypto_error("设备名册公钥格式错误"))?;
            let public: [u8; 32] = public_bytes
                .try_into()
                .map_err(|_| crypto_error("设备名册公钥长度错误"))?;
            let target = e2ee::DeviceTarget::from_bytes(public);
            let wrap = e2ee::wrap_root_key_for_device(
                &new_root,
                &target,
                &user_id,
                new_key_version,
            )
            .map_err(crypto_error)?;
            all_targets.push((
                RosterDevice {
                    device_id: device.device_id.clone(),
                    public_key: device.public_key.clone(),
                },
                wrap,
            ));
        }
        target_wraps = all_targets;
    }
    let targets_for_roster: Vec<RosterDevice> =
        target_wraps.iter().map(|(device, _)| device.clone()).collect();
    let wraps_json: Vec<serde_json::Value> = target_wraps
        .iter()
        .map(|(device, wrap)| {
            json!({
                "device_id": device.device_id,
                "device_public_key": device.public_key,
                "device_wrap": wrap,
            })
        })
        .collect();

    let mut preflight_id: Option<String> = None;
    if mode == "all_devices" {
        let preflight = start_rotation_preflight(db).await?;
        let sealed = match wait_for_rotation_preflight_sealed(db, &preflight.id).await {
            Ok(sealed) => sealed,
            Err(error) => {
                abort_rotation_preflight(db, &preflight.id).await;
                return Err(error);
            }
        };
        preflight_id = Some(preflight.id);
        // The barrier is sealed and no further writes are accepted. Keep the
        // initiator's sync running for one more mailbox poll so changes that
        // other devices just flushed are applied locally before the snapshot.
        if sealed.target_count > 1 {
            tokio::time::sleep(std::time::Duration::from_secs(12)).await;
        }
    }

    // Stop all sync before the server barrier and snapshot. Anything written
    // after this point is intentionally outside this rotation snapshot.
    crate::commands::sync::stop_all_sync(&sync_state).await;

    let begin = api_json(
        db,
        reqwest::Method::POST,
        "api/e2ee/rotation/begin",
        Some(json!({
            "mode": mode.clone(),
            "fingerprint": new_root.fingerprint(),
            "recovery_wrap": new_recovery_wrap,
            "wraps": wraps_json,
            "preflight_id": preflight_id,
        })),
    )
    .await;
    let begin = match begin {
        Ok(begin) => begin,
        Err(error) => {
            if let Some(preflight_id) = preflight_id.as_deref() {
                abort_rotation_preflight(db, preflight_id).await;
            }
            resume_auto_sync(db, &sync_state, &state).await;
            return Err(error);
        }
    };
    let rotation_id = begin
        .get("rotation_id")
        .and_then(|value| value.as_str())
        .unwrap_or_default()
        .to_string();
    let server_to = begin
        .get("to_key_version")
        .and_then(|value| value.as_u64())
        .map(|value| value as u32);
    if rotation_id.is_empty() || server_to != Some(new_key_version) {
        abort_rotation_attempt(db, &rotation_id, &sync_state, &state).await;
        return Err(crypto_error("云端返回的轮换信息不完整"));
    }

    let after_begin: Result<E2eeRootRotationBeginResult, ApiError> = async {
        let rotation_secret = secret_store::encode(
            &user_id,
            SecretKind::RotationDeviceSecret,
            &new_device.secret_bytes(),
        )
        .map_err(crypto_error)?;
        let pending_code = secret_store::encode(
            &user_id,
            SecretKind::PendingRecoveryCode,
            recovery_code.as_bytes(),
        )
        .map_err(crypto_error)?;
        set_setting(db, E2EE_ROTATION_ID_SETTING, &rotation_id).await?;
        set_setting(db, E2EE_ROTATION_KEY_VERSION_SETTING, &new_key_version.to_string()).await?;
        set_setting(db, E2EE_ROTATION_FINGERPRINT_SETTING, &new_root.fingerprint()).await?;
        set_setting(db, E2EE_ROTATION_DEVICE_SECRET_SETTING, &rotation_secret).await?;
        set_setting(
            db,
            E2EE_ROTATION_DEVICE_PUBLIC_SETTING,
            &base64::engine::general_purpose::STANDARD.encode(new_device.public_bytes()),
        )
        .await?;
        set_setting(
            db,
            E2EE_ROTATION_DEVICE_WRAP_SETTING,
            &serde_json::to_string(&new_device_wrap).map_err(|e| crypto_error(e.to_string()))?,
        )
        .await?;
        set_setting(db, E2EE_PENDING_RECOVERY_SETTING, &pending_code).await?;
        set_setting(db, E2EE_PENDING_RECOVERY_WRAP_SETTING, "").await?;

        let prepared = prepare_snapshot(
            db,
            &state.app_data_dir,
            &new_root,
            new_key_version,
            Some(&rotation_id),
        )
        .await?;
        let manifest_body = json!({
            "manifest_id": prepared.manifest_id,
            "key_version": new_key_version,
            "ciphertext": prepared.manifest_ciphertext,
            "objects": prepared.manifest_objects,
            "rotation_id": rotation_id,
        });
        let _ = api_json(
            db,
            reqwest::Method::POST,
            "api/e2ee/manifests",
            Some(manifest_body),
        )
        .await?;
        set_setting(db, E2EE_ROTATION_MANIFEST_SETTING, &prepared.manifest_id).await?;
        set_setting(
            db,
            E2EE_ROTATION_TARGETS_SETTING,
            &serde_json::to_string(&targets_for_roster)
                .map_err(|e| crypto_error(e.to_string()))?,
        )
        .await?;
        set_setting(db, E2EE_ROTATION_MODE_SETTING, &mode).await?;
        Ok(E2eeRootRotationBeginResult {
            rotation_id: rotation_id.clone(),
            key_version: new_key_version,
            fingerprint: new_root.fingerprint(),
            manifest_id: prepared.manifest_id,
            recovery_code,
        })
    }
    .await;

    match after_begin {
        Ok(result) => Ok(result),
        Err(error) => {
            abort_rotation_attempt(db, &rotation_id, &sync_state, &state).await;
            Err(error)
        }
    }
}

#[tauri::command]
pub async fn e2ee_commit_root_rotation(
    state: State<'_, AppState>,
    sync_state: State<'_, crate::commands::sync::SyncState>,
    recovery_saved: bool,
) -> Result<E2eeRootRotationCommitResult, ApiError> {
    if !recovery_saved {
        return Err(crypto_error("请先保存轮换后的恢复码，再提交根密钥轮换"));
    }
    let db = &state.db;
    secret_store::backend_available().map_err(crypto_error)?;
    let user_id = current_user_id(db).await?;
    let rotation_id = get_setting(db, E2EE_ROTATION_ID_SETTING)
        .await?
        .filter(|value| !value.is_empty())
        .ok_or_else(|| crypto_error("没有待提交的根密钥轮换"))?;
    let manifest_id = get_setting(db, E2EE_ROTATION_MANIFEST_SETTING)
        .await?
        .filter(|value| !value.is_empty())
        .ok_or_else(|| crypto_error("根密钥轮换缺少 staging manifest，请取消后重试"))?;
    let rotation_secret = get_setting(db, E2EE_ROTATION_DEVICE_SECRET_SETTING)
        .await?
        .filter(|value| !value.is_empty())
        .ok_or_else(|| crypto_error("根密钥轮换缺少新设备密钥"))?;
    let rotation_public = get_setting(db, E2EE_ROTATION_DEVICE_PUBLIC_SETTING)
        .await?
        .filter(|value| !value.is_empty())
        .ok_or_else(|| crypto_error("根密钥轮换缺少新设备公钥"))?;
    let rotation_wrap = get_setting(db, E2EE_ROTATION_DEVICE_WRAP_SETTING)
        .await?
        .filter(|value| !value.is_empty())
        .ok_or_else(|| crypto_error("根密钥轮换缺少新设备包装"))?;
    let rotation_version = get_setting(db, E2EE_ROTATION_KEY_VERSION_SETTING)
        .await?
        .and_then(|value| value.parse::<u32>().ok())
        .ok_or_else(|| crypto_error("根密钥轮换缺少新密钥版本"))?;
    let rotation_fingerprint = get_setting(db, E2EE_ROTATION_FINGERPRINT_SETTING)
        .await?
        .filter(|value| !value.is_empty())
        .ok_or_else(|| crypto_error("根密钥轮换缺少新指纹"))?;
    let rotation_targets: Vec<RosterDevice> = get_setting(db, E2EE_ROTATION_TARGETS_SETTING)
        .await?
        .and_then(|value| serde_json::from_str(&value).ok())
        .unwrap_or_default();
    let device_secret = secret_store::decode(&rotation_secret).map_err(crypto_error)?;

    let committed = api_json(
        db,
        reqwest::Method::POST,
        "api/e2ee/rotation/commit",
        Some(json!({
            "rotation_id": rotation_id,
            "manifest_id": manifest_id,
        })),
    )
    .await?;
    if committed.get("key_version").and_then(|value| value.as_u64())
        != Some(rotation_version as u64)
    {
        return Err(crypto_error("云端提交的密钥版本与本机轮换状态不一致"));
    }

    // The server has switched versions. Persist the new identity locally
    // before clearing rotation state so a failure can be retried.
    let current_secret =
        secret_store::encode(&user_id, SecretKind::DeviceSecret, &device_secret)
            .map_err(crypto_error)?;
    set_setting(db, E2EE_DEVICE_SECRET_SETTING, &current_secret).await?;
    set_setting(db, E2EE_DEVICE_PUBLIC_SETTING, &rotation_public).await?;
    set_setting(db, E2EE_DEVICE_WRAP_SETTING, &rotation_wrap).await?;
    set_setting(db, E2EE_KEY_VERSION_SETTING, &rotation_version.to_string()).await?;
    set_setting(db, E2EE_FINGERPRINT_SETTING, &rotation_fingerprint).await?;
    set_setting(db, E2EE_STATE_SETTING, "active").await?;
    set_setting(db, E2EE_SNAPSHOT_READY_SETTING, "1").await?;
    clear_rotation_state(db).await;
    let _ = set_setting(db, E2EE_RECOVERY_UPDATED_SETTING, &crate::core::time::now_iso()).await;
    clear_legacy_sync_transport_state(db).await;
    if let Ok((new_root, new_version)) = load_root_key(db).await {
        let result = if rotation_targets.is_empty() {
            roster_replace_with_current(db, &new_root, new_version).await
        } else {
            roster_replace_with_targets(db, &new_root, new_version, &rotation_targets).await
        };
        if let Err(error) = result {
            tracing::warn!(%error, "device roster update failed after root rotation");
        }
    }
    resume_auto_sync(db, &sync_state, &state).await;
    Ok(E2eeRootRotationCommitResult {
        state: "active".to_string(),
        key_version: rotation_version,
        fingerprint: rotation_fingerprint,
    })
}

#[tauri::command]
pub async fn e2ee_abort_root_rotation(
    state: State<'_, AppState>,
    sync_state: State<'_, crate::commands::sync::SyncState>,
) -> Result<(), ApiError> {
    let db = &state.db;
    let rotation_id = get_setting(db, E2EE_ROTATION_ID_SETTING)
        .await?
        .filter(|value| !value.is_empty())
        .ok_or_else(|| crypto_error("没有待取消的根密钥轮换"))?;
    let _ = api_json(
        db,
        reqwest::Method::POST,
        "api/e2ee/rotation/abort",
        Some(json!({ "rotation_id": rotation_id })),
    )
    .await?;
    clear_rotation_state(db).await;
    resume_auto_sync(db, &sync_state, &state).await;
    Ok(())
}

#[derive(Debug, Deserialize)]
struct ManifestBlobEntry {
    hash: String,
    ext: String,
    objects: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct ManifestDatabase {
    objects: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct SnapshotManifest {
    format: String,
    key_version: u32,
    database: ManifestDatabase,
    blobs: Vec<ManifestBlobEntry>,
}

#[derive(Debug, Serialize)]
pub struct E2eeRestoreResult {
    pub manifest_id: String,
    /// Number of snapshot statements in the manifest (not the number of rows
    /// that changed locally, which may be zero when the rows already exist).
    pub applied_statements: u64,
    /// Rows actually inserted/changed by the restore.
    pub applied_rows: u64,
    pub blob_count: usize,
    pub object_downloads: usize,
}

async fn download_object(
    db: &sqlx::SqlitePool,
    key_version: u32,
    root: &e2ee::AccountRootKey,
    object_id: &str,
) -> Result<Vec<u8>, ApiError> {
    let path = format!("api/e2ee/objects/{object_id}");
    let sealed = e2ee_raw_request(db, reqwest::Method::GET, &path, None).await?;
    e2ee::decrypt_object(root, key_version, object_id, &sealed).map_err(crypto_error)
}

pub(crate) async fn download_chunks(
    db: &sqlx::SqlitePool,
    key_version: u32,
    root: &e2ee::AccountRootKey,
    object_ids: &[String],
) -> Result<(Vec<u8>, usize), ApiError> {
    let mut out = Vec::new();
    for id in object_ids {
        out.extend(download_object(db, key_version, root, id).await?);
    }
    Ok((out, object_ids.len()))
}

// ── Durable E2EE blob catalog ─────────────────────────────────────────────
//
// The initial E2EE snapshot is a full DB+blob baseline. New attachments are
// uploaded as encrypted objects and recorded in the latest manifest's blob
// inventory, so a device that was offline (or a future device) can recover
// them without the source device being online. The catalog revision keeps the
// original DB snapshot object list and only updates the blob lists.

const CLOUD_BLOB_CHUNK_BYTES: usize = 1024 * 1024;
const CLOUD_BLOB_RETENTION_SECS: i64 = 7 * 24 * 60 * 60;
const CLOUD_BLOB_UPLOAD_PREFIX: &str = "sync.e2ee.blob_upload.";
const CLOUD_BLOB_DOWNLOAD_PREFIX: &str = "sync.e2ee.blob_download.";
const CLOUD_BLOB_SYNC_INTERVAL: std::time::Duration = std::time::Duration::from_secs(15);
const CLOUD_BLOB_SYNC_MAX_ATTEMPTS: usize = 5;

static CLOUD_BLOB_SYNC_RUNNING: AtomicBool = AtomicBool::new(false);
static CLOUD_BLOB_FILL_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static CLOUD_BLOB_SYNC_LAST: std::sync::OnceLock<std::sync::Mutex<Option<std::time::Instant>>> =
    std::sync::OnceLock::new();

fn now_unix_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn is_blob_hash(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_safe_blob_ext(ext: &str) -> bool {
    !ext.is_empty()
        && ext.len() <= 16
        && ext
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn blob_io_error(detail: impl Into<String>) -> ApiError {
    ApiError::new(ApiErrorKind::Unknown, "本地附件读写失败").with_detail(detail.into())
}

fn push_manifest_objects(value: &serde_json::Value, out: &mut Vec<String>, seen: &mut HashSet<String>) {
    if let Some(items) = value.as_array() {
        for item in items {
            if let Some(object_id) = item.as_str() {
                if seen.insert(object_id.to_string()) {
                    out.push(object_id.to_string());
                }
            }
        }
    }
}

fn manifest_object_ids(manifest: &serde_json::Value) -> Result<Vec<String>, ApiError> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let database_objects = manifest
        .pointer("/database/objects")
        .ok_or_else(|| crypto_error("manifest missing database objects"))?;
    push_manifest_objects(database_objects, &mut out, &mut seen);
    for key in ["blobs", "retired_blobs"] {
        if let Some(entries) = manifest.get(key).and_then(serde_json::Value::as_array) {
            for entry in entries {
                if let Some(objects) = entry.get("objects") {
                    push_manifest_objects(objects, &mut out, &mut seen);
                }
            }
        }
    }
    Ok(out)
}

async fn fetch_latest_manifest_document(
    db: &sqlx::SqlitePool,
    root: &e2ee::AccountRootKey,
    key_version: u32,
) -> Result<(String, serde_json::Value), ApiError> {
    let latest = api_json(db, reqwest::Method::GET, "api/e2ee/manifests/latest", None).await?;
    let manifest_id = latest
        .get("manifest_id")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| crypto_error("云端 manifest 缺少 id"))?
        .to_string();
    let ciphertext = latest
        .get("ciphertext")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| crypto_error("云端 manifest 缺少密文"))?;
    let sealed = base64::engine::general_purpose::STANDARD
        .decode(ciphertext)
        .map_err(|e| crypto_error(e.to_string()))?;
    let plain = e2ee::decrypt_object(root, key_version, &manifest_id, &sealed)
        .map_err(crypto_error)?;
    let manifest: serde_json::Value =
        serde_json::from_slice(&plain).map_err(|e| crypto_error(e.to_string()))?;
    if manifest.get("format").and_then(serde_json::Value::as_str)
        != Some("siku-e2ee-snapshot-v1")
    {
        return Err(crypto_error("云端 manifest 格式不受支持"));
    }
    if manifest
        .get("key_version")
        .and_then(serde_json::Value::as_u64)
        != Some(key_version as u64)
    {
        return Err(crypto_error("云端 manifest 密钥版本不匹配"));
    }
    Ok((manifest_id, manifest))
}

async fn publish_manifest_revision(
    db: &sqlx::SqlitePool,
    root: &e2ee::AccountRootKey,
    key_version: u32,
    base_manifest_id: &str,
    manifest: &serde_json::Value,
) -> Result<String, ApiError> {
    let objects = manifest_object_ids(manifest)?;
    if objects.is_empty() {
        return Err(crypto_error("manifest 没有可引用的对象"));
    }
    let manifest_id = {
        use rand::RngCore as _;
        let mut bytes = [0u8; 32];
        rand::thread_rng().fill_bytes(&mut bytes);
        hex::encode(bytes)
    };
    let plain = serde_json::to_vec(manifest).map_err(|e| crypto_error(e.to_string()))?;
    let sealed = e2ee::encrypt_object(root, key_version, &manifest_id, &plain)
        .map_err(crypto_error)?;
    let ciphertext = base64::engine::general_purpose::STANDARD.encode(&sealed);
    let _ = api_json(
        db,
        reqwest::Method::POST,
        "api/e2ee/manifests",
        Some(json!({
            "manifest_id": manifest_id,
            "key_version": key_version,
            "ciphertext": ciphertext,
            "objects": objects,
            "base_manifest_id": base_manifest_id,
        })),
    )
    .await?;
    Ok(manifest_id)
}

fn blob_marker_key(prefix: &str, key_version: u32, hash: &str) -> String {
    format!("{prefix}{key_version}.{hash}")
}

async fn clear_blob_marker(
    db: &sqlx::SqlitePool,
    prefix: &str,
    key_version: u32,
    hash: &str,
) {
    let _ = sqlx::query("DELETE FROM device_settings WHERE key = ?")
        .bind(blob_marker_key(prefix, key_version, hash))
        .execute(db)
        .await;
}

async fn blob_progress(db: &sqlx::SqlitePool, prefix: &str, key_version: u32, hash: &str) -> u64 {
    get_setting(db, &blob_marker_key(prefix, key_version, hash))
        .await
        .ok()
        .flatten()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0)
}

async fn upload_blob_objects(
    db: &sqlx::SqlitePool,
    key_version: u32,
    root: &e2ee::AccountRootKey,
    _app_data_dir: &std::path::Path,
    hash: &str,
    ext: &str,
    path: &std::path::Path,
) -> Result<Vec<String>, ApiError> {
    let size = std::fs::metadata(path)
        .map_err(|e| blob_io_error(e.to_string()))?
        .len();
    let total_chunks = size.div_ceil(CLOUD_BLOB_CHUNK_BYTES as u64);
    let marker = blob_marker_key(CLOUD_BLOB_UPLOAD_PREFIX, key_version, hash);
    let mut next = blob_progress(db, CLOUD_BLOB_UPLOAD_PREFIX, key_version, hash).await;
    if next > total_chunks {
        next = 0;
        let _ = set_setting(db, &marker, "0").await;
    }
    let mut file = std::fs::File::open(path).map_err(|e| blob_io_error(e.to_string()))?;
    let mut buffer = vec![0u8; CLOUD_BLOB_CHUNK_BYTES];
    let mut ids = Vec::new();
    let mut index = 0u64;
    loop {
        let mut read = 0usize;
        while read < buffer.len() {
            let n = file
                .read(&mut buffer[read..])
                .map_err(|e| blob_io_error(e.to_string()))?;
            if n == 0 {
                break;
            }
            read += n;
        }
        if read == 0 {
            break;
        }
        let chunk = &buffer[..read];
        let chunk_hash = e2ee::plaintext_chunk_hash(chunk);
        let object_id = e2ee::object_id(root, key_version, &chunk_hash);
        ids.push(object_id);
        if index >= next {
            upload_sealed_object(db, key_version, root, chunk, None).await?;
            set_setting(db, &marker, &(index + 1).to_string()).await?;
        }
        index += 1;
    }
    if index != total_chunks {
        return Err(blob_io_error(format!(
            "附件在上传期间发生变化: {hash}.{ext}"
        )));
    }
    Ok(ids)
}

async fn read_file_hash(path: &std::path::Path) -> Result<String, ApiError> {
    let mut file = std::fs::File::open(path).map_err(|e| blob_io_error(e.to_string()))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut buffer)
            .map_err(|e| blob_io_error(e.to_string()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buffer[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

async fn download_blob_objects(
    db: &sqlx::SqlitePool,
    app_data_dir: &std::path::Path,
    key_version: u32,
    root: &e2ee::AccountRootKey,
    hash: &str,
    ext: &str,
    objects: &[String],
) -> Result<(), ApiError> {
    if !is_blob_hash(hash) || !is_safe_blob_ext(ext) {
        return Err(blob_io_error("附件路径不合法"));
    }
    let destination = crate::file_store::blob_path(app_data_dir, hash, ext);
    if destination.exists() {
        return Ok(());
    }
    let cache_dir = app_data_dir.join("e2ee_blob_cache").join("downloads");
    std::fs::create_dir_all(&cache_dir).map_err(|e| blob_io_error(e.to_string()))?;
    let part = cache_dir.join(format!("{hash}.part"));
    let marker = blob_marker_key(CLOUD_BLOB_DOWNLOAD_PREFIX, key_version, hash);
    let mut next = blob_progress(db, CLOUD_BLOB_DOWNLOAD_PREFIX, key_version, hash).await;
    if next as usize > objects.len() {
        next = 0;
    }
    let mut offset = next * CLOUD_BLOB_CHUNK_BYTES as u64;
    let existing = std::fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
    if existing < offset {
        next = 0;
        offset = 0;
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .open(&part)
        .map_err(|e| blob_io_error(e.to_string()))?;
    file.set_len(offset)
        .map_err(|e| blob_io_error(e.to_string()))?;
    file.seek(SeekFrom::Start(offset))
        .map_err(|e| blob_io_error(e.to_string()))?;
    for (index, object_id) in objects.iter().enumerate().skip(next as usize) {
        let chunk = download_object(db, key_version, root, object_id).await?;
        file.write_all(&chunk)
            .map_err(|e| blob_io_error(e.to_string()))?;
        set_setting(db, &marker, &((index + 1) as u64).to_string()).await?;
    }
    file.flush().map_err(|e| blob_io_error(e.to_string()))?;
    drop(file);

    let got = read_file_hash(&part).await?;
    if got != hash {
        let _ = std::fs::remove_file(&part);
        clear_blob_marker(db, CLOUD_BLOB_DOWNLOAD_PREFIX, key_version, hash).await;
        return Err(blob_io_error(format!("附件校验失败: {hash}.{ext}")));
    }
    if let Some(parent) = destination.parent() {
        std::fs::create_dir_all(parent).map_err(|e| blob_io_error(e.to_string()))?;
    }
    if destination.exists() {
        let _ = std::fs::remove_file(&part);
    } else {
        std::fs::rename(&part, &destination).map_err(|e| blob_io_error(e.to_string()))?;
    }
    clear_blob_marker(db, CLOUD_BLOB_DOWNLOAD_PREFIX, key_version, hash).await;
    Ok(())
}

fn manifest_blob_map(
    manifest: &serde_json::Value,
) -> HashMap<String, (String, Vec<String>)> {
    let mut out = HashMap::new();
    for key in ["blobs", "retired_blobs"] {
        if let Some(entries) = manifest.get(key).and_then(serde_json::Value::as_array) {
            for entry in entries {
                let Some(hash) = entry.get("hash").and_then(serde_json::Value::as_str) else {
                    continue;
                };
                let ext = entry
                    .get("ext")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("bin")
                    .to_string();
                let objects = entry
                    .get("objects")
                    .and_then(serde_json::Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(|v| v.as_str().map(|s| s.to_string()))
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                out.insert(hash.to_string(), (ext, objects));
            }
        }
    }
    out
}

async fn fill_missing_blobs_from_manifest(
    db: &sqlx::SqlitePool,
    app_data_dir: &std::path::Path,
    key_version: u32,
    root: &e2ee::AccountRootKey,
    manifest: &serde_json::Value,
) -> Result<usize, ApiError> {
    let _guard = CLOUD_BLOB_FILL_LOCK.lock().await;
    let missing = crate::sync::attachments::collect_missing_blob_hashes(db, app_data_dir)
        .await
        .map_err(|e| ApiError::new(ApiErrorKind::Unknown, "扫描本地缺失附件失败").with_detail(e.to_string()))?;
    if missing.is_empty() {
        return Ok(0);
    }
    let by_hash = manifest_blob_map(manifest);
    let mut downloaded = 0usize;
    for (hash, ext) in missing {
        let Some((_, objects)) = by_hash.get(&hash) else {
            continue;
        };
        if !crate::file_store::has_blob(app_data_dir, &hash) {
            download_blob_objects(db, app_data_dir, key_version, root, &hash, &ext, objects).await?;
            downloaded += 1;
        }
    }
    Ok(downloaded)
}

/// Download database-referenced blobs from the latest E2EE manifest when the
/// source device is offline. Returns the number of blobs recovered.
pub(crate) async fn fill_missing_blobs_from_cloud(
    db: &sqlx::SqlitePool,
    app_data_dir: &std::path::Path,
    root_bytes: &[u8; 32],
) -> Result<usize, ApiError> {
    if rotation_in_progress(db).await || local_e2ee_state(db).await != "active" {
        return Ok(0);
    }
    let Some(key_version) = active_key_version(db).await else {
        return Ok(0);
    };
    let missing = crate::sync::attachments::collect_missing_blob_hashes(db, app_data_dir)
        .await
        .map_err(|e| ApiError::new(ApiErrorKind::Unknown, "扫描本地缺失附件失败").with_detail(e.to_string()))?;
    if missing.is_empty() {
        return Ok(0);
    }
    let root = e2ee::AccountRootKey::from_bytes(*root_bytes);
    let (_, manifest) = fetch_latest_manifest_document(db, &root, key_version).await?;
    fill_missing_blobs_from_manifest(db, app_data_dir, key_version, &root, &manifest).await
}

async fn reconcile_manifest_blobs(
    db: &sqlx::SqlitePool,
    app_data_dir: &std::path::Path,
    key_version: u32,
    root: &e2ee::AccountRootKey,
    manifest: &mut serde_json::Value,
    referenced: &[(String, String)],
) -> Result<bool, ApiError> {
    let now = now_unix_secs();
    let mut active = manifest
        .get("blobs")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut retired = manifest
        .get("retired_blobs")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut existing: HashSet<String> = active
        .iter()
        .chain(retired.iter())
        .filter_map(|entry| entry.get("hash").and_then(serde_json::Value::as_str))
        .map(|s| s.to_string())
        .collect();
    let referenced_set: HashSet<String> = referenced.iter().map(|(hash, _)| hash.clone()).collect();
    let mut changed = false;

    // Upload every referenced local blob that is not yet in the inventory.
    for (hash, ext) in referenced {
        if existing.contains(hash) || !is_blob_hash(hash) || !is_safe_blob_ext(ext) {
            continue;
        }
        let path = crate::file_store::blob_path(app_data_dir, hash, ext);
        let metadata = match std::fs::metadata(&path) {
            Ok(metadata) if metadata.is_file() => metadata,
            _ => continue,
        };
        let objects = upload_blob_objects(db, key_version, root, app_data_dir, hash, ext, &path).await?;
        active.push(json!({
            "hash": hash,
            "ext": ext,
            "size": metadata.len(),
            "objects": objects,
            "added_at": now,
        }));
        existing.insert(hash.clone());
        changed = true;
    }

    // Active entries that are no longer referenced (and are old enough that a
    // newly-uploaded remote blob could not still be in flight) enter the
    // retired list, where they get the 7-day grace before removal. Legacy
    // snapshot entries without a timestamp get one first rather than being
    // retired on the very first catalog revision.
    let mut kept_active = Vec::new();
    for mut entry in active {
        let hash = entry
            .get("hash")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_string();
        if referenced_set.contains(&hash) {
            kept_active.push(entry);
            continue;
        }
        match entry.get("added_at").and_then(serde_json::Value::as_i64) {
            Some(added_at) if now.saturating_sub(added_at) >= CLOUD_BLOB_RETENTION_SECS => {
                entry["retired_at"] = json!(now);
                retired.push(entry);
                changed = true;
            }
            Some(_) => kept_active.push(entry),
            None => {
                entry["added_at"] = json!(now);
                kept_active.push(entry);
                changed = true;
            }
        }
    }

    // A blob referenced again becomes active again. Retired entries disappear
    // after their retention window; the server's manifest/object GC does the
    // actual byte reclamation.
    let mut kept_retired = Vec::new();
    for mut entry in retired {
        let hash = entry
            .get("hash")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_string();
        if referenced_set.contains(&hash) {
            entry.as_object_mut().map(|obj| obj.remove("retired_at"));
            entry["added_at"] = json!(now);
            kept_active.push(entry);
            changed = true;
            continue;
        }
        match entry.get("retired_at").and_then(serde_json::Value::as_i64) {
            Some(retired_at) if now.saturating_sub(retired_at) >= CLOUD_BLOB_RETENTION_SECS => {
                changed = true;
            }
            Some(_) => kept_retired.push(entry),
            None => {
                entry["retired_at"] = json!(now);
                kept_retired.push(entry);
                changed = true;
            }
        }
    }

    if changed {
        manifest["blobs"] = serde_json::Value::Array(kept_active);
        manifest["retired_blobs"] = serde_json::Value::Array(kept_retired);
        manifest["updated_at"] = json!(crate::core::time::now_iso());
    }
    Ok(changed)
}

async fn clear_upload_markers_for_manifest(
    db: &sqlx::SqlitePool,
    key_version: u32,
    manifest: &serde_json::Value,
) {
    for key in ["blobs", "retired_blobs"] {
        if let Some(entries) = manifest.get(key).and_then(serde_json::Value::as_array) {
            for entry in entries {
                if let Some(hash) = entry.get("hash").and_then(serde_json::Value::as_str) {
                    clear_blob_marker(db, CLOUD_BLOB_UPLOAD_PREFIX, key_version, hash).await;
                }
            }
        }
    }
}

async fn sync_e2ee_blob_catalog_once(
    db: &sqlx::SqlitePool,
    app_data_dir: &std::path::Path,
    root_bytes: &[u8; 32],
) -> Result<(), ApiError> {
    if rotation_in_progress(db).await
        || local_e2ee_state(db).await != "active"
        || !e2ee_snapshot_ready(db).await
    {
        return Ok(());
    }
    let Some(key_version) = active_key_version(db).await else {
        return Ok(());
    };
    let root = e2ee::AccountRootKey::from_bytes(*root_bytes);
    for attempt in 0..CLOUD_BLOB_SYNC_MAX_ATTEMPTS {
        let (base_manifest_id, mut manifest) =
            fetch_latest_manifest_document(db, &root, key_version).await?;
        let referenced = crate::sync::attachments::collect_referenced_blob_hashes(db)
            .await
            .map_err(|e| {
                ApiError::new(ApiErrorKind::Unknown, "扫描本地附件引用失败")
                    .with_detail(e.to_string())
            })?;
        let changed =
            reconcile_manifest_blobs(db, app_data_dir, key_version, &root, &mut manifest, &referenced)
                .await?;
        if changed {
            match publish_manifest_revision(
                db,
                &root,
                key_version,
                &base_manifest_id,
                &manifest,
            )
            .await
            {
                Ok(_) => {
                    clear_upload_markers_for_manifest(db, key_version, &manifest).await;
                }
                Err(e) if e.status == Some(409) && attempt + 1 < CLOUD_BLOB_SYNC_MAX_ATTEMPTS => {
                    tracing::debug!("e2ee blob catalog CAS conflict; retrying");
                    continue;
                }
                Err(e) => return Err(e),
            }
        }
        clear_upload_markers_for_manifest(db, key_version, &manifest).await;
        let downloaded = fill_missing_blobs_from_manifest(
            db,
            app_data_dir,
            key_version,
            &root,
            &manifest,
        )
        .await?;
        if downloaded > 0 {
            tracing::info!(count = downloaded, "recovered missing blobs from E2EE cloud catalog");
        }
        crate::sync::engine::set_quota_exceeded(false);
        return Ok(());
    }
    Err(crypto_error("E2EE blob catalog update conflict"))
}

/// File-write hook: start the cloud catalog task immediately when E2EE is
/// active, instead of waiting for the next auto-sync tick. The task itself is
/// throttled/serialized, so calling this for every blob is cheap.
pub(crate) async fn trigger_e2ee_blob_catalog_sync(
    db: &sqlx::SqlitePool,
    app_data_dir: &std::path::Path,
) {
    if local_e2ee_state(db).await != "active" {
        return;
    }
    if let Some(root) = load_e2ee_sync_key(db).await {
        spawn_e2ee_blob_catalog_sync(db.clone(), app_data_dir.to_path_buf(), root);
    }
}

pub(crate) fn spawn_e2ee_blob_catalog_sync(
    db: sqlx::SqlitePool,
    app_data_dir: PathBuf,
    root_bytes: [u8; 32],
) {
    if CLOUD_BLOB_SYNC_RUNNING
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }
    let throttle = CLOUD_BLOB_SYNC_LAST.get_or_init(|| std::sync::Mutex::new(None));
    {
        let mut last = throttle.lock().unwrap();
        let now = std::time::Instant::now();
        if last
            .map(|instant| now.duration_since(instant) < CLOUD_BLOB_SYNC_INTERVAL)
            .unwrap_or(false)
        {
            CLOUD_BLOB_SYNC_RUNNING.store(false, Ordering::SeqCst);
            return;
        }
        *last = Some(now);
    }
    tokio::spawn(async move {
        if let Err(e) = sync_e2ee_blob_catalog_once(&db, &app_data_dir, &root_bytes).await {
            tracing::warn!(error = %e.message, detail = ?e.detail, "e2ee cloud blob catalog sync failed");
        }
        CLOUD_BLOB_SYNC_RUNNING.store(false, Ordering::SeqCst);
    });
}

struct RestoreProgress {
    total_objects: usize,
    done_objects: std::sync::atomic::AtomicUsize,
    done_bytes: std::sync::atomic::AtomicU64,
    cache_hits: std::sync::atomic::AtomicUsize,
}

impl RestoreProgress {
    fn new(total_objects: usize) -> Self {
        crate::sync::emit_e2ee_restore_progress("downloading", 0, total_objects, 0, 0);
        Self {
            total_objects,
            done_objects: std::sync::atomic::AtomicUsize::new(0),
            done_bytes: std::sync::atomic::AtomicU64::new(0),
            cache_hits: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    fn advance(&self, bytes: u64, cache_hit: bool) {
        use std::sync::atomic::Ordering;
        self.done_objects.fetch_add(1, Ordering::Relaxed);
        self.done_bytes.fetch_add(bytes, Ordering::Relaxed);
        if cache_hit {
            self.cache_hits.fetch_add(1, Ordering::Relaxed);
        }
        self.emit("downloading");
    }

    fn emit(&self, phase: &str) {
        use std::sync::atomic::Ordering;
        crate::sync::emit_e2ee_restore_progress(
            phase,
            self.done_objects.load(Ordering::Relaxed),
            self.total_objects,
            self.done_bytes.load(Ordering::Relaxed),
            self.cache_hits.load(Ordering::Relaxed),
        );
    }
}

fn is_safe_restore_cache_component(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn is_valid_restore_object_id(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

fn restore_cache_path(path: &std::path::Path) -> Option<std::path::PathBuf> {
    let name = path.file_name()?.to_string_lossy();
    Some(path.with_file_name(format!("{name}.tmp-{}", uuid::Uuid::new_v4())))
}

fn prune_restore_cache(
    user_cache: &std::path::Path,
    current_manifest_id: &str,
    current_key_version: &str,
) {
    let Ok(entries) = std::fs::read_dir(user_cache) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if entry.file_name().to_string_lossy() == current_manifest_id {
            continue;
        }
        let _ = if path.is_dir() {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        };
    }
    let manifest_dir = user_cache.join(current_manifest_id);
    let Ok(entries) = std::fs::read_dir(&manifest_dir) else {
        return;
    };
    for entry in entries.flatten() {
        if entry.file_name().to_string_lossy() == current_key_version {
            continue;
        }
        let path = entry.path();
        let _ = if path.is_dir() {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        };
    }
}

fn write_restore_cache_object(
    path: &std::path::Path,
    sealed: &[u8],
) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temporary = restore_cache_path(path).ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid cache path")
    })?;
    std::fs::write(&temporary, sealed)?;
    match std::fs::rename(&temporary, path) {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = std::fs::remove_file(&temporary);
            Err(error)
        }
    }
}

async fn download_restore_object(
    db: &sqlx::SqlitePool,
    key_version: u32,
    root: &e2ee::AccountRootKey,
    object_id: &str,
    cache_dir: Option<&std::path::Path>,
) -> Result<(Vec<u8>, u64, bool), ApiError> {
    if !is_valid_restore_object_id(object_id) {
        return Err(crypto_error("无效的加密对象 ID"));
    }
    let cache_path = cache_dir.map(|dir| dir.join(format!("{object_id}.obj")));
    if let Some(path) = cache_path.as_deref() {
        if let Ok(sealed) = std::fs::read(path) {
            if let Ok(plaintext) = e2ee::decrypt_object(root, key_version, object_id, &sealed) {
                return Ok((plaintext, sealed.len() as u64, true));
            }
            let _ = std::fs::remove_file(path);
        }
    }
    let path = format!("api/e2ee/objects/{object_id}");
    let sealed = e2ee_raw_request(db, reqwest::Method::GET, &path, None).await?;
    let plaintext = e2ee::decrypt_object(root, key_version, object_id, &sealed)
        .map_err(crypto_error)?;
    if let Some(path) = cache_path.as_deref() {
        if let Err(error) = write_restore_cache_object(path, &sealed) {
            tracing::warn!(%error, "E2EE restore cache write failed; continuing without resume for this object");
        }
    }
    Ok((plaintext, sealed.len() as u64, false))
}

async fn download_restore_chunks(
    db: &sqlx::SqlitePool,
    key_version: u32,
    root: &e2ee::AccountRootKey,
    object_ids: &[String],
    cache_dir: Option<&std::path::Path>,
    progress: &RestoreProgress,
) -> Result<(Vec<u8>, usize), ApiError> {
    let mut out = Vec::new();
    for id in object_ids {
        let (bytes, sealed_bytes, cache_hit) =
            download_restore_object(db, key_version, root, id, cache_dir).await?;
        out.extend(bytes);
        progress.advance(sealed_bytes, cache_hit);
    }
    Ok((out, object_ids.len()))
}

/// Decrypt and assemble one snapshot blob directly to disk. Unlike
/// `download_chunks`, this never holds the whole file in memory; large
/// attachments are therefore limited only by the account quota.
async fn restore_blob_to_store(
    db: &sqlx::SqlitePool,
    app_data_dir: &std::path::Path,
    key_version: u32,
    root: &e2ee::AccountRootKey,
    hash: &str,
    ext: &str,
    object_ids: &[String],
    cache_dir: Option<&std::path::Path>,
    progress: &RestoreProgress,
) -> Result<(), ApiError> {
    if !is_blob_hash(hash) || !is_safe_blob_ext(ext) {
        return Err(crypto_error("快照中的附件路径不合法"));
    }
    let destination = crate::file_store::blob_path(app_data_dir, hash, ext);
    if destination.exists() {
        for _ in object_ids {
            progress.advance(0, true);
        }
        return Ok(());
    }
    let temp_dir = app_data_dir.join("e2ee_blob_restore");
    std::fs::create_dir_all(&temp_dir)
        .map_err(|e| crypto_error(format!("创建附件恢复临时目录失败: {e}")))?;
    let temp_path = temp_dir.join(format!("{hash}.{ext}.part"));
    let mut file = std::fs::File::create(&temp_path)
        .map_err(|e| crypto_error(format!("创建附件恢复文件失败: {e}")))?;
    for object_id in object_ids {
        let (bytes, sealed_bytes, cache_hit) =
            download_restore_object(db, key_version, root, object_id, cache_dir).await?;
        file.write_all(&bytes)
            .map_err(|e| crypto_error(format!("写入附件恢复文件失败: {e}")))?;
        progress.advance(sealed_bytes, cache_hit);
    }
    file.flush()
        .map_err(|e| crypto_error(format!("刷新附件恢复文件失败: {e}")))?;
    drop(file);
    let got = read_file_hash(&temp_path).await?;
    if got != hash {
        let _ = std::fs::remove_file(&temp_path);
        return Err(crypto_error("恢复的 blob 校验失败"));
    }
    if let Some(parent) = destination.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| crypto_error(format!("创建附件目录失败: {e}")))?;
    }
    if destination.exists() {
        let _ = std::fs::remove_file(&temp_path);
    } else {
        std::fs::rename(&temp_path, &destination)
            .map_err(|e| crypto_error(format!("保存附件失败: {e}")))?;
    }
    let _ = std::fs::remove_dir(&temp_dir);
    Ok(())
}

async fn restore_latest_snapshot_inner(
    state: &AppState,
    sync_state: &crate::commands::sync::SyncState,
    force: bool,
) -> Result<E2eeRestoreResult, ApiError> {
    let db = &state.db;
    crate::sync::emit_e2ee_restore_progress("preparing", 0, 0, 0, 0);
    let (root, key_version) = load_root_key(db).await?;
    let latest = api_json(
        db,
        reqwest::Method::GET,
        "api/e2ee/manifests/latest",
        None,
    )
    .await?;
    let manifest_id = latest
        .get("manifest_id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| crypto_error("云端没有可恢复的 E2EE 快照"))?
        .to_string();
    let ciphertext = latest
        .get("ciphertext")
        .and_then(|v| v.as_str())
        .ok_or_else(|| crypto_error("manifest 缺少密文"))?;
    let cipher_bytes = base64::engine::general_purpose::STANDARD
        .decode(ciphertext.as_bytes())
        .map_err(|_| crypto_error("manifest 密文格式错误"))?;
    let manifest_plain = e2ee::decrypt_object(&root, key_version, &manifest_id, &cipher_bytes)
        .map_err(crypto_error)?;
    let manifest: SnapshotManifest = serde_json::from_slice(&manifest_plain)
        .map_err(|e| crypto_error(format!("解析 E2EE manifest 失败: {e}")))?;
    if manifest.format != "siku-e2ee-snapshot-v1" {
        return Err(crypto_error("不支持的 E2EE 快照格式"));
    }
    if manifest.key_version != key_version {
        return Err(crypto_error("快照密钥版本与本机不匹配"));
    }

    if !force {
        let tables: Vec<&str> = crate::core::db::CORE_SYNC_TABLES
            .iter()
            .chain(crate::core::db::OPTIONAL_SYNC_TABLES.iter())
            .copied()
            .collect();
        let current = crate::sync::crdt::export_full_snapshot(db, &tables)
            .await
            .map_err(|e| crypto_error(e.to_string()))?;
        if !current.is_empty() {
            return Err(crypto_error(
                "本机已有数据；如需继续下载云端数据，请勾选“本机已有数据时仍然继续”后重试",
            ));
        }
    }

    let total_objects = manifest.database.objects.len()
        + manifest
            .blobs
            .iter()
            .map(|blob| blob.objects.len())
            .sum::<usize>();
    let user_id = current_user_id(db).await?;
    let key_version_text = key_version.to_string();
    let user_cache = state
        .app_data_dir
        .join("e2ee_restore_cache")
        .join(&user_id);
    let cache_dir = if is_safe_restore_cache_component(&user_id)
        && is_safe_restore_cache_component(&manifest_id)
    {
        prune_restore_cache(&user_cache, &manifest_id, &key_version_text);
        Some(
            user_cache
                .join(&manifest_id)
                .join(&key_version_text),
        )
    } else {
        None
    };
    let progress = RestoreProgress::new(total_objects);

    let (compressed_db, mut downloads) = download_restore_chunks(
        db,
        key_version,
        &root,
        &manifest.database.objects,
        cache_dir.as_deref(),
        &progress,
    )
    .await?;
    let mut decoder = flate2::read::ZlibDecoder::new(&compressed_db[..]);
    let mut json = Vec::new();
    std::io::Read::read_to_end(&mut decoder, &mut json)
        .map_err(|e| crypto_error(format!("解压快照失败: {e}")))?;
    let statements: Vec<String> =
        serde_json::from_slice(&json).map_err(|e| crypto_error(format!("解析快照语句失败: {e}")))?;

    let mut blob_count = 0usize;
    for blob in &manifest.blobs {
        restore_blob_to_store(
            db,
            &state.app_data_dir,
            key_version,
            &root,
            &blob.hash,
            &blob.ext,
            &blob.objects,
            cache_dir.as_deref(),
            &progress,
        )
        .await?;
        downloads += blob.objects.len();
        blob_count += 1;
    }
    progress.emit("applying");
    let statement_count = statements.len() as u64;
    let applied = crate::sync::crdt::apply_full_snapshot_restore(db, &statements)
        .await
        .map_err(|e| crypto_error(e.to_string()))?;
    if applied > 0 {
        crate::sync::emit_remote_applied(applied as i64);
    }
    set_setting(db, E2EE_STATE_SETTING, "active").await?;
    set_setting(db, E2EE_SNAPSHOT_READY_SETTING, "1").await?;
    if let Some(cache_dir) = &cache_dir {
        if let Err(error) = std::fs::remove_dir_all(cache_dir) {
            if error.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(%error, "E2EE restore cache cleanup failed");
            }
        }
    }
    resume_auto_sync(db, sync_state, state).await;
    progress.emit("done");
    Ok(E2eeRestoreResult {
        manifest_id,
        applied_statements: statement_count,
        applied_rows: applied,
        blob_count,
        object_downloads: downloads,
    })
}

#[tauri::command]
pub async fn e2ee_restore_latest_snapshot(
    state: State<'_, AppState>,
    sync_state: State<'_, crate::commands::sync::SyncState>,
    force: bool,
) -> Result<E2eeRestoreResult, ApiError> {
    let _guard = state
        .e2ee_restore_lock
        .try_lock()
        .map_err(|_| crypto_error("云端数据正在下载中，请等待当前任务完成"))?;
    let app_state: &AppState = &state;
    let sync_ref: &crate::commands::sync::SyncState = &sync_state;
    match restore_latest_snapshot_inner(app_state, sync_ref, force).await {
        Ok(result) => Ok(result),
        Err(error) => {
            crate::sync::emit_e2ee_restore_progress("error", 0, 0, 0, 0);
            Err(error)
        }
    }
}

#[derive(Debug, Serialize)]
pub struct E2eeBootstrapResult {
    pub recovery_code: String,
    pub state: String,
    pub key_version: u32,
    pub fingerprint: String,
}

#[tauri::command]
pub async fn e2ee_bootstrap(
    state: State<'_, AppState>,
    sync_state: State<'_, crate::commands::sync::SyncState>,
) -> Result<E2eeBootstrapResult, ApiError> {
    let db = &state.db;
    let status = fetch_status(db).await?;
    if status.state != "none" && status.state != "required" {
        return Err(crypto_error("该账号已经初始化端到端加密，请使用解锁或恢复流程"));
    }
    secret_store::backend_available().map_err(crypto_error)?;
    let user_id = current_user_id(db).await?;
    let key_version = 1u32;

    let root = e2ee::AccountRootKey::generate();
    let recovery = e2ee::RecoverySecret::generate();
    let device = e2ee::DeviceKeypair::generate();
    let recovery_code = e2ee::encode_recovery_code(&recovery);
    let recovery_wrap = e2ee::wrap_root_key_with_recovery(&root, &recovery, &user_id, key_version)
        .map_err(crypto_error)?;
    let target = e2ee::DeviceTarget::from_bytes(device.public_bytes());
    let device_wrap = e2ee::wrap_root_key_for_device(&root, &target, &user_id, key_version)
        .map_err(crypto_error)?;

    let body = json!({
        "key_version": key_version,
        "fingerprint": root.fingerprint(),
        "device_public_key": base64::engine::general_purpose::STANDARD.encode(device.public_bytes()),
        "recovery_wrap": recovery_wrap,
        "device_wrap": device_wrap,
    });
    let _ = api_json(db, reqwest::Method::POST, "api/e2ee/bootstrap", Some(body)).await?;
    // Keep the recovery phrase only until the user confirms it was saved. It
    // is never sent to the relay and is cleared after the initial snapshot is
    // published.
    let pending_recovery = secret_store::encode(
        &user_id,
        SecretKind::PendingRecoveryCode,
        recovery_code.as_bytes(),
    )
    .map_err(crypto_error)?;
    set_setting(db, E2EE_PENDING_RECOVERY_SETTING, &pending_recovery).await?;

    store_identity(
        db,
        &user_id,
        key_version,
        &root.fingerprint(),
        &device,
        &device_wrap,
        "pending",
    )
    .await?;
    if let Err(error) = roster_replace_with_current(db, &root, key_version).await {
        tracing::warn!(%error, "device roster upload failed during bootstrap");
    }
    // The legacy sync transport cannot be used by an E2EE account. Stop it
    // before the front-end shows the recovery code.
    let _ = settings_service::set_device_setting(
        db,
        crate::sync::onboarding::ACCOUNT_SYNC_KEY_SETTING,
        "",
    )
    .await;
    crate::commands::sync::stop_all_sync(&sync_state).await;
    clear_legacy_sync_transport_state(db).await;
    Ok(E2eeBootstrapResult {
        recovery_code,
        state: "pending".to_string(),
        key_version,
        fingerprint: root.fingerprint(),
    })
}

#[derive(Debug, Serialize)]
pub struct E2eeRecoveryResult {
    pub state: String,
    pub key_version: u32,
    pub fingerprint: String,
}

#[tauri::command]
pub async fn e2ee_recover_with_code(
    state: State<'_, AppState>,
    recovery_code: String,
) -> Result<E2eeRecoveryResult, ApiError> {
    let db = &state.db;
    secret_store::backend_available().map_err(crypto_error)?;
    let user_id = current_user_id(db).await?;
    let bundle = fetch_key_bundle(db).await?;
    let recovery = e2ee::decode_recovery_code(&recovery_code).map_err(crypto_error)?;
    let normalized_recovery_code = e2ee::encode_recovery_code(&recovery);
    let recovered_state = bundle.account.state.clone();
    let root = e2ee::unwrap_root_key_with_recovery(
        &bundle.recovery_wrap,
        &recovery,
        &user_id,
        bundle.account.key_version,
    )
    .map_err(crypto_error)?;
    let device = match load_device_keypair(db).await {
        Ok(kp) => kp,
        Err(_) => e2ee::DeviceKeypair::generate(),
    };
    let target = e2ee::DeviceTarget::from_bytes(device.public_bytes());
    let wrap =
        e2ee::wrap_root_key_for_device(&root, &target, &user_id, bundle.account.key_version)
            .map_err(crypto_error)?;
    let _ = api_json(
        db,
        reqwest::Method::POST,
        "api/e2ee/recover",
        Some(json!({
            "device_public_key": base64::engine::general_purpose::STANDARD.encode(device.public_bytes()),
            "device_wrap": wrap,
        })),
    )
    .await?;
    store_identity(
        db,
        &user_id,
        bundle.account.key_version,
        &bundle.account.fingerprint,
        &device,
        &wrap,
        &bundle.account.state,
    )
    .await?;
    if recovered_state == "pending" {
        // A device recovered before activation needs the recovery phrase again
        // in order to confirm and publish the first snapshot. Keep it in the
        // same encrypted pending slot used by a normal bootstrap.
        let pending_code = secret_store::encode(
            &user_id,
            SecretKind::PendingRecoveryCode,
            normalized_recovery_code.as_bytes(),
        )
        .map_err(crypto_error)?;
        set_setting(db, E2EE_PENDING_RECOVERY_SETTING, &pending_code).await?;
    }
    if let Err(error) = roster_add_device(
        db,
        &root,
        bundle.account.key_version,
        RosterDevice {
            device_id: crate::sync::onboarding::ensure_device_id(db)
                .await
                .map_err(|e| crypto_error(e.to_string()))?,
            public_key: local_device_public(db).await?,
        },
    )
    .await
    {
        tracing::warn!(%error, "device roster update failed during recovery");
    }
    Ok(E2eeRecoveryResult {
        state: bundle.account.state,
        key_version: bundle.account.key_version,
        fingerprint: bundle.account.fingerprint,
    })
}

#[derive(Debug, Serialize)]
pub struct E2eeRecoveryCodePreview {
    pub recovery_code: String,
}

/// Create a replacement recovery code and keep it local until the user
/// confirms it was saved. The server still holds the old wrapper until
/// `e2ee_commit_recovery_code` succeeds, so merely preparing a new code does
/// not invalidate the old one.
#[tauri::command]
pub async fn e2ee_prepare_recovery_code(
    state: State<'_, AppState>,
) -> Result<E2eeRecoveryCodePreview, ApiError> {
    let db = &state.db;
    let status = fetch_status(db).await?;
    if status.state != "active" {
        return Err(crypto_error("只有已激活的 E2EE 账号可以重新生成恢复码"));
    }
    secret_store::backend_available().map_err(crypto_error)?;
    let user_id = current_user_id(db).await?;
    let (root, key_version) = load_root_key(db).await?;
    let recovery = e2ee::RecoverySecret::generate();
    let code = e2ee::encode_recovery_code(&recovery);
    let wrap = e2ee::wrap_root_key_with_recovery(&root, &recovery, &user_id, key_version)
        .map_err(crypto_error)?;
    set_setting(
        db,
        E2EE_PENDING_RECOVERY_WRAP_SETTING,
        &serde_json::to_string(&wrap).map_err(|e| crypto_error(e.to_string()))?,
    )
    .await?;
    let pending_recovery = secret_store::encode(
        &user_id,
        SecretKind::PendingRecoveryCode,
        code.as_bytes(),
    )
    .map_err(crypto_error)?;
    set_setting(db, E2EE_PENDING_RECOVERY_SETTING, &pending_recovery).await?;
    Ok(E2eeRecoveryCodePreview { recovery_code: code })
}

#[tauri::command]
pub async fn e2ee_commit_recovery_code(
    state: State<'_, AppState>,
    confirmed: bool,
) -> Result<(), ApiError> {
    if !confirmed {
        return Err(crypto_error("请先确认已保存新的恢复码"));
    }
    let db = &state.db;
    let status = fetch_status(db).await?;
    if status.state != "active" {
        return Err(crypto_error("只有已激活的 E2EE 账号可以更新恢复码"));
    }
    let raw_wrap = get_setting(db, E2EE_PENDING_RECOVERY_WRAP_SETTING)
        .await?
        .filter(|s| !s.is_empty())
        .ok_or_else(|| crypto_error("没有待生效的恢复码"))?;
    let wrap: e2ee::RecoveryKeyWrap = serde_json::from_str(&raw_wrap)
        .map_err(|e| crypto_error(format!("待生效恢复码格式错误: {e}")))?;
    let _ = api_json(
        db,
        reqwest::Method::PUT,
        "api/e2ee/recovery-wrap",
        Some(json!({ "recovery_wrap": wrap })),
    )
    .await?;
    clear_pending_recovery_code(db).await;
    set_setting(db, E2EE_PENDING_RECOVERY_WRAP_SETTING, "").await?;
    let _ = set_setting(db, E2EE_RECOVERY_UPDATED_SETTING, &crate::core::time::now_iso()).await;
    Ok(())
}

#[derive(Debug, Serialize)]
pub struct E2eeSasCandidate {
    pub device_id: String,
    pub sas: String,
}

#[derive(Debug, Serialize)]
pub struct E2eeEnrollmentBeginResult {
    pub request_id: String,
    pub nonce: String,
    pub device_public_key: String,
    pub expires_at: u64,
    pub sas_candidates: Vec<E2eeSasCandidate>,
}

#[tauri::command]
pub async fn e2ee_begin_enrollment(
    state: State<'_, AppState>,
) -> Result<E2eeEnrollmentBeginResult, ApiError> {
    let db = &state.db;
    let user_id = current_user_id(db).await?;
    if load_device_wrap(db).await.is_ok() {
        return Err(crypto_error("本机已经拥有 E2EE 设备授权"));
    }
    secret_store::backend_available().map_err(crypto_error)?;
    let device = match load_device_keypair(db).await {
        Ok(kp) => kp,
        Err(_) => e2ee::DeviceKeypair::generate(),
    };
    let device_secret = secret_store::encode(
        &user_id,
        SecretKind::DeviceSecret,
        &device.secret_bytes(),
    )
    .map_err(crypto_error)?;
    set_setting(db, E2EE_DEVICE_SECRET_SETTING, &device_secret).await?;
    set_setting(
        db,
        E2EE_DEVICE_PUBLIC_SETTING,
        &base64::engine::general_purpose::STANDARD.encode(device.public_bytes()),
    )
    .await?;
    let public = device.public_bytes();
    let begin = api_json(
        db,
        reqwest::Method::POST,
        "api/e2ee/enroll/begin",
        Some(json!({
            "device_public_key": base64::engine::general_purpose::STANDARD.encode(public),
        })),
    )
    .await?;
    let request_id = begin
        .get("id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| crypto_error("加入请求响应缺少 id"))?
        .to_string();
    let nonce = begin
        .get("nonce")
        .and_then(|v| v.as_str())
        .ok_or_else(|| crypto_error("加入请求响应缺少 nonce"))?
        .to_string();
    let expires_at = begin.get("expires_at").and_then(|v| v.as_u64()).unwrap_or(0);
    let bundle = fetch_key_bundle(db).await?;
    let sas_candidates = bundle
        .devices
        .iter()
        .filter(|d| d.has_wrap && !d.revoked)
        .map(|d| {
            let other = base64::engine::general_purpose::STANDARD
                .decode(d.public_key.as_bytes())
                .ok()
                .and_then(|b| <[u8; 32]>::try_from(b).ok());
            let sas = other
                .map(|other| e2ee::device_pairing_sas(&user_id, &public, &other, nonce.as_bytes()))
                .unwrap_or_default();
            E2eeSasCandidate {
                device_id: d.device_id.clone(),
                sas,
            }
        })
        .collect();
    Ok(E2eeEnrollmentBeginResult {
        request_id,
        nonce,
        device_public_key: base64::engine::general_purpose::STANDARD.encode(public),
        expires_at,
        sas_candidates,
    })
}

#[derive(Debug, Serialize)]
pub struct E2eePendingEnrollment {
    pub request_id: String,
    pub device_id: String,
    pub device_public_key: String,
    pub nonce: String,
    pub sas: String,
    pub created_at: u64,
    pub expires_at: u64,
}

#[tauri::command]
pub async fn e2ee_pending_enrollments(
    state: State<'_, AppState>,
) -> Result<Vec<E2eePendingEnrollment>, ApiError> {
    let db = &state.db;
    let user_id = current_user_id(db).await?;
    let local_public = local_device_public(db).await?;
    let local_public_bytes: [u8; 32] = base64::engine::general_purpose::STANDARD
        .decode(local_public.as_bytes())
        .map_err(|_| crypto_error("本机设备公钥格式错误"))?
        .try_into()
        .map_err(|_| crypto_error("本机设备公钥长度错误"))?;
    let v = api_json(db, reqwest::Method::GET, "api/e2ee/enroll/pending", None).await?;
    let requests: Vec<ServerEnrollRequest> =
        serde_json::from_value(v).map_err(|e| crypto_error(format!("解析加入请求失败: {e}")))?;
    let mut out = Vec::new();
    for req in requests {
        let new_public = base64::engine::general_purpose::STANDARD
            .decode(req.device_public_key.as_bytes())
            .ok()
            .and_then(|b| <[u8; 32]>::try_from(b).ok());
        let Some(new_public) = new_public else {
            continue;
        };
        let sas = e2ee::device_pairing_sas(
            &user_id,
            &local_public_bytes,
            &new_public,
            req.nonce.as_bytes(),
        );
        out.push(E2eePendingEnrollment {
            request_id: req.id,
            device_id: req.device_id,
            device_public_key: req.device_public_key,
            nonce: req.nonce,
            sas,
            created_at: req.created_at,
            expires_at: req.expires_at,
        });
    }
    Ok(out)
}

#[tauri::command]
pub async fn e2ee_approve_enrollment(
    state: State<'_, AppState>,
    request_id: String,
) -> Result<(), ApiError> {
    let db = &state.db;
    let user_id = current_user_id(db).await?;
    let pending = api_json(db, reqwest::Method::GET, "api/e2ee/enroll/pending", None).await?;
    let requests: Vec<ServerEnrollRequest> =
        serde_json::from_value(pending).map_err(|e| crypto_error(format!("解析加入请求失败: {e}")))?;
    let req = requests
        .into_iter()
        .find(|r| r.id == request_id)
        .ok_or_else(|| crypto_error("加入请求不存在或已过期"))?;
    let target_bytes: [u8; 32] = base64::engine::general_purpose::STANDARD
        .decode(req.device_public_key.as_bytes())
        .map_err(|_| crypto_error("新设备公钥格式错误"))?
        .try_into()
        .map_err(|_| crypto_error("新设备公钥长度错误"))?;
    let keypair = load_device_keypair(db).await?;
    let wrap = load_device_wrap(db).await?;
    let key_version = get_setting(db, E2EE_KEY_VERSION_SETTING)
        .await?
        .and_then(|v| v.parse::<u32>().ok())
        .ok_or_else(|| crypto_error("缺少 E2EE 密钥版本"))?;
    let root = e2ee::unwrap_root_key_for_device(&wrap, &keypair, &user_id, key_version)
        .map_err(crypto_error)?;
    let target = e2ee::DeviceTarget::from_bytes(target_bytes);
    let device_wrap = e2ee::wrap_root_key_for_device(&root, &target, &user_id, key_version)
        .map_err(crypto_error)?;
    let _ = api_json(
        db,
        reqwest::Method::POST,
        &format!("api/e2ee/enroll/{request_id}/approve"),
        Some(json!({ "device_wrap": device_wrap })),
    )
    .await?;
    if let Err(error) = roster_add_device(
        db,
        &root,
        key_version,
        RosterDevice {
            device_id: req.device_id.clone(),
            public_key: req.device_public_key.clone(),
        },
    )
    .await
    {
        tracing::warn!(%error, "device roster update failed after approving a device");
    }
    Ok(())
}

#[derive(Debug, Serialize)]
pub struct E2eeEnrollmentStatus {
    pub status: String,
    pub local_ready: bool,
}

#[tauri::command]
pub async fn e2ee_enrollment_status(
    state: State<'_, AppState>,
    request_id: String,
) -> Result<E2eeEnrollmentStatus, ApiError> {
    let db = &state.db;
    let v = api_json(
        db,
        reqwest::Method::GET,
        &format!("api/e2ee/enroll/{request_id}/status"),
        None,
    )
    .await?;
    let req: ServerEnrollRequest =
        serde_json::from_value(v).map_err(|e| crypto_error(format!("解析加入状态失败: {e}")))?;
    if req.status == "approved" && req.wrap.is_some() {
        let bundle = fetch_key_bundle(db).await?;
        let Some(wrap) = bundle.device_wrap else {
            return Err(crypto_error("设备已批准但云端未返回设备密钥包装"));
        };
        let user_id = current_user_id(db).await?;
        let device = load_device_keypair(db).await?;
        store_identity(
            db,
            &user_id,
            bundle.account.key_version,
            &bundle.account.fingerprint,
            &device,
            &wrap,
            &bundle.account.state,
        )
        .await?;
    }
    Ok(E2eeEnrollmentStatus {
        status: req.status,
        local_ready: local_key_ready(db).await,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::db::{tests::connect_with_crsqlite, SCHEMA_INIT_SQL};

    #[test]
    fn manifest_refs_include_active_and_retired_blobs() {
        let manifest = serde_json::json!({
            "format": "siku-e2ee-snapshot-v1",
            "key_version": 1,
            "database": { "objects": ["aa"] },
            "blobs": [
                { "hash": "h1", "ext": "pdf", "objects": ["bb", "bb"] }
            ],
            "retired_blobs": [
                { "hash": "h2", "ext": "png", "objects": ["cc"] }
            ]
        });
        let ids = manifest_object_ids(&manifest).unwrap();
        assert_eq!(ids, vec!["aa".to_string(), "bb".to_string(), "cc".to_string()]);
    }

    #[test]
    fn blob_resume_markers_are_key_version_scoped() {
        assert_eq!(
            blob_marker_key(CLOUD_BLOB_UPLOAD_PREFIX, 2, "abc"),
            "sync.e2ee.blob_upload.2.abc"
        );
        assert_ne!(
            blob_marker_key(CLOUD_BLOB_UPLOAD_PREFIX, 1, "abc"),
            blob_marker_key(CLOUD_BLOB_UPLOAD_PREFIX, 2, "abc")
        );
    }

    #[test]
    fn client_retires_legacy_state() {
        assert!(client_requires_e2ee());
        assert_eq!(effective_client_e2ee_state("none"), "required");
        assert_eq!(effective_client_e2ee_state(""), "required");
        assert_eq!(effective_client_e2ee_state("pending"), "pending");
        assert_eq!(effective_client_e2ee_state("active"), "active");
        assert_eq!(effective_client_e2ee_state("required"), "required");
    }

    #[tokio::test]
    async fn clears_legacy_outbox_and_sync_progress() -> anyhow::Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "siku-e2ee-clear-legacy-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        let db = connect_with_crsqlite(&dir.join("test.db")).await?;
        sqlx::query(SCHEMA_INIT_SQL).execute(&db).await?;

        sqlx::query(
            "INSERT INTO sync_outbox (id, to_device_id, ciphertext, nonce, ttl_seconds, created_at) \
             VALUES ('old-outbox', 'device-a', 'cipher', 'nonce', 3600, '2026-01-01T00:00:00Z')",
        )
        .execute(&db)
        .await?;
        for key in [
            "sync.cursor.sent.peer-a",
            "sync.cursor.applied.account.device-a",
            "sync.snapshot.sent.peer-a",
            "sync.snapshot.db_version",
            "sync.snapshot.at",
            "account.e2ee.state",
        ] {
            settings_service::set_device_setting(&db, key, "value")
                .await
                .map_err(anyhow::Error::msg)?;
        }

        clear_legacy_sync_transport_state(&db).await;

        let remaining: (i64,) = sqlx::query_as("SELECT count(*) FROM sync_outbox")
            .fetch_one(&db)
            .await?;
        assert_eq!(remaining.0, 0, "legacy outbox rows must be removed");
        for key in [
            "sync.cursor.sent.peer-a",
            "sync.cursor.applied.account.device-a",
            "sync.snapshot.sent.peer-a",
            "sync.snapshot.db_version",
            "sync.snapshot.at",
        ] {
            assert!(
                settings_service::get_device_setting(&db, key)
                    .await
                    .map_err(anyhow::Error::msg)?
                    .is_none(),
                "{key} must be cleared"
            );
        }
        assert_eq!(
            settings_service::get_device_setting(&db, "account.e2ee.state")
                .await
                .map_err(anyhow::Error::msg)?,
            Some("value".to_string()),
            "non-legacy settings must be preserved"
        );

        sqlx::query("SELECT crsql_finalize()").execute(&db).await?;
        db.close().await;
        let _ = std::fs::remove_dir_all(dir);
        Ok(())
    }
    #[test]
    fn device_roster_encryption_roundtrip() {
        let root = e2ee::AccountRootKey::generate();
        let roster = DeviceRoster {
            version: 1,
            key_version: 1,
            devices: vec![RosterDevice {
                device_id: "device-a".to_string(),
                public_key: base64::engine::general_purpose::STANDARD.encode([3u8; 32]),
            }],
        };
        validate_roster(&roster, 1).unwrap();
        let plaintext = serde_json::to_vec(&roster).unwrap();
        let sealed =
            e2ee::encrypt_object(&root, 1, E2EE_ROSTER_OBJECT_ID, &plaintext).unwrap();
        let opened = e2ee::decrypt_object(&root, 1, E2EE_ROSTER_OBJECT_ID, &sealed).unwrap();
        let parsed: DeviceRoster = serde_json::from_slice(&opened).unwrap();
        assert_eq!(parsed.devices[0].device_id, "device-a");
        assert_eq!(parsed.devices[0].public_key, roster.devices[0].public_key);
    }

    #[test]
    fn restore_cache_prunes_stale_manifests_and_key_versions() {
        let root = std::env::temp_dir().join(format!(
            "siku-restore-cache-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let current_key = root.join("manifest-a").join("1");
        let other_key = root.join("manifest-a").join("2");
        let other_manifest = root.join("manifest-b").join("1");
        for dir in [&current_key, &other_key, &other_manifest] {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join("cached.obj"), b"cached").unwrap();
        }
        prune_restore_cache(&root, "manifest-a", "1");
        assert!(current_key.join("cached.obj").exists());
        assert!(!other_key.exists());
        assert!(!other_manifest.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn restore_cache_write_is_atomic_and_readable() {
        let root = std::env::temp_dir().join(format!(
            "siku-restore-cache-write-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let path = root.join("object.obj");
        write_restore_cache_object(&path, b"sealed-bytes").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"sealed-bytes");
        let leftovers: Vec<_> = std::fs::read_dir(&root)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

}
