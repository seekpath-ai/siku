use crate::core::settings_service;
use crate::sync::onboarding::ensure_device_id;
use crate::AppState;
use serde::{Deserialize, Serialize};
use std::time::Duration;
use tauri::State;
use tracing::info;

use super::api_error::{ApiError, ApiErrorKind};

// ── Account state persisted in the global settings table ──────────────────

pub const ACCOUNT_RELAY_URL_KEY: &str = "account.relay_url";
pub const ACCOUNT_TOKEN_KEY: &str = "account.token";
pub const ACCOUNT_REFRESH_TOKEN_KEY: &str = "account.refresh_token";
pub const ACCOUNT_USER_ID_KEY: &str = "account.user_id";
pub const ACCOUNT_EMAIL_KEY: &str = "account.email";
pub const ACCOUNT_DEVICE_NAME_KEY: &str = "account.device_name";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthInfo {
    pub access_token: String,
    pub user_id: String,
    pub email: String,
    pub device_id: String,
    /// "none" while the account still uses the legacy relay sync key,
    /// "pending" after E2EE bootstrap, "active" after the encrypted snapshot
    /// is committed and the server key is removed.
    #[serde(default)]
    pub e2ee_state: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceRow {
    pub device_id: String,
    pub name: String,
    /// Live presence from the relay room membership (added in device_list).
    #[serde(default)]
    pub online: bool,
    #[serde(default)]
    pub last_seen_at: Option<String>,
    /// Absent from older relays; `Some(false)` means login-only.
    #[serde(default)]
    pub e2ee_has_wrap: Option<bool>,
    #[serde(default)]
    pub e2ee_revoked: Option<bool>,
}

async fn http_post_json<T: Serialize, R: for<'de> Deserialize<'de>>(
    base_url: &str,
    path: &str,
    body: &T,
    bearer: Option<&str>,
) -> Result<R, String> {
    let base_url = crate::sync::onboarding::normalize_http_base(base_url);
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .build()
        .map_err(|e| format!("http client: {e}"))?;
    let mut req = client.post(format!("{}/{}", base_url.trim_end_matches('/'), path)).json(body);
    if let Some(token) = bearer {
        req = req.header("Authorization", format!("Bearer {token}"));
    }
    let resp = req
        .send()
        .await
        .map_err(|e| ApiError::from_reqwest(&e).message)?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        let code = status.as_u16();
        if code == 401 {
            return Err("登录已过期，请重新登录".to_string());
        }
        if (500..=599).contains(&code) {
            return Err(format!("云端服务暂时异常（HTTP {code}）"));
        }
        // 4xx bodies carry actionable relay messages (invalid code, 账号不存在,
        // device_conflict:…, 邮件服务未配置) used by the login fallbacks.
        return Err(format!("{}: {}", status, text.chars().take(200).collect::<String>()));
    }
    serde_json::from_str(&text).map_err(|e| format!("parse response: {e}"))
}

/// Decode the `exp` claim from a JWT without verifying the signature.
/// Returns the Unix timestamp, or None if the token is malformed.
fn decode_jwt_exp(token: &str) -> Option<i64> {
    let payload_b64 = token.split('.').nth(1)?;
    use base64::Engine as _;
    let padded = match payload_b64.len() % 4 {
        0 => payload_b64.to_string(),
        r => format!("{}{}", payload_b64, "=".repeat(4 - r)),
    };
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(padded)
        .ok()?;
    let claims: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    claims.get("exp")?.as_i64()
}

/// Clear locally stored account credentials.
pub async fn clear_account_credentials(db: &sqlx::SqlitePool) {
    let _ = settings_service::set_device_setting(db, ACCOUNT_TOKEN_KEY, "").await;
    let _ = settings_service::set_device_setting(db, ACCOUNT_REFRESH_TOKEN_KEY, "").await;
    let _ = settings_service::set_device_setting(db, ACCOUNT_USER_ID_KEY, "").await;
    let _ = settings_service::set_device_setting(db, ACCOUNT_EMAIL_KEY, "").await;
}

