//! Account/device persistence for the production sync service.
//!
//! Account, device, order and remote-lease metadata lives in the shared relay
//! metadata SQLite database alongside the mailbox and E2EE metadata tables.

use crate::now_iso;
use anyhow::Context;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;
use tracing::info;

#[derive(Clone, Serialize, Deserialize)]
pub struct User {
    pub id: String,
    pub email: String,
    pub password_hash: String,
    /// Account-level sync key (base64). Issued to every device on login so
    /// they can decrypt mailbox messages without a separate pairing step.
    pub sync_key: String,
    pub created_at: String,
    /// Custom storage quota in bytes. While `quota_expires_at` is in the
    /// future (or None = admin-granted permanent quota) this overrides the
    /// relay default; otherwise the default applies.
    #[serde(default)]
    pub storage_quota_bytes: Option<i64>,
    /// RFC3339 expiry for `storage_quota_bytes`; None = never expires.
    #[serde(default)]
    pub quota_expires_at: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Device {
    pub id: String,
    pub user_id: String,
    pub name: String,
    pub revoked_at: Option<String>,
    pub last_seen_at: Option<String>,
    pub created_at: String,
    /// Opaque refresh token for this device. Devices created before this field
    /// existed will have None and must re-login to obtain one.
    #[serde(default)]
    pub refresh_token: Option<String>,
    /// Version string reported by the client at its most recent login.
    /// Missing for old clients and for device rows created before this field.
    #[serde(default)]
    pub client_version: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrderStatus {
    Pending,
    Paid,
    Rejected,
    Cancelled,
}

impl OrderStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Paid => "paid",
            Self::Rejected => "rejected",
            Self::Cancelled => "cancelled",
        }
    }

    fn from_db(value: &str) -> Option<Self> {
        match value {
            "pending" => Some(Self::Pending),
            "paid" => Some(Self::Paid),
            "rejected" => Some(Self::Rejected),
            "cancelled" => Some(Self::Cancelled),
            _ => None,
        }
    }
}

