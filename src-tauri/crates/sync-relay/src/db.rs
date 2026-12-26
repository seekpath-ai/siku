//! Account/device persistence for the production sync service.
//!
//! Single-process in-memory store persisted to a JSON file. Sufficient for a
//! small sync service; swap for SQLite/Postgres when scaling out.

use anyhow::Context;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;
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

#[derive(Default, Serialize, Deserialize)]
struct Snapshot {
    users: HashMap<String, User>,
    devices: HashMap<String, Device>,
    email_to_user: HashMap<String, String>,
    #[serde(default)]
    orders: HashMap<String, Order>,
    /// Authoritative single-writer leases for remote IM channels, scoped by
    /// account. key = "<user_id>:<channel>".
    #[serde(default)]
    remote_leases: HashMap<String, RemoteLease>,
}

pub struct Db {
    inner: Mutex<Snapshot>,
    path: Option<std::path::PathBuf>,
}

impl Db {
    pub fn new(path: &Path) -> anyhow::Result<Self> {
        let snapshot = if path.as_os_str() == ":memory:" {
            Snapshot::default()
        } else {
            std::fs::create_dir_all(path.parent().unwrap_or(path))?;
            match std::fs::read_to_string(path) {
                Ok(json) => serde_json::from_str(&json).unwrap_or_default(),
                Err(_) => Snapshot::default(),
            }
        };
        let db = Self {
            inner: Mutex::new(snapshot),
            path: (path.as_os_str() != ":memory:").then(|| path.to_path_buf()),
        };
        db.normalize_emails();
        Ok(db)
    }

    /// Emails are case-insensitive identifiers: lowercase every stored email
    /// and rebuild the lookup map. Registered before normalization could
    /// otherwise split one mailbox across two accounts.
    fn normalize_emails(&self) {
        let mut snap = self.inner.lock().unwrap();
        let mut changed = false;
        let mut rebuilt: HashMap<String, String> = HashMap::new();
        for user in snap.users.values_mut() {
            let normalized = user.email.trim().to_lowercase();
            if normalized != user.email {
                user.email = normalized;
                changed = true;
            }
            if let Some(prev) = rebuilt.insert(user.email.clone(), user.id.clone()) {
                if prev != user.id {
                    // 两个账号的邮箱规范化后撞车：保留后扫到的，记录告警
                    // 以便人工处理（实际几乎不可能发生）。
                    tracing::warn!(email = %user.email, dropped_user = %prev, "email collision after normalization");
                }
            }
        }
        if changed || rebuilt.len() != snap.email_to_user.len() {
            snap.email_to_user = rebuilt;
            self.persist(&snap);
        }
    }

    fn persist(&self, snap: &Snapshot) {
        let Some(path) = &self.path else { return };
        if let Ok(json) = serde_json::to_string_pretty(snap) {
            let _ = std::fs::write(path, json);
        }
    }

    pub fn create_user(
        &self,
        id: &str,
        email: &str,
        password_hash: &str,
        sync_key: &str,
    ) -> anyhow::Result<()> {
        let mut snap = self.inner.lock().unwrap();
        if snap.email_to_user.contains_key(email) {
            anyhow::bail!("email already registered");
        }
        snap.users.insert(
            id.to_string(),
            User {
                id: id.to_string(),
                email: email.to_string(),
                password_hash: password_hash.to_string(),
                sync_key: sync_key.to_string(),
                created_at: crate::now_iso(),
                storage_quota_bytes: None,
                quota_expires_at: None,
            },
        );
        snap.email_to_user.insert(email.to_string(), id.to_string());
        self.persist(&snap);
        Ok(())
    }

    pub fn get_user_by_email(&self, email: &str) -> Option<User> {
        let snap = self.inner.lock().unwrap();
        snap.email_to_user
            .get(email)
            .and_then(|id| snap.users.get(id))
            .cloned()
    }

    pub fn get_user(&self, id: &str) -> Option<User> {
        self.inner.lock().unwrap().users.get(id).cloned()
    }