/// Refresh the access token using the stored refresh token.
/// On success returns the new access token and persists both tokens.
/// On definitive auth failure (invalid refresh token) it clears credentials.
pub async fn refresh_access_token(
    db: &sqlx::SqlitePool,
    relay_url: &str,
) -> Result<String, String> {
    let refresh_token = settings_service::get_device_setting(db, ACCOUNT_REFRESH_TOKEN_KEY)
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    if refresh_token.is_empty() {
        return Err("登录已过期，请重新登录".to_string());
    }

    let base_url = crate::sync::onboarding::normalize_http_base(relay_url);
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .build()
        .map_err(|e| format!("http client: {e}"))?;
    let resp = client
        .post(format!("{}/api/refresh", base_url.trim_end_matches('/')))
        .json(&serde_json::json!({ "refresh_token": refresh_token }))
        .send()
        .await
        .map_err(|e| format!("刷新登录状态失败：{}", ApiError::from_reqwest(&e).message))?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if status == reqwest::StatusCode::UNAUTHORIZED {
        clear_account_credentials(db).await;
        return Err("登录已过期，请重新登录".to_string());
    }
    if !status.is_success() {
        return Err(format!("刷新登录状态失败: {} {}", status, text.chars().take(200).collect::<String>()));
    }
    let json: serde_json::Value = serde_json::from_str(&text)
        .map_err(|e| format!("parse refresh response: {e}"))?;
    let access_token = json
        .get("access_token")
        .and_then(|v| v.as_str())
        .ok_or("refresh response missing access_token")?
        .to_string();
    let new_refresh_token = json
        .get("refresh_token")
        .and_then(|v| v.as_str())
        .unwrap_or(&refresh_token)
        .to_string();
    settings_service::set_device_setting(db, ACCOUNT_TOKEN_KEY, &access_token).await?;
    settings_service::set_device_setting(db, ACCOUNT_REFRESH_TOKEN_KEY, &new_refresh_token).await?;
    Ok(access_token)
}

/// Check whether the stored access token is expired or about to expire.
/// Returns true when there is a token and it is valid for at least 5 minutes.
pub async fn access_token_is_fresh(db: &sqlx::SqlitePool) -> bool {
    let token = settings_service::get_device_setting(db, ACCOUNT_TOKEN_KEY)
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    if token.is_empty() {
        return false;
    }
    let Some(exp) = decode_jwt_exp(&token) else {
        return false;
    };
    let now = chrono::Utc::now().timestamp();
    // Treat as stale if it expires within 5 minutes.
    exp > now + 300
}

/// Register a new account with a password — legacy path for self-hosted
/// relays without SMTP (the official relay registers implicitly at
/// code-login, see auth_login).
#[tauri::command]
pub async fn auth_register(
    _state: State<'_, AppState>,
    relay_url: String,
    email: String,
    password: String,
) -> Result<(), String> {
    http_post_json::<_, serde_json::Value>(
        &relay_url,
        "api/register",
        &serde_json::json!({ "email": email, "password": password }),
        None,
    )
    .await?;
    info!("account registered");
    Ok(())
}

/// Send an email verification code (login and registration share it).
#[tauri::command]
pub async fn auth_send_code(relay_url: String, email: String) -> Result<(), String> {
    http_post_json::<_, serde_json::Value>(
        &relay_url,
        "api/auth/code",
        &serde_json::json!({ "email": email }),
        None,
    )
    .await?;
    Ok(())
}