/// A storage upgrade order: the user applies for a plan, pays either online
/// (alipay, `channel` set) or out-of-band, and the quota activates on payment
/// confirmation (async notify or admin API respectively).
#[derive(Clone, Serialize, Deserialize)]
pub struct Order {
    pub id: String,
    pub user_id: String,
    pub plan_id: String,
    pub quota_bytes: i64,
    pub duration_days: u32,
    pub amount_cny: f64,
    pub status: OrderStatus,
    pub created_at: String,
    pub paid_at: Option<String>,
    pub admin_note: Option<String>,
    /// 支付渠道（如 "alipay"）；None = 线下转账。旧快照无此字段。
    #[serde(default)]
    pub channel: Option<String>,
    /// 第三方交易号（支付宝 trade_no），回调履约时记录。旧快照无此字段。
    #[serde(default)]
    pub trade_no: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct RemoteLease {
    pub channel: String,
    pub owner_device_id: String,
    pub owner_name: String,
    pub epoch: u64,
    pub cursor: String,
    pub manifest: String,
    pub updated_at: String,
    pub expires_at: String,
}

/// Legacy JSON layout, retained only for the explicit metadata migration CLI.
#[derive(Default, Serialize, Deserialize)]
struct LegacySnapshot {
    #[serde(default)]
    users: HashMap<String, User>,
    #[serde(default)]
    devices: HashMap<String, Device>,
    #[serde(default)]
    orders: HashMap<String, Order>,
    #[serde(default)]
    remote_leases: HashMap<String, RemoteLease>,
}

pub struct Db {
    conn: Mutex<Connection>,
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS account_users (
    id                   TEXT PRIMARY KEY,
    email                TEXT NOT NULL UNIQUE,
    password_hash        TEXT NOT NULL,
    sync_key             TEXT NOT NULL DEFAULT '',
    created_at           TEXT NOT NULL,
    storage_quota_bytes  INTEGER,
    quota_expires_at     TEXT
);
CREATE INDEX IF NOT EXISTS idx_account_users_created
    ON account_users(created_at);
CREATE TABLE IF NOT EXISTS account_devices (
    id              TEXT PRIMARY KEY,
    user_id         TEXT NOT NULL,
    name            TEXT NOT NULL,
    revoked_at      TEXT,
    last_seen_at    TEXT,
    created_at      TEXT NOT NULL,
    refresh_token   TEXT,
    client_version  TEXT
);
CREATE INDEX IF NOT EXISTS idx_account_devices_user
    ON account_devices(user_id, created_at);
CREATE INDEX IF NOT EXISTS idx_account_devices_refresh
    ON account_devices(refresh_token);
CREATE TABLE IF NOT EXISTS account_orders (
    id               TEXT PRIMARY KEY,
    user_id          TEXT NOT NULL,
    plan_id          TEXT NOT NULL,
    quota_bytes      INTEGER NOT NULL,
    duration_days    INTEGER NOT NULL,
    amount_cny       REAL NOT NULL,
    status           TEXT NOT NULL,
    created_at       TEXT NOT NULL,
    paid_at          TEXT,
    admin_note       TEXT,
    channel          TEXT,
    trade_no         TEXT
);
CREATE INDEX IF NOT EXISTS idx_account_orders_user_status
    ON account_orders(user_id, status);
CREATE TABLE IF NOT EXISTS remote_leases (
    user_id          TEXT NOT NULL,
    channel          TEXT NOT NULL,
    owner_device_id  TEXT NOT NULL,
    owner_name       TEXT NOT NULL,
    epoch            INTEGER NOT NULL,
    cursor           TEXT NOT NULL,
    manifest         TEXT NOT NULL,
    updated_at       TEXT NOT NULL,
    expires_at       TEXT NOT NULL,
    PRIMARY KEY (user_id, channel)
);
";

fn user_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<User> {
    Ok(User {
        id: row.get(0)?,
        email: row.get(1)?,
        password_hash: row.get(2)?,
        sync_key: row.get(3)?,
        created_at: row.get(4)?,
        storage_quota_bytes: row.get(5)?,
        quota_expires_at: row.get(6)?,
    })
}

fn device_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Device> {
    Ok(Device {
        id: row.get(0)?,
        user_id: row.get(1)?,
        name: row.get(2)?,
        revoked_at: row.get(3)?,
        last_seen_at: row.get(4)?,
        created_at: row.get(5)?,
        refresh_token: row.get(6)?,
        client_version: row.get(7)?,
    })
}

fn order_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Order> {
    let status_text: String = row.get(6)?;
    let status = OrderStatus::from_db(&status_text).ok_or_else(|| {
        rusqlite::Error::InvalidColumnType(6, "status".to_string(), rusqlite::types::Type::Text)
    })?;
    Ok(Order {
        id: row.get(0)?,
        user_id: row.get(1)?,
        plan_id: row.get(2)?,
        quota_bytes: row.get(3)?,
        duration_days: row.get(4)?,
        amount_cny: row.get(5)?,
        status,
        created_at: row.get(7)?,
        paid_at: row.get(8)?,
        admin_note: row.get(9)?,
        channel: row.get(10)?,
        trade_no: row.get(11)?,
    })
}

fn lease_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<RemoteLease> {
    Ok(RemoteLease {
        channel: row.get(0)?,
        owner_device_id: row.get(1)?,
        owner_name: row.get(2)?,
        epoch: row.get::<_, i64>(3)? as u64,
        cursor: row.get(4)?,
        manifest: row.get(5)?,
        updated_at: row.get(6)?,
        expires_at: row.get(7)?,
    })
}

impl Db {
    pub fn new(path: &Path) -> anyhow::Result<Self> {
        let memory = path.as_os_str() == ":memory:";
        if !memory {
            std::fs::create_dir_all(path.parent().unwrap_or(path))?;
            if path.exists() {
                let first = std::fs::read(path).ok().and_then(|bytes| bytes.first().copied());
                if first == Some(b'{') {
                    anyhow::bail!(
                        "legacy JSON account database at {}; run --migrate-metadata-to-sqlite first",
                        path.display()
                    );
                }
            }
        }
        let conn = if memory {
            Connection::open_in_memory()?
        } else {
            Connection::open(path)?
        };
        conn.busy_timeout(Duration::from_secs(10))?;
        if !memory {
            let _: String = conn.query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))?;
        }
        conn.execute_batch(SCHEMA)?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    pub fn create_user(
        &self,
        id: &str,
        email: &str,
        password_hash: &str,
        sync_key: &str,
    ) -> anyhow::Result<()> {
        let email = email.trim().to_lowercase();
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO account_users
             (id, email, password_hash, sync_key, created_at, storage_quota_bytes, quota_expires_at)
             VALUES (?1, ?2, ?3, ?4, ?5, NULL, NULL)",
            params![id, email, password_hash, sync_key, now_iso()],
        )
        .context("insert user")?;
        Ok(())
    }