    /// Replace a user's password hash (transparent argon2id re-hash of legacy
    /// rows on successful login).
    pub fn set_user_password_hash(&self, id: &str, password_hash: &str) -> anyhow::Result<()> {
        let mut snap = self.inner.lock().unwrap();
        let Some(user) = snap.users.get_mut(id) else {
            anyhow::bail!("user not found");
        };
        user.password_hash = password_hash.to_string();
        self.persist(&snap);
        Ok(())
    }

    /// Drop the relay-held legacy account key once E2EE is active. The empty
    /// value is never handed out for an E2EE account; keeping it in memory
    /// would make the "server never sees keys" promise false after cutover.
    pub fn clear_user_sync_key(&self, id: &str) -> anyhow::Result<()> {
        let mut snap = self.inner.lock().unwrap();
        let Some(user) = snap.users.get_mut(id) else {
            anyhow::bail!("user not found");
        };
        if !user.sync_key.is_empty() {
            user.sync_key.clear();
            self.persist(&snap);
        }
        Ok(())
    }

    /// Lazily assign a sync key to a user (legacy accounts registered before
    /// the sync_key column existed).
    pub fn set_user_sync_key(&self, id: &str, sync_key: &str) -> anyhow::Result<()> {
        let mut snap = self.inner.lock().unwrap();
        let Some(user) = snap.users.get_mut(id) else {
            anyhow::bail!("user not found");
        };
        user.sync_key = sync_key.to_string();
        self.persist(&snap);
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
        let mut snap = self.inner.lock().unwrap();
        match snap.devices.get_mut(device_id) {
            Some(dev) => {
                if dev.user_id != user_id {
                    anyhow::bail!("device belongs to another user");
                }
                let was_revoked = dev.revoked_at.is_some();
                dev.revoked_at = None;
                dev.last_seen_at = Some(crate::now_iso());
                if !name.is_empty() {
                    dev.name = name.to_string();
                }
                if was_revoked {
                    info!(
                        device_id = %device_id,
                        "revoked device reactivated by re-login"
                    );
                }
                self.persist(&snap);
                Ok(false)
            }
            None => {
                snap.devices.insert(
                    device_id.to_string(),
                    Device {
                        id: device_id.to_string(),
                        user_id: user_id.to_string(),
                        name: name.to_string(),
                        revoked_at: None,
                        last_seen_at: Some(crate::now_iso()),
                        created_at: crate::now_iso(),
                        refresh_token: None,
                        client_version: None,
                    },
                );
                self.persist(&snap);
                Ok(true)
            }
        }
    }

    /// The email of the account currently owning `device_id` (for the
    /// conflict prompt at login).
    pub fn device_owner_email(&self, device_id: &str) -> Option<String> {
        let snap = self.inner.lock().unwrap();
        let dev = snap.devices.get(device_id)?;
        snap.users.get(&dev.user_id).map(|u| u.email.clone())
    }

    /// Move a device to another account (user-confirmed account switch on the
    /// same machine). Clears revocation and refreshes the name/seen stamp.
    pub fn transfer_device(
        &self,
        new_user_id: &str,
        device_id: &str,
        name: &str,
    ) -> anyhow::Result<()> {
        let mut snap = self.inner.lock().unwrap();
        let Some(dev) = snap.devices.get_mut(device_id) else {
            anyhow::bail!("device not found");
        };
        let old = dev.user_id.clone();
        dev.user_id = new_user_id.to_string();
        dev.revoked_at = None;
        dev.last_seen_at = Some(crate::now_iso());
        if !name.is_empty() {
            dev.name = name.to_string();
        }
        self.persist(&snap);
        info!(device_id = %device_id, from = %old, to = %new_user_id, "device ownership transferred");
        Ok(())
    }

    pub fn get_device(&self, device_id: &str) -> Option<Device> {
        self.inner.lock().unwrap().devices.get(device_id).cloned()
    }