/// Log in and store the device token locally. `code` is the passwordless
/// credential: a valid code for a never-registered mailbox creates the
/// account implicitly (relay side). `password` is the legacy path for
/// self-hosted relays without SMTP. `transfer_device` retries a login after
/// the user confirmed the device-ownership conflict prompt.
#[tauri::command]
pub async fn auth_login(
    state: State<'_, AppState>,
    sync_state: State<'_, crate::commands::sync::SyncState>,
    app: tauri::AppHandle,
    relay_url: String,
    email: String,
    password: Option<String>,
    code: Option<String>,
    device_name: String,
    transfer_device: bool,
) -> Result<AuthInfo, String> {
    let device_id = ensure_device_id(&state.db).await.map_err(|e| e.to_string())?;
    let resp: serde_json::Value = http_post_json(
        &relay_url,
        "api/login",
        &serde_json::json!({
            "email": email,
            "password": password,
            "code": code,
            "device_id": device_id,
            "device_name": device_name,
            // This client line has retired the legacy server-key sync path.
            "client_requires_e2ee": true,
            "client_version": env!("CARGO_PKG_VERSION"),
            "transfer_device": transfer_device,
        }),
        None,
    )
    .await?;
    let access_token = resp
        .get("access_token")
        .and_then(|v| v.as_str())
        .ok_or("login response missing access_token")?
        .to_string();
    let refresh_token = resp
        .get("refresh_token")
        .and_then(|v| v.as_str())
        .ok_or("login response missing refresh_token")?
        .to_string();
    let user_id = resp
        .get("user_id")
        .and_then(|v| v.as_str())
        .ok_or("login response missing user_id")?
        .to_string();
    let server_e2ee_state = resp
        .get("e2ee_state")
        .and_then(|v| v.as_str())
        .unwrap_or("none")
        .to_string();
    // Upgraded clients retire the legacy server-key transport even before the
    // relay's global cutover switch is flipped. The server still serves old
    // clients; this client presents the account as `required` and clears the
    // server-issued key so no legacy mailbox sync can start.
    let e2ee_state = crate::commands::e2ee::effective_client_e2ee_state(&server_e2ee_state);

    // Persist account state in DEVICE-LOCAL settings: the `settings` table is
    // a syncable CRR, so storing the token / sync key there would replicate
    // credentials to every paired device and let last-writer-wins clobber
    // per-device secrets.
    let db = &state.db;
    settings_service::set_device_setting(db, ACCOUNT_RELAY_URL_KEY, &relay_url).await?;
    settings_service::set_device_setting(db, ACCOUNT_TOKEN_KEY, &access_token).await?;
    settings_service::set_device_setting(db, ACCOUNT_REFRESH_TOKEN_KEY, &refresh_token).await?;
    settings_service::set_device_setting(db, ACCOUNT_USER_ID_KEY, &user_id).await?;
    settings_service::set_device_setting(db, ACCOUNT_EMAIL_KEY, &email).await?;
    settings_service::set_device_setting(db, ACCOUNT_DEVICE_NAME_KEY, &device_name).await?;
    // E2EE local material is bound to the account id. If this login switches
    // accounts, drop the previous account's device key before storing the new
    // account state.
    let stored_e2ee_user = settings_service::get_device_setting(db, "account.e2ee.user_id")
        .await
        .ok()
        .flatten();
    if stored_e2ee_user.as_deref().is_some_and(|u| u != user_id) {
        crate::commands::e2ee::clear_local_e2ee_secrets(db).await;
    }
    settings_service::set_device_setting(
        db,
        crate::commands::e2ee::E2EE_STATE_SETTING,
        &e2ee_state,
    )
    .await?;
    // Account-level sync key issued by the server: same for every device,
    // lets this device decrypt mailbox messages without pairing. Stored
    // device-locally; distribution happens through login / pairing, never
    // through the synced settings table.
    if e2ee_state == "none" {
        if let Some(key) = resp.get("sync_key").and_then(|v| v.as_str()) {
            if !key.is_empty() {
                let _ = settings_service::set_device_setting(
                    db,
                    crate::sync::onboarding::ACCOUNT_SYNC_KEY_SETTING,
                    key,
                )
                .await;
            }
        }
    } else {
        // Never retain or use the legacy relay key for an E2EE account.
        let _ = settings_service::set_device_setting(
            db,
            crate::sync::onboarding::ACCOUNT_SYNC_KEY_SETTING,
            "",
        )
        .await;
        crate::commands::sync::stop_all_sync(&sync_state).await;
    }

    info!(user_id = %user_id, device_id = %device_id, e2ee_state = %e2ee_state, "device logged in");

    // Login is the trust signal: start the account auto-sync proxy right here
    // (backend-side) so sync starts even if the frontend never triggers it.
    // E2EE accounts are gated inside spawn_auto_sync_proxy until the new
    // encrypted sync path is unlocked.
    crate::commands::sync::spawn_auto_sync_proxy(&sync_state, &state, &relay_url, &access_token).await;

    // Re-evaluate remote channels immediately — otherwise a fresh login /
    // account switch waits for the arbiter's next 45s tick with channels
    // stuck in "未启用".
    state.remote.sync_config(&state.db, &app).await;

    Ok(AuthInfo {
        access_token,
        user_id,
        email,
        device_id,
        e2ee_state,
    })
}