    pub fn get_user_by_email(&self, email: &str) -> Option<User> {
        let email = email.trim().to_lowercase();
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT id, email, password_hash, sync_key, created_at,
                    storage_quota_bytes, quota_expires_at
             FROM account_users WHERE email = ?1",
            params![email],
            user_from_row,
        )
        .optional()
        .ok()
        .flatten()
    }

    pub fn get_user(&self, id: &str) -> Option<User> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT id, email, password_hash, sync_key, created_at,
                    storage_quota_bytes, quota_expires_at
             FROM account_users WHERE id = ?1",
            params![id],
            user_from_row,
        )
        .optional()
        .ok()
        .flatten()
    }

    /// Replace a user's password hash (transparent argon2id re-hash of legacy
    /// rows on successful login).
    pub fn set_user_password_hash(&self, id: &str, password_hash: &str) -> anyhow::Result<()> {
        let conn = self.conn.lock().unwrap();
        let changed = conn
            .execute(
                "UPDATE account_users SET password_hash = ?1 WHERE id = ?2",
                params![password_hash, id],
            )
            .context("update password hash")?;
        if changed == 0 {
            anyhow::bail!("user not found");
        }
        Ok(())
    }

    /// Drop the relay-held legacy account key once E2EE is active. The empty
    /// value is never handed out for an E2EE account; keeping it in memory
    /// would make the "server never sees keys" promise false after cutover.
    pub fn clear_user_sync_key(&self, id: &str) -> anyhow::Result<()> {
        let conn = self.conn.lock().unwrap();
        let changed = conn
            .execute(
                "UPDATE account_users SET sync_key = '' WHERE id = ?1",
                params![id],
            )
            .context("clear sync key")?;
        if changed == 0 {
            anyhow::bail!("user not found");
        }
        Ok(())
    }

    /// Lazily assign a sync key to a user (legacy accounts registered before
    /// the sync_key column existed).
    pub fn set_user_sync_key(&self, id: &str, sync_key: &str) -> anyhow::Result<()> {
        let conn = self.conn.lock().unwrap();
        let changed = conn
            .execute(
                "UPDATE account_users SET sync_key = ?1 WHERE id = ?2",
                params![sync_key, id],
            )
            .context("set sync key")?;
        if changed == 0 {
            anyhow::bail!("user not found");
        }
        Ok(())
    }

    /// Register a device under a user. Returns Ok(false) when the device is
    /// already registered (idempotent re-login).
    ///
    /// Legacy rows may still carry `revoked_at` (from before device removal
    /// replaced revocation): re-login clears it and re-authorizes the device.
    pub fn register_device(
        &self,
        user_id: &str,
        device_id: &str,
        name: &str,
    ) -> anyhow::Result<bool> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let existing: Option<(String, Option<String>)> = tx
            .query_row(
                "SELECT user_id, revoked_at FROM account_devices WHERE id = ?1",
                params![device_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        match existing {
            Some((owner, revoked_at)) => {
                if owner != user_id {
                    anyhow::bail!("device belongs to another user");
                }
                let was_revoked = revoked_at.is_some();
                let seen = now_iso();
                if name.is_empty() {
                    tx.execute(
                        "UPDATE account_devices
                         SET revoked_at = NULL, last_seen_at = ?1
                         WHERE id = ?2",
                        params![seen, device_id],
                    )?;
                } else {
                    tx.execute(
                        "UPDATE account_devices
                         SET revoked_at = NULL, last_seen_at = ?1, name = ?2
                         WHERE id = ?3",
                        params![seen, name, device_id],
                    )?;
                }
                if was_revoked {
                    info!(
                        device_id = %device_id,
                        "revoked device reactivated by re-login"
                    );
                }
                tx.commit()?;
                Ok(false)
            }
            None => {
                let created = now_iso();
                tx.execute(
                    "INSERT INTO account_devices
                     (id, user_id, name, revoked_at, last_seen_at, created_at,
                      refresh_token, client_version)
                     VALUES (?1, ?2, ?3, NULL, ?4, ?5, NULL, NULL)",
                    params![device_id, user_id, name, created, created],
                )?;
                tx.commit()?;
                Ok(true)
            }
        }
    }

    /// The email of the account currently owning `device_id` (for the
    /// conflict prompt at login).
    pub fn device_owner_email(&self, device_id: &str) -> Option<String> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT u.email FROM account_devices d
             JOIN account_users u ON u.id = d.user_id
             WHERE d.id = ?1",
            params![device_id],
            |row| row.get(0),
        )
        .optional()
        .ok()
        .flatten()
    }

    /// Move a device to another account (user-confirmed account switch on the
    /// same machine). Clears revocation and refreshes the name/seen stamp.
    pub fn transfer_device(
        &self,
        new_user_id: &str,
        device_id: &str,
        name: &str,
    ) -> anyhow::Result<()> {
        let conn = self.conn.lock().unwrap();
        let now = now_iso();
        let changed = if name.is_empty() {
            conn.execute(
                "UPDATE account_devices
                 SET user_id = ?1, revoked_at = NULL, last_seen_at = ?2
                 WHERE id = ?3",
                params![new_user_id, now, device_id],
            )?
        } else {
            conn.execute(
                "UPDATE account_devices
                 SET user_id = ?1, revoked_at = NULL, last_seen_at = ?2, name = ?3
                 WHERE id = ?4",
                params![new_user_id, now, name, device_id],
            )?
        };
        if changed == 0 {
            anyhow::bail!("device not found");
        }
        info!(device_id = %device_id, to = %new_user_id, "device ownership transferred");
        Ok(())
    }

    pub fn get_device(&self, device_id: &str) -> Option<Device> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT id, user_id, name, revoked_at, last_seen_at, created_at,
                    refresh_token, client_version
             FROM account_devices WHERE id = ?1",
            params![device_id],
            device_from_row,
        )
        .optional()
        .ok()
        .flatten()
    }

    pub fn list_devices(&self, user_id: &str) -> Vec<Device> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = match conn.prepare(
            "SELECT id, user_id, name, revoked_at, last_seen_at, created_at,
                    refresh_token, client_version
             FROM account_devices
             WHERE user_id = ?1 AND revoked_at IS NULL
             ORDER BY created_at ASC",
        ) {
            Ok(stmt) => stmt,
            Err(_) => return Vec::new(),
        };
        stmt.query_map(params![user_id], device_from_row)
            .map(|rows| rows.filter_map(Result::ok).collect())
            .unwrap_or_default()
    }

    pub fn set_device_refresh_token(
        &self,
        device_id: &str,
        refresh_token: &str,
    ) -> anyhow::Result<()> {
        let conn = self.conn.lock().unwrap();
        let changed = conn
            .execute(
                "UPDATE account_devices SET refresh_token = ?1 WHERE id = ?2",
                params![refresh_token, device_id],
            )
            .context("set refresh token")?;
        if changed == 0 {
            anyhow::bail!("device not found");
        }
        Ok(())
    }

    pub fn find_device_by_refresh_token(&self, token: &str) -> Option<Device> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT id, user_id, name, revoked_at, last_seen_at, created_at,
                    refresh_token, client_version
             FROM account_devices WHERE refresh_token = ?1",
            params![token],
            device_from_row,
        )
        .optional()
        .ok()
        .flatten()
    }

    /// Remove a device entirely. The row disappears from the list and its
    /// tokens die with it: refresh-token lookup finds nothing and the WS
    /// handshake rejects unknown device ids. Logging in again with the same
    /// device id simply registers a fresh row.
    pub fn delete_device(&self, user_id: &str, device_id: &str) -> bool {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "DELETE FROM account_devices WHERE id = ?1 AND user_id = ?2",
            params![device_id, user_id],
        )
        .map(|changed| changed > 0)
        .unwrap_or(false)
    }

    pub fn rename_device(&self, user_id: &str, device_id: &str, name: &str) -> bool {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE account_devices SET name = ?1 WHERE id = ?2 AND user_id = ?3",
            params![name, device_id, user_id],
        )
        .map(|changed| changed > 0)
        .unwrap_or(false)
    }

    /// Record the client version reported at login. Best effort: unknown
    /// devices are ignored; the version gate reads this row on every API/WS
    /// request so old clients can be blocked after rollout without invalidating
    /// every token at once.
    pub fn set_device_client_version(&self, device_id: &str, version: &str) -> anyhow::Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE account_devices SET client_version = ?1 WHERE id = ?2",
            params![version, device_id],
        )?;
        Ok(())
    }

    pub fn clear_device_client_version(&self, device_id: &str) -> anyhow::Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE account_devices SET client_version = NULL WHERE id = ?1",
            params![device_id],
        )?;
        Ok(())
    }

    pub fn touch_device(&self, device_id: &str) {
        let conn = self.conn.lock().unwrap();
        let _ = conn.execute(
            "UPDATE account_devices SET last_seen_at = ?1 WHERE id = ?2",
            params![now_iso(), device_id],
        );
    }

    pub fn list_users(&self) -> Vec<User> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = match conn.prepare(
            "SELECT id, email, password_hash, sync_key, created_at,
                    storage_quota_bytes, quota_expires_at
             FROM account_users ORDER BY created_at ASC",
        ) {
            Ok(stmt) => stmt,
            Err(_) => return Vec::new(),
        };
        stmt.query_map([], user_from_row)
            .map(|rows| rows.filter_map(Result::ok).collect())
            .unwrap_or_default()
    }

    /// The user's custom quota and its expiry (both None when never set).
    pub fn get_user_quota(&self, user_id: &str) -> Option<(Option<i64>, Option<String>)> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT storage_quota_bytes, quota_expires_at FROM account_users WHERE id = ?1",
            params![user_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .ok()
        .flatten()
    }

    pub fn set_user_quota(
        &self,
        user_id: &str,
        quota_bytes: Option<i64>,
        expires_at: Option<String>,
    ) -> anyhow::Result<()> {
        let conn = self.conn.lock().unwrap();
        let changed = conn
            .execute(
                "UPDATE account_users
                 SET storage_quota_bytes = ?1, quota_expires_at = ?2
                 WHERE id = ?3",
                params![quota_bytes, expires_at, user_id],
            )
            .context("set user quota")?;
        if changed == 0 {
            anyhow::bail!("user not found");
        }
        Ok(())
    }

    pub fn create_order(&self, order: Order) -> anyhow::Result<()> {
        let conn = self.conn.lock().unwrap();
        let user_exists: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM account_users WHERE id = ?1",
                params![order.user_id],
                |row| row.get(0),
            )
            .optional()?;
        if user_exists.is_none() {
            anyhow::bail!("user not found");
        }
        conn.execute(
            "INSERT INTO account_orders
             (id, user_id, plan_id, quota_bytes, duration_days, amount_cny,
              status, created_at, paid_at, admin_note, channel, trade_no)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                order.id,
                order.user_id,
                order.plan_id,
                order.quota_bytes,
                order.duration_days as i64,
                order.amount_cny,
                order.status.as_str(),
                order.created_at,
                order.paid_at,
                order.admin_note,
                order.channel,
                order.trade_no,
            ],
        )?;
        Ok(())
    }

    fn order_by_id(conn: &Connection, id: &str) -> anyhow::Result<Option<Order>> {
        Ok(conn
            .query_row(
                "SELECT id, user_id, plan_id, quota_bytes, duration_days, amount_cny,
                        status, created_at, paid_at, admin_note, channel, trade_no
                 FROM account_orders WHERE id = ?1",
                params![id],
                order_from_row,
            )
            .optional()?)
    }

    pub fn get_order(&self, id: &str) -> Option<Order> {
        let conn = self.conn.lock().unwrap();
        Self::order_by_id(&conn, id).ok().flatten()
    }

    pub fn list_orders(&self, status: Option<OrderStatus>) -> Vec<Order> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = match conn.prepare(
            "SELECT id, user_id, plan_id, quota_bytes, duration_days, amount_cny,
                    status, created_at, paid_at, admin_note, channel, trade_no
             FROM account_orders
             WHERE (?1 IS NULL OR status = ?1)
             ORDER BY created_at ASC",
        ) {
            Ok(stmt) => stmt,
            Err(_) => return Vec::new(),
        };
        let status = status.map(OrderStatus::as_str);
        stmt.query_map(params![status], order_from_row)
            .map(|rows| rows.filter_map(Result::ok).collect())
            .unwrap_or_default()
    }

    /// A user's pending upgrade order, if any. Order creation is idempotent
    /// per (plan, period): repeating the same selection returns this order,
    /// while choosing a different plan/period cancels it (see
    /// api_create_storage_order).
    pub fn pending_order_for_user(&self, user_id: &str) -> Option<Order> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT id, user_id, plan_id, quota_bytes, duration_days, amount_cny,
                    status, created_at, paid_at, admin_note, channel, trade_no
             FROM account_orders
             WHERE user_id = ?1 AND status = 'pending'
             ORDER BY created_at DESC LIMIT 1",
            params![user_id],
            order_from_row,
        )
        .optional()
        .ok()
        .flatten()
    }

    pub fn update_order_status(
        &self,
        id: &str,
        status: OrderStatus,
        paid_at: Option<String>,
        admin_note: Option<String>,
    ) -> anyhow::Result<Order> {
        let conn = self.conn.lock().unwrap();
        let changed = conn
            .execute(
                "UPDATE account_orders
                 SET status = ?1,
                     paid_at = COALESCE(?2, paid_at),
                     admin_note = COALESCE(?3, admin_note)
                 WHERE id = ?4",
                params![status.as_str(), paid_at, admin_note, id],
            )?;
        if changed == 0 {
            anyhow::bail!("order not found");
        }
        Self::order_by_id(&conn, id)?.context("order not found")
    }

    /// 记录订单的支付渠道（下单后追加，如复用的 pending 订单改用在线支付）。
    pub fn set_order_channel(&self, id: &str, channel: &str) -> anyhow::Result<()> {
        let conn = self.conn.lock().unwrap();
        let changed = conn
            .execute(
                "UPDATE account_orders SET channel = ?1 WHERE id = ?2",
                params![channel, id],
            )
            .context("set order channel")?;
        if changed == 0 {
            anyhow::bail!("order not found");
        }
        Ok(())
    }

    /// 原子履约订单：在同一事务内完成「检查未支付 → 叠加配额 → 置为已支付」，
    /// 因此并发/重复的支付回调与管理员确认天然幂等，绝不会重复叠加配额。
    ///
    /// 当前订阅未过期则新周期叠加到到期日（续期），否则从现在开始。已取消/
    /// 被拒绝的订单也允许履约（用户真金白银付了款，必须交付），由调用方决定
    /// 是否允许（管理员确认只允许 pending；支付回调允许任何非已支付状态）。
    pub fn activate_order(
        &self,
        id: &str,
        trade_no: Option<String>,
        admin_note: Option<String>,
    ) -> anyhow::Result<Activation> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let order = Self::order_by_id(&tx, id)?.context("order not found")?;
        if order.status == OrderStatus::Paid {
            return Ok(Activation::AlreadyPaid(order));
        }
        let now = chrono::Utc::now();
        let user_expiry: Option<String> = tx
            .query_row(
                "SELECT quota_expires_at FROM account_users WHERE id = ?1",
                params![order.user_id],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()?
            .context("user not found")?;
        let base = user_expiry
            .as_deref()
            .and_then(|exp| chrono::DateTime::parse_from_rfc3339(exp).ok())
            .map(|t| t.with_timezone(&chrono::Utc))
            .filter(|t| *t > now)
            .unwrap_or(now);
        let expires_at = (base + chrono::Duration::days(order.duration_days as i64))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        tx.execute(
            "UPDATE account_users
             SET storage_quota_bytes = ?1, quota_expires_at = ?2
             WHERE id = ?3",
            params![order.quota_bytes, expires_at, order.user_id],
        )?;
        tx.execute(
            "UPDATE account_orders
             SET status = 'paid', paid_at = ?1,
                 trade_no = COALESCE(?2, trade_no),
                 admin_note = COALESCE(?3, admin_note)
             WHERE id = ?4",
            params![now_iso(), trade_no, admin_note, id],
        )?;
        let order = Self::order_by_id(&tx, id)?.context("order not found")?;
        tx.commit()?;
        Ok(Activation::Fulfilled(order))
    }

    pub fn get_remote_lease(&self, user_id: &str, channel: &str) -> Option<RemoteLease> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT channel, owner_device_id, owner_name, epoch, cursor, manifest,
                    updated_at, expires_at
             FROM remote_leases WHERE user_id = ?1 AND channel = ?2",
            params![user_id, channel],
            lease_from_row,
        )
        .optional()
        .ok()
        .flatten()
    }

    /// Atomic acquire/renew. A different live owner is rejected; an expired
    /// owner is taken over with the previous cursor/manifest preserved.
    pub fn acquire_remote_lease(
        &self,
        user_id: &str,
        channel: &str,
        device_id: &str,
        device_name: &str,
        cursor: &str,
        manifest: &str,
        ttl_seconds: u64,
    ) -> Option<RemoteLease> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction().ok()?;
        let prev = tx
            .query_row(
                "SELECT channel, owner_device_id, owner_name, epoch, cursor, manifest,
                        updated_at, expires_at
                 FROM remote_leases WHERE user_id = ?1 AND channel = ?2",
                params![user_id, channel],
                lease_from_row,
            )
            .optional()
            .ok()
            .flatten();
        let now = chrono::Utc::now();
        let now_s = now.to_rfc3339();
        let expires = (now + chrono::Duration::seconds(ttl_seconds as i64)).to_rfc3339();
        if let Some(lease) = prev.as_ref() {
            let live = chrono::DateTime::parse_from_rfc3339(&lease.expires_at)
                .map(|t| t.with_timezone(&chrono::Utc) > now)
                .unwrap_or(false);
            if live && lease.owner_device_id != device_id {
                return None;
            }
        }
        let epoch = match prev.as_ref() {
            Some(prev) if prev.owner_device_id == device_id => prev.epoch,
            Some(prev) => prev.epoch + 1,
            None => 1,
        };
        let cursor = prev
            .as_ref()
            .map(|prev| prev.cursor.clone())
            .unwrap_or_else(|| cursor.to_string());
        let manifest = prev
            .as_ref()
            .map(|prev| prev.manifest.clone())
            .unwrap_or_else(|| manifest.to_string());
        let lease = RemoteLease {
            channel: channel.to_string(),
            owner_device_id: device_id.to_string(),
            owner_name: device_name.to_string(),
            epoch,
            cursor,
            manifest,
            updated_at: now_s,
            expires_at: expires,
        };
        tx.execute(
            "INSERT INTO remote_leases
             (user_id, channel, owner_device_id, owner_name, epoch, cursor,
              manifest, updated_at, expires_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(user_id, channel) DO UPDATE SET
                 owner_device_id = excluded.owner_device_id,
                 owner_name = excluded.owner_name,
                 epoch = excluded.epoch,
                 cursor = excluded.cursor,
                 manifest = excluded.manifest,
                 updated_at = excluded.updated_at,
                 expires_at = excluded.expires_at",
            params![
                user_id,
                channel,
                lease.owner_device_id,
                lease.owner_name,
                lease.epoch as i64,
                lease.cursor,
                lease.manifest,
                lease.updated_at,
                lease.expires_at,
            ],
        )
        .ok()?;
        tx.commit().ok()?;
        Some(lease)
    }

    pub fn renew_remote_lease(
        &self,
        user_id: &str,
        channel: &str,
        device_id: &str,
        epoch: u64,
        cursor: &str,
        manifest: &str,
        ttl_seconds: u64,
    ) -> Option<RemoteLease> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction().ok()?;
        let lease = tx
            .query_row(
                "SELECT channel, owner_device_id, owner_name, epoch, cursor, manifest,
                        updated_at, expires_at
                 FROM remote_leases WHERE user_id = ?1 AND channel = ?2",
                params![user_id, channel],
                lease_from_row,
            )
            .optional()
            .ok()
            .flatten()?;
        let now = chrono::Utc::now();
        if lease.owner_device_id != device_id || lease.epoch != epoch {
            return None;
        }
        let live = chrono::DateTime::parse_from_rfc3339(&lease.expires_at)
            .map(|t| t.with_timezone(&chrono::Utc) > now)
            .unwrap_or(false);
        if !live {
            return None;
        }
        let cursor = if cursor.is_empty() {
            lease.cursor
        } else {
            cursor.to_string()
        };
        let manifest = if manifest.is_empty() {
            lease.manifest
        } else {
            manifest.to_string()
        };
        let updated_at = now.to_rfc3339();
        let expires_at = (now + chrono::Duration::seconds(ttl_seconds as i64)).to_rfc3339();
        tx.execute(
            "UPDATE remote_leases
             SET cursor = ?1, manifest = ?2, updated_at = ?3, expires_at = ?4
             WHERE user_id = ?5 AND channel = ?6",
            params![cursor, manifest, updated_at, expires_at, user_id, channel],
        )
        .ok()?;
        tx.commit().ok()?;
        Some(RemoteLease {
            channel: lease.channel,
            owner_device_id: lease.owner_device_id,
            owner_name: lease.owner_name,
            epoch: lease.epoch,
            cursor,
            manifest,
            updated_at,
            expires_at,
        })
    }

    pub fn release_remote_lease(&self, user_id: &str, channel: &str, device_id: &str) {
        let conn = self.conn.lock().unwrap();
        let _ = conn.execute(
            "UPDATE remote_leases
             SET expires_at = '1970-01-01T00:00:00Z', updated_at = ?1
             WHERE user_id = ?2 AND channel = ?3 AND owner_device_id = ?4",
            params![now_iso(), user_id, channel, device_id],
        );
    }

    /// Import the old JSON account/order/lease snapshot into an empty SQLite
    /// metadata database. Used only by the explicit migration CLI.
    pub fn import_legacy_json(&self, path: &Path) -> anyhow::Result<()> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("read legacy account db {}", path.display()))?;
        let snapshot: LegacySnapshot = serde_json::from_str(&raw)
            .with_context(|| format!("parse legacy account db {}", path.display()))?;
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let existing: i64 =
            tx.query_row("SELECT COUNT(*) FROM account_users", [], |row| row.get(0))?;
        if existing > 0 {
            anyhow::bail!("target metadata database is not empty");
        }
        for user in snapshot.users.values() {
            tx.execute(
                "INSERT INTO account_users
                 (id, email, password_hash, sync_key, created_at,
                  storage_quota_bytes, quota_expires_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    user.id,
                    user.email.trim().to_lowercase(),
                    user.password_hash,
                    user.sync_key,
                    user.created_at,
                    user.storage_quota_bytes,
                    user.quota_expires_at,
                ],
            )?;
        }
        for device in snapshot.devices.values() {
            tx.execute(
                "INSERT INTO account_devices
                 (id, user_id, name, revoked_at, last_seen_at, created_at,
                  refresh_token, client_version)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    device.id,
                    device.user_id,
                    device.name,
                    device.revoked_at,
                    device.last_seen_at,
                    device.created_at,
                    device.refresh_token,
                    device.client_version,
                ],
            )?;
        }
        for order in snapshot.orders.values() {
            tx.execute(
                "INSERT INTO account_orders
                 (id, user_id, plan_id, quota_bytes, duration_days, amount_cny,
                  status, created_at, paid_at, admin_note, channel, trade_no)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                params![
                    order.id,
                    order.user_id,
                    order.plan_id,
                    order.quota_bytes,
                    order.duration_days as i64,
                    order.amount_cny,
                    order.status.as_str(),
                    order.created_at,
                    order.paid_at,
                    order.admin_note,
                    order.channel,
                    order.trade_no,
                ],
            )?;
        }
        for (key, lease) in snapshot.remote_leases.iter() {
            let (lease_user_id, key_channel) = key
                .split_once(':')
                .context("legacy remote lease key must be <user_id>:<channel>")?;
            if lease.channel != key_channel {
                anyhow::bail!(
                    "legacy remote lease key/channel mismatch for {}",
                    lease.channel
                );
            }
            tx.execute(
                "INSERT INTO remote_leases
                 (user_id, channel, owner_device_id, owner_name, epoch, cursor,
                  manifest, updated_at, expires_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    lease_user_id,
                    lease.channel,
                    lease.owner_device_id,
                    lease.owner_name,
                    lease.epoch as i64,
                    lease.cursor,
                    lease.manifest,
                    lease.updated_at,
                    lease.expires_at,
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }
}

/// 订单履约结果：首次履约（配额已发放）或幂等命中（订单早已支付，未做任何变更）。
pub enum Activation {
    Fulfilled(Order),
    AlreadyPaid(Order),
}

pub fn init(path: &Path) -> anyhow::Result<Db> {
    let db = Db::new(path).context("init account db")?;
    info!(db = %path.display(), "account database ready");
    Ok(db)
}

#[cfg(test)]
mod lease_tests {
    use super::*;

    #[test]
    fn lease_cas_hands_off_the_preserved_cursor() {
        let db = Db::new(Path::new(":memory:")).unwrap();
        let a = db
            .acquire_remote_lease("u1", "weixin", "dev-a", "A", "cursor-a", "manifest-a", 90)
            .expect("A lease");
        assert_eq!(a.epoch, 1);
        assert!(db
            .acquire_remote_lease("u1", "weixin", "dev-b", "B", "stale-b", "", 90)
            .is_none());
        assert!(db
            .renew_remote_lease("u1", "weixin", "dev-a", a.epoch, "cursor-b", "manifest-b", 90)
            .is_some());
        // Force expiry without changing the cursor; B's takeover must receive
        // the previous holder's cursor and manifest.
        {
            let conn = db.conn.lock().unwrap();
            conn.execute(
                "UPDATE remote_leases SET expires_at = '2000-01-01T00:00:00Z'
                 WHERE user_id = 'u1' AND channel = 'weixin'",
                [],
            )
            .unwrap();
        }
        let b = db
            .acquire_remote_lease("u1", "weixin", "dev-b", "B", "stale-b", "", 90)
            .expect("B takeover");
        assert_eq!(b.epoch, 2);
        assert_eq!(b.cursor, "cursor-b");
        assert_eq!(b.manifest, "manifest-b");
        assert!(db
            .renew_remote_lease("u1", "weixin", "dev-a", 1, "x", "", 90)
            .is_none());
        db.release_remote_lease("u1", "weixin", "dev-b");
        let released = db.get_remote_lease("u1", "weixin").expect("lease retained");
        assert_eq!(released.owner_device_id, "dev-b");
        assert_eq!(released.cursor, "cursor-b");
    }
    #[test]
    fn imports_legacy_json_snapshot() {
        let dir = std::env::temp_dir().join(format!(
            "siku-account-import-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let json_path = dir.join("relay.json");
        let json = serde_json::json!({
            "users": {
                "u1": {
                    "id": "u1",
                    "email": "Test@Example.com",
                    "password_hash": "hash",
                    "sync_key": "",
                    "created_at": "2026-01-01T00:00:00Z",
                    "storage_quota_bytes": 1234,
                    "quota_expires_at": null
                }
            },
            "devices": {
                "d1": {
                    "id": "d1",
                    "user_id": "u1",
                    "name": "D1",
                    "revoked_at": null,
                    "last_seen_at": null,
                    "created_at": "2026-01-01T00:00:00Z"
                }
            },
            "orders": {
                "o1": {
                    "id": "o1",
                    "user_id": "u1",
                    "plan_id": "plus",
                    "quota_bytes": 100,
                    "duration_days": 30,
                    "amount_cny": 9.9,
                    "status": "pending",
                    "created_at": "2026-01-01T00:00:00Z",
                    "paid_at": null,
                    "admin_note": null
                }
            },
            "remote_leases": {
                "u1:weixin": {
                    "channel": "weixin",
                    "owner_device_id": "d1",
                    "owner_name": "D1",
                    "epoch": 1,
                    "cursor": "c1",
                    "manifest": "m1",
                    "updated_at": "2026-01-01T00:00:00Z",
                    "expires_at": "2099-01-01T00:00:00Z"
                }
            }
        });
        std::fs::write(&json_path, serde_json::to_vec(&json).unwrap()).unwrap();
        let target = dir.join("relay.sqlite");
        let db = Db::new(&target).unwrap();
        db.import_legacy_json(&json_path).unwrap();
        assert_eq!(db.get_user_by_email("test@example.com").unwrap().id, "u1");
        assert_eq!(db.list_devices("u1").len(), 1);
        assert_eq!(db.list_orders(None).len(), 1);
        let lease = db.get_remote_lease("u1", "weixin").unwrap();
        assert_eq!(lease.owner_device_id, "d1");
        assert_eq!(lease.cursor, "c1");
        assert!(db.import_legacy_json(&json_path).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

}