    pub fn list_devices(&self, user_id: &str) -> Vec<Device> {
        let snap = self.inner.lock().unwrap();
        let mut list: Vec<Device> = snap
            .devices
            .values()
            // Legacy rows may still carry revoked_at; keep them hidden so the
            // device list only ever shows live devices.
            .filter(|d| d.user_id == user_id && d.revoked_at.is_none())
            .cloned()
            .collect();
        list.sort_by(|a, b| a.created_at.cmp(&b.created_at));
        list
    }

    pub fn set_device_refresh_token(
        &self,
        device_id: &str,
        refresh_token: &str,
    ) -> anyhow::Result<()> {
        let mut snap = self.inner.lock().unwrap();
        let Some(dev) = snap.devices.get_mut(device_id) else {
            anyhow::bail!("device not found");
        };
        dev.refresh_token = Some(refresh_token.to_string());
        self.persist(&snap);
        Ok(())
    }

    pub fn find_device_by_refresh_token(&self, token: &str) -> Option<Device> {
        let snap = self.inner.lock().unwrap();
        snap.devices
            .values()
            .find(|d| d.refresh_token.as_deref() == Some(token))
            .cloned()
    }

    /// Remove a device entirely. The row disappears from the list and its
    /// tokens die with it: refresh-token lookup finds nothing and the WS
    /// handshake rejects unknown device ids. Logging in again with the same
    /// device id simply registers a fresh row.
    pub fn delete_device(&self, user_id: &str, device_id: &str) -> bool {
        let mut snap = self.inner.lock().unwrap();
        let Some(dev) = snap.devices.get(device_id) else {
            return false;
        };
        if dev.user_id != user_id {
            return false;
        }
        snap.devices.remove(device_id);
        self.persist(&snap);
        true
    }

    pub fn rename_device(&self, user_id: &str, device_id: &str, name: &str) -> bool {
        let mut snap = self.inner.lock().unwrap();
        let Some(dev) = snap.devices.get_mut(device_id) else {
            return false;
        };
        if dev.user_id != user_id {
            return false;
        }
        dev.name = name.to_string();
        self.persist(&snap);
        true
    }

    /// Record the client version reported at login. Best effort: unknown
    /// devices are ignored; the version gate reads this row on every API/WS
    /// request so old clients can be blocked after rollout without invalidating
    /// every token at once.
    pub fn set_device_client_version(&self, device_id: &str, version: &str) -> anyhow::Result<()> {
        let mut snap = self.inner.lock().unwrap();
        let Some(dev) = snap.devices.get_mut(device_id) else {
            return Ok(());
        };
        if dev.client_version.as_deref() != Some(version) {
            dev.client_version = Some(version.to_string());
            self.persist(&snap);
        }
        Ok(())
    }

    pub fn clear_device_client_version(&self, device_id: &str) -> anyhow::Result<()> {
        let mut snap = self.inner.lock().unwrap();
        let Some(dev) = snap.devices.get_mut(device_id) else {
            return Ok(());
        };
        if dev.client_version.is_some() {
            dev.client_version = None;
            self.persist(&snap);
        }
        Ok(())
    }

    pub fn touch_device(&self, device_id: &str) {
        let mut snap = self.inner.lock().unwrap();
        if let Some(dev) = snap.devices.get_mut(device_id) {
            dev.last_seen_at = Some(crate::now_iso());
        }
    }

    pub fn list_users(&self) -> Vec<User> {
        let snap = self.inner.lock().unwrap();
        let mut list: Vec<User> = snap.users.values().cloned().collect();
        list.sort_by(|a, b| a.created_at.cmp(&b.created_at));
        list
    }

    /// The user's custom quota and its expiry (both None when never set).
    pub fn get_user_quota(&self, user_id: &str) -> Option<(Option<i64>, Option<String>)> {
        let snap = self.inner.lock().unwrap();
        snap.users
            .get(user_id)
            .map(|u| (u.storage_quota_bytes, u.quota_expires_at.clone()))
    }