/// Log out: clear locally stored account state and stop all sync activity
/// (auto-sync proxy, host loop, current sessions). Also unregisters this
/// device from the relay account (best-effort): a clean logout removes the
/// ownership record so a later account switch on this machine does not hit
/// the ownership-transfer prompt.
#[tauri::command]
pub async fn auth_logout(
    state: State<'_, AppState>,
    sync_state: State<'_, crate::commands::sync::SyncState>,
    app: tauri::AppHandle,
) -> Result<(), String> {
    // Stop background sync before clearing credentials: the auto-sync proxy
    // and host loop stop via flags, and every live engine is stopped
    // explicitly (dropping the map references alone would leave the WebRTC
    // sessions and their mailbox transports running, still applying peer
    // data locally).
    tracing::info!("auth_logout: stopping all sync");
    crate::commands::sync::stop_all_sync(&sync_state).await;

    let db = &state.db;
    // Best-effort device unregistration while the token is still valid.
    // Bound it tightly: logout must clear local credentials even when the
    // relay is unreachable. Offline/failed is fine — the relay transfers
    // ownership on the next login after a user-confirmed prompt.
    if let Ok(Some(relay_url)) = settings_service::get_device_setting(db, ACCOUNT_RELAY_URL_KEY).await {
        if !relay_url.is_empty() {
            if let Ok(device_id) = ensure_device_id(db).await {
                match tokio::time::timeout(
                    Duration::from_secs(2),
                    auth_request(
                        db,
                        &relay_url,
                        reqwest::Method::DELETE,
                        &format!("api/devices/{device_id}"),
                        None,
                    ),
                )
                .await
                {
                    Ok(Ok(_)) => {}
                    Ok(Err(e)) => tracing::debug!(error = %e, "auth_logout: device unregister skipped"),
                    Err(_) => tracing::warn!("auth_logout: device unregister timed out; clearing local credentials"),
                }
            }
        }
    }

    let _ = settings_service::set_device_setting(db, ACCOUNT_TOKEN_KEY, "").await;
    let _ = settings_service::set_device_setting(db, ACCOUNT_REFRESH_TOKEN_KEY, "").await;
    let _ = settings_service::set_device_setting(db, ACCOUNT_USER_ID_KEY, "").await;
    let _ = settings_service::set_device_setting(db, ACCOUNT_EMAIL_KEY, "").await;
    crate::commands::e2ee::clear_local_e2ee_secrets(db).await;

    // Logout stops sync, not remote access: the app may still be open at
    // this location. Switch to device-local mode so Feishu/WeChat keep
    // working without relay; the user can switch back to account
    // arbitration after logging in.
    let _ = settings_service::set_device_setting(
        db,
        settings_service::REMOTE_MODE_KEY,
        "local",
    )
    .await;
    state.remote.sync_config(&state.db, &app).await;
    Ok(())
}

/// Suggest a default device name: local hostname + first 4 chars of the
/// device id, e.g. `DESKTOP-ABC1-1a2b`. Used as the fallback device name on
/// login so two machines never collide as plain "我的设备".
#[tauri::command]
pub async fn suggest_device_name(state: State<'_, AppState>) -> Result<String, String> {
    let device_id = ensure_device_id(&state.db).await.map_err(|e| e.to_string())?;
    let host = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "PC".to_string());
    let suffix = &device_id[..device_id.len().min(4)];
    Ok(format!("{host}-{suffix}"))
}

/// Current account state (empty strings when logged out). Reads device-local
/// settings — the token never lives in the syncable settings table.
#[tauri::command]
pub async fn auth_status(state: State<'_, AppState>) -> Result<AuthInfo, String> {
    let db = &state.db;
    let device_id = ensure_device_id(&db).await.map_err(|e| e.to_string())?;
    let token = settings_service::get_device_setting(db, ACCOUNT_TOKEN_KEY)
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    let user_id = settings_service::get_device_setting(db, ACCOUNT_USER_ID_KEY)
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    let email = settings_service::get_device_setting(db, ACCOUNT_EMAIL_KEY)
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    let e2ee_state = crate::commands::e2ee::local_e2ee_state(db).await;
    Ok(AuthInfo {
        access_token: token,
        user_id,
        email,
        device_id,
        e2ee_state,
    })
}

async fn stored_access_token(db: &sqlx::SqlitePool) -> Result<String, String> {
    settings_service::get_device_setting(db, ACCOUNT_TOKEN_KEY)
        .await
        .ok()
        .flatten()
        .filter(|t| !t.is_empty())
        .ok_or_else(|| "登录已过期，请重新登录".to_string())
}

pub(crate) async fn auth_request(
    db: &sqlx::SqlitePool,
    relay_url: &str,
    method: reqwest::Method,
    path: &str,
    body: Option<serde_json::Value>,
) -> Result<(reqwest::StatusCode, String), ApiError> {
    let base_url = crate::sync::onboarding::normalize_http_base(relay_url);
    let token = stored_access_token(db).await.map_err(ApiError::from_message)?;
    let url = format!("{}/{}", base_url.trim_end_matches('/'), path);
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .build()
        .map_err(|e| {
            ApiError::new(ApiErrorKind::Config, "无法初始化网络客户端")
                .with_detail(e.to_string())
        })?;
    let mut req = client.request(method.clone(), url).header("Authorization", format!("Bearer {token}"));
    if let Some(ref b) = body {
        req = req.json(b);
    }
    let resp = req.send().await.map_err(|e| ApiError::from_reqwest(&e))?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();

    if status == reqwest::StatusCode::UNAUTHORIZED {
        // Access token expired: try to refresh once and retry the original request.
        let new_token = refresh_access_token(db, relay_url)
            .await
            .map_err(ApiError::from_message)?;
        let mut req2 = client
            .request(method, format!("{}/{}", base_url.trim_end_matches('/'), path))
            .header("Authorization", format!("Bearer {new_token}"));
        if let Some(ref b) = body {
            req2 = req2.json(b);
        }
        let resp2 = req2.send().await.map_err(|e| ApiError::from_reqwest(&e))?;
        let status2 = resp2.status();
        let text2 = resp2.text().await.unwrap_or_default();
        if status2 == reqwest::StatusCode::UNAUTHORIZED {
            return Err(ApiError::new(
                ApiErrorKind::Auth,
                "登录已过期，请重新登录",
            )
            .with_status(status2));
        }
        if !status2.is_success() {
            return Err(ApiError::from_status(status2, &text2));
        }
        return Ok((status2, text2));
    }

    if !status.is_success() {
        return Err(ApiError::from_status(status, &text));
    }
    Ok((status, text))
}