    pub fn set_user_quota(
        &self,
        user_id: &str,
        quota_bytes: Option<i64>,
        expires_at: Option<String>,
    ) -> anyhow::Result<()> {
        let mut snap = self.inner.lock().unwrap();
        let Some(user) = snap.users.get_mut(user_id) else {
            anyhow::bail!("user not found");
        };
        user.storage_quota_bytes = quota_bytes;
        user.quota_expires_at = expires_at;
        self.persist(&snap);
        Ok(())
    }

    pub fn create_order(&self, order: Order) -> anyhow::Result<()> {
        let mut snap = self.inner.lock().unwrap();
        if !snap.users.contains_key(&order.user_id) {
            anyhow::bail!("user not found");
        }
        snap.orders.insert(order.id.clone(), order);
        self.persist(&snap);
        Ok(())
    }

    pub fn get_order(&self, id: &str) -> Option<Order> {
        self.inner.lock().unwrap().orders.get(id).cloned()
    }

    pub fn list_orders(&self, status: Option<OrderStatus>) -> Vec<Order> {
        let snap = self.inner.lock().unwrap();
        let mut list: Vec<Order> = snap
            .orders
            .values()
            .filter(|o| status.is_none() || Some(o.status) == status)
            .cloned()
            .collect();
        list.sort_by(|a, b| a.created_at.cmp(&b.created_at));
        list
    }

    /// A user's pending upgrade order, if any. Order creation is idempotent
    /// per (plan, period): repeating the same selection returns this order,
    /// while choosing a different plan/period cancels it (see
    /// api_create_storage_order).
    pub fn pending_order_for_user(&self, user_id: &str) -> Option<Order> {
        let snap = self.inner.lock().unwrap();
        snap.orders
            .values()
            .find(|o| o.user_id == user_id && o.status == OrderStatus::Pending)
            .cloned()
    }

    pub fn update_order_status(
        &self,
        id: &str,
        status: OrderStatus,
        paid_at: Option<String>,
        admin_note: Option<String>,
    ) -> anyhow::Result<Order> {
        let mut snap = self.inner.lock().unwrap();
        let Some(order) = snap.orders.get_mut(id) else {
            anyhow::bail!("order not found");
        };
        order.status = status;
        if paid_at.is_some() {
            order.paid_at = paid_at;
        }
        if admin_note.is_some() {
            order.admin_note = admin_note;
        }
        let order = order.clone();
        self.persist(&snap);
        Ok(order)
    }

    /// 记录订单的支付渠道（下单后追加，如复用的 pending 订单改用在线支付）。
    pub fn set_order_channel(&self, id: &str, channel: &str) -> anyhow::Result<()> {
        let mut snap = self.inner.lock().unwrap();
        let Some(order) = snap.orders.get_mut(id) else {
            anyhow::bail!("order not found");
        };
        order.channel = Some(channel.to_string());
        self.persist(&snap);
        Ok(())
    }