/// List the account's devices (requires a valid token).
#[tauri::command]
pub async fn device_list(
    state: State<'_, AppState>,
    relay_url: String,
) -> Result<Vec<DeviceRow>, ApiError> {
    let (_, text) = auth_request(&state.db, &relay_url, reqwest::Method::GET, "api/devices", None).await?;
    let rows: Vec<serde_json::Value> = serde_json::from_str(&text).map_err(|e| {
        ApiError::new(ApiErrorKind::Unknown, "解析设备列表失败").with_detail(e.to_string())
    })?;
    Ok(rows
        .into_iter()
        .map(|r| DeviceRow {
            device_id: r.get("device_id").and_then(|v| v.as_str()).unwrap_or("").to_string(),
            name: r.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string(),
            online: r.get("online").and_then(|v| v.as_bool()).unwrap_or(false),
            last_seen_at: r
                .get("last_seen_at")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string()),
            e2ee_has_wrap: r.get("e2ee_has_wrap").and_then(|v| v.as_bool()),
            e2ee_revoked: r.get("e2ee_revoked").and_then(|v| v.as_bool()),
        })
        .collect())
}

/// Same query for backend consumers (remote-channel arbitration): read the
/// stored relay url instead of taking it as a command argument.
pub(crate) async fn fetch_account_devices(
    db: &sqlx::SqlitePool,
) -> Result<Vec<DeviceRow>, String> {
    let relay_url = settings_service::get_device_setting(db, ACCOUNT_RELAY_URL_KEY)
        .await?
        .filter(|u| !u.is_empty())
        .ok_or_else(|| "未登录同步账号".to_string())?;
    let (_, text) = auth_request(db, &relay_url, reqwest::Method::GET, "api/devices", None)
        .await
        .map_err(|e| e.to_string())?;
    let rows: Vec<serde_json::Value> = serde_json::from_str(&text).map_err(|e| format!("parse: {e}"))?;
    Ok(rows
        .into_iter()
        .map(|r| DeviceRow {
            device_id: r.get("device_id").and_then(|v| v.as_str()).unwrap_or("").to_string(),
            name: r.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string(),
            online: r.get("online").and_then(|v| v.as_bool()).unwrap_or(false),
            last_seen_at: None,
            e2ee_has_wrap: None,
            e2ee_revoked: None,
        })
        .collect())
}

/// Remove a device: its row is deleted on the relay, so its tokens die
/// immediately and it disappears from the device list. Re-login on that
/// device simply registers it again.
#[tauri::command]
pub async fn device_remove(
    state: State<'_, AppState>,
    relay_url: String,
    device_id: String,
) -> Result<(), ApiError> {
    auth_request(
        &state.db,
        &relay_url,
        reqwest::Method::DELETE,
        &format!("api/devices/{}", device_id),
        None,
    )
    .await?;
    Ok(())
}

/// Rename a device.
#[tauri::command]
pub async fn device_rename(
    state: State<'_, AppState>,
    relay_url: String,
    device_id: String,
    name: String,
) -> Result<(), ApiError> {
    auth_request(
        &state.db,
        &relay_url,
        reqwest::Method::PATCH,
        &format!("api/devices/{}", device_id),
        Some(serde_json::json!({ "name": name })),
    )
    .await?;
    Ok(())
}

// ── 云端存储配额 / 扩容订单 ────────────────────────────────────────────────

/// 云端存储用量与配额（GET /api/storage 的响应）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StorageStatus {
    pub used_bytes: i64,
    pub quota_bytes: i64,
    /// 当前套餐 id（free/plus/pro/max；管理员直调配额时为 "custom"）。
    #[serde(default)]
    pub plan_id: Option<String>,
    /// 配额到期时间（RFC3339）；None = 默认免费额度或永久配额。
    #[serde(default)]
    pub expires_at: Option<String>,
}

/// 可选购的扩容套餐（GET /api/plans 的数组元素）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoragePlan {
    pub id: String,
    pub name: String,
    pub quota_bytes: i64,
    pub monthly_cny: f64,
    pub yearly_cny: f64,
}

/// 创建扩容订单的结果（POST /api/storage/orders 的响应）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StorageOrderCreateResult {
    pub order_id: String,
    pub plan_id: String,
    pub quota_bytes: i64,
    pub duration_days: u32,
    pub amount_cny: f64,
    /// 订单状态：pending / paid / rejected / cancelled。
    pub status: String,
    /// 收款说明（relay 的 RELAY_PAYMENT_INFO），前端随订单号一起展示，
    /// 提示用户转账备注填订单号。
    pub payment_info: String,
    /// 在线支付页 URL（relay 配置了支付宝且下单请求 channel=alipay 时返回）；
    /// 有值时前端直接跳浏览器打开收银台，无值时走线下转账说明。
    #[serde(default)]
    pub pay_url: Option<String>,
}