    /// 原子履约订单：在同一把锁内完成「检查未支付 → 叠加配额 → 置为已支付」，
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
        let mut snap = self.inner.lock().unwrap();
        let order = snap.orders.get(id).cloned().context("order not found")?;
        if order.status == OrderStatus::Paid {
            return Ok(Activation::AlreadyPaid(order));
        }
        let now = chrono::Utc::now();
        let base = snap
            .users
            .get(&order.user_id)
            .and_then(|u| u.quota_expires_at.as_deref())
            .and_then(|exp| chrono::DateTime::parse_from_rfc3339(exp).ok())
            .map(|t| t.with_timezone(&chrono::Utc))
            .filter(|t| *t > now)
            .unwrap_or(now);
        let expires_at = (base + chrono::Duration::days(order.duration_days as i64))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let user = snap.users.get_mut(&order.user_id).context("user not found")?;
        user.storage_quota_bytes = Some(order.quota_bytes);
        user.quota_expires_at = Some(expires_at);
        let order = snap.orders.get_mut(id).unwrap();
        order.status = OrderStatus::Paid;
        order.paid_at = Some(crate::now_iso());
        if trade_no.is_some() {
            order.trade_no = trade_no;
        }
        if admin_note.is_some() {
            order.admin_note = admin_note;
        }
        let order = order.clone();
        self.persist(&snap);
        Ok(Activation::Fulfilled(order))
    }
    fn lease_key(user_id: &str, channel: &str) -> String {
        format!("{user_id}:{channel}")
    }

    pub fn get_remote_lease(&self, user_id: &str, channel: &str) -> Option<RemoteLease> {
        let snap = self.inner.lock().unwrap();
        snap.remote_leases.get(&Self::lease_key(user_id, channel)).cloned()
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
        let mut snap = self.inner.lock().unwrap();
        let key = Self::lease_key(user_id, channel);
        let now = chrono::Utc::now();
        let now_s = now.to_rfc3339();
        let expires = (now + chrono::Duration::seconds(ttl_seconds as i64)).to_rfc3339();
        let prev = snap.remote_leases.get(&key).cloned();
        if let Some(ref lease) = prev {
            let live = chrono::DateTime::parse_from_rfc3339(&lease.expires_at)
                .map(|t| t.with_timezone(&chrono::Utc) > now)
                .unwrap_or(false);
            if live && lease.owner_device_id != device_id {
                return None;
            }
        }
        let epoch = match prev {
            Some(ref p) if p.owner_device_id == device_id => p.epoch,
            Some(ref p) => p.epoch + 1,
            None => 1,
        };
        // The server's last cursor is authoritative on takeover; a client's
        // local cursor may be stale by hours. Only a first-ever lease seeds
        // from the client.
        let cursor = match prev {
            Some(ref p) => p.cursor.clone(),
            None => cursor.to_string(),
        };
        let manifest = match prev {
            Some(ref p) => p.manifest.clone(),
            None => manifest.to_string(),
        };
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
        snap.remote_leases.insert(key, lease.clone());
        self.persist(&snap);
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
        let mut snap = self.inner.lock().unwrap();
        let key = Self::lease_key(user_id, channel);
        let now = chrono::Utc::now();
        let now_s = now.to_rfc3339();
        {
            let lease = snap.remote_leases.get_mut(&key)?;
            if lease.owner_device_id != device_id || lease.epoch != epoch {
                return None;
            }
            let live = chrono::DateTime::parse_from_rfc3339(&lease.expires_at)
                .map(|t| t.with_timezone(&chrono::Utc) > now)
                .unwrap_or(false);
            if !live {
                return None;
            }
            lease.cursor = if cursor.is_empty() { lease.cursor.clone() } else { cursor.to_string() };
            lease.manifest = if manifest.is_empty() { lease.manifest.clone() } else { manifest.to_string() };
            lease.updated_at = now_s;
            lease.expires_at = (now + chrono::Duration::seconds(ttl_seconds as i64)).to_rfc3339();
        }
        let lease = snap.remote_leases.get(&key).cloned();
        self.persist(&snap);
        lease
    }

    pub fn release_remote_lease(&self, user_id: &str, channel: &str, device_id: &str) {
        let mut snap = self.inner.lock().unwrap();
        let key = Self::lease_key(user_id, channel);
        let owned = snap
            .remote_leases
            .get(&key)
            .map(|l| l.owner_device_id == device_id)
            .unwrap_or(false);
        if let Some(lease) = snap.remote_leases.get_mut(&key) {
            if owned {
                // Keep the cursor/manifest for the next owner; only expire
                // the write grant. Removing the row would make a takeover
                // seed from a stale client cursor.
                lease.expires_at = "1970-01-01T00:00:00Z".to_string();
                lease.updated_at = crate::now_iso();
                self.persist(&snap);
            }
        }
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
            let mut snap = db.inner.lock().unwrap();
            snap.remote_leases.get_mut("u1:weixin").unwrap().expires_at =
                "2000-01-01T00:00:00Z".to_string();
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
}