/// 扩容订单（GET /api/storage/orders 的数组元素）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StorageOrder {
    pub id: String,
    pub plan_id: String,
    pub quota_bytes: i64,
    pub duration_days: u32,
    pub amount_cny: f64,
    /// 订单状态：pending / paid / rejected / cancelled。
    pub status: String,
    pub created_at: String,
    #[serde(default)]
    pub paid_at: Option<String>,
    #[serde(default)]
    pub admin_note: Option<String>,
    /// 收款说明：relay 仅在订单仍为 pending 时返回，其余状态为空。
    #[serde(default)]
    pub payment_info: Option<String>,
    /// 在线支付页 URL：pending 且选了支付宝渠道时由 relay 返回。
    #[serde(default)]
    pub pay_url: Option<String>,
}

fn parse_api_json<T: for<'de> Deserialize<'de>>(text: &str, what: &str) -> Result<T, ApiError> {
    serde_json::from_str(text).map_err(|e| {
        ApiError::new(ApiErrorKind::Unknown, format!("解析{what}失败")).with_detail(e.to_string())
    })
}

/// 查询当前账号的云端存储用量与配额。
#[tauri::command]
pub async fn storage_status(
    state: State<'_, AppState>,
    relay_url: String,
) -> Result<StorageStatus, ApiError> {
    let (_, text) =
        auth_request(&state.db, &relay_url, reqwest::Method::GET, "api/storage", None).await?;
    parse_api_json(&text, "云端存储信息")
}

/// 列出可选购的扩容套餐。
#[tauri::command]
pub async fn storage_plans(
    state: State<'_, AppState>,
    relay_url: String,
) -> Result<Vec<StoragePlan>, ApiError> {
    let (_, text) =
        auth_request(&state.db, &relay_url, reqwest::Method::GET, "api/plans", None).await?;
    parse_api_json(&text, "扩容套餐")
}

/// 提交扩容申请（创建 pending 订单）。period 为 "month" 或 "year"；同账号
/// 已有 pending 订单时 relay 幂等返回原订单，不会重复创建。channel 传
/// "alipay" 时若 relay 已配置支付宝，响应带 pay_url 可跳浏览器在线支付。
#[tauri::command]
pub async fn storage_order_create(
    state: State<'_, AppState>,
    relay_url: String,
    plan_id: String,
    period: String,
    channel: Option<String>,
) -> Result<StorageOrderCreateResult, ApiError> {
    let (_, text) = auth_request(
        &state.db,
        &relay_url,
        reqwest::Method::POST,
        "api/storage/orders",
        Some(serde_json::json!({ "plan_id": plan_id, "period": period, "channel": channel })),
    )
    .await?;
    parse_api_json(&text, "扩容订单")
}

/// 列出当前账号的扩容订单（含审核状态）。
#[tauri::command]
pub async fn storage_order_list(
    state: State<'_, AppState>,
    relay_url: String,
) -> Result<Vec<StorageOrder>, ApiError> {
    let (_, text) =
        auth_request(&state.db, &relay_url, reqwest::Method::GET, "api/storage/orders", None).await?;
    parse_api_json(&text, "扩容订单")
}

/// 查询单个扩容订单的状态（等待支付结果时轮询用）。
#[tauri::command]
pub async fn storage_order_status(
    state: State<'_, AppState>,
    relay_url: String,
    order_id: String,
) -> Result<StorageOrder, ApiError> {
    let (_, text) = auth_request(
        &state.db,
        &relay_url,
        reqwest::Method::GET,
        &format!("api/storage/orders/{order_id}/status"),
        None,
    )
    .await?;
    parse_api_json(&text, "订单状态")
}
