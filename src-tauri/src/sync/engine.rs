use crate::sync::attachments::{
    blob_answer_on_cooldown, blob_dedup_key, blob_push_chunk_cursor, blob_request_on_cooldown,
    chunk_count, collect_missing_blob_hashes, mark_blob_pushed, mark_push_retry,
    migrate_note_snapshot_refs, missing_chunk_indices, note_blob_answered, note_blob_chunks_pushed,
    note_blob_request_sent,
    pending_blob_pushes, read_blob_base64, read_blob_chunk_base64, try_assemble_blob,
    write_blob_from_base64, write_incoming_chunk, MAX_CHUNKED_BLOB_BYTES,
    MAX_MAILBOX_BLOB_BYTES, PROACTIVE_PUSH_CHUNK_MAX_BYTES, RELAY_MAX_FRAME_BYTES,
};
use crate::sync::crdt::{apply_changes, current_db_version, export_changes_since, export_own_changes_since, ChangesetMessage, CrsqlChange};
use crate::sync::mailbox_client::MailboxClient;
use crate::sync::types::MailboxMessage;
use crate::sync::webrtc_peer::SyncSession;
use anyhow::{Context, Result};
use base64::Engine;
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::Mutex;
use tracing::{debug, info, warn};

/// Snapshot of the current sync session status for the UI.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SyncStatus {
    pub connected: bool,
    pub peer_device_id: Option<String>,
    pub last_sync_at: Option<String>,
    pub last_error: Option<String>,
    /// Current transport: "p2p", "mailbox", or "none".
    #[serde(default = "default_transport")]
    pub transport: String,
    /// Whether the account's initial mailbox page has been drained. This is
    /// intentionally separate from `last_sync_at`: a non-empty page proves
    /// progress, not that the archive is caught up.
    #[serde(default)]
    pub initial_sync_ready: bool,
    /// True while the mailbox has delivered a non-empty page that has not yet
    /// been followed by the empty "drained" page. Used by the UI to avoid
    /// showing "synced" during a partially-applied large snapshot.
    #[serde(default)]
    pub mailbox_syncing: bool,
    /// Number of changesets waiting in the local outbox.
    #[serde(default)]
    pub outbox_pending: i64,
    /// Cumulative row-changes successfully sent to the peer (incl. mailbox).
    #[serde(default)]
    pub pushed: i64,
    /// Cumulative row-changes received and applied from the peer (incl.
    /// mailbox and full snapshots).
    #[serde(default)]
    pub pulled: i64,
    /// Session kind: "lan" (local pairing) or "cloud" (account auto-sync).
    /// The UI shows it only on the matching tab — LAN and cloud sessions
    /// share one engine slot, so a cloud session must not light up the LAN
    /// tab and vice versa.
    #[serde(default)]
    pub kind: Option<String>,
    /// 云端存储（mailbox）配额已满：relay 以 quota_exceeded 拒收新写入，
    /// 本地更改暂存 outbox 不丢数据，扩容后重试自动恢复。进程级账号状态，
    /// 由 `get_sync_status` 并入（见 `quota_exceeded()`）。
    #[serde(default)]
    pub quota_exceeded: bool,
    /// 本设备的 discovery relay 连接是否存活。进程级状态（auto-sync proxy
    /// 维护，与 engine 会话独立），由 `get_sync_status` 并入；前端据此区分
    /// 「未连接云端」与「已连接，同步中…」。
    #[serde(default)]
    pub relay_connected: bool,
}

fn default_transport() -> String {
    "none".to_string()
}

/// 进程级「云端存储已满」标记：任一 mailbox deposit 被 relay 以
/// quota_exceeded 拒绝时置位，任一 deposit 被确认存储（说明已扩容或用量
/// 回落）时清除。账号级状态，且 auto-sync proxy 的邮箱投递路径没有 engine
/// 实例，因此放在 engine 之外的全局位置。
static QUOTA_EXCEEDED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 当前是否处于「云端存储已满」状态（见 QUOTA_EXCEEDED）。
pub fn quota_exceeded() -> bool {
    QUOTA_EXCEEDED.load(std::sync::atomic::Ordering::Relaxed)
}

pub(crate) fn set_quota_exceeded(exceeded: bool) {
    QUOTA_EXCEEDED.store(exceeded, std::sync::atomic::Ordering::Relaxed);
}

/// 进程级「discovery relay 已连接」标记：auto-sync proxy 的 discovery 连接
/// Join 成功后置位，断开/停止/被新一代 proxy 取代时清除。与 engine 会话
/// 独立（无 P2P 会话时纯邮箱路径也在同步），由 `get_sync_status` 并入。
static RELAY_CONNECTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 当前 discovery relay 连接是否存活（见 RELAY_CONNECTED）。
pub fn relay_connected() -> bool {
    RELAY_CONNECTED.load(std::sync::atomic::Ordering::Relaxed)
}

pub fn set_relay_connected(connected: bool) {
    RELAY_CONNECTED.store(connected, std::sync::atomic::Ordering::Relaxed);
}

/// 进程级「账号初始同步已完成」标记：auto-sync proxy 收到并应用第一页
/// 未满的 mailbox batch 后置位。远程渠道在账号漫游模式下要等它，避免
/// 刚启动、同步游标/去重表还没落库时就拿旧游标长轮询。
static INITIAL_SYNC_READY: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// 账号初始同步是否已完成（见 INITIAL_SYNC_READY）。
pub fn initial_sync_ready() -> bool {
    INITIAL_SYNC_READY.load(std::sync::atomic::Ordering::Relaxed)
}

pub fn set_initial_sync_ready(ready: bool) {
    INITIAL_SYNC_READY.store(ready, std::sync::atomic::Ordering::Relaxed);
}

/// Whether a non-empty mailbox page is still being drained. The empty page is
/// the relay's explicit "you are up to date" signal.
static MAILBOX_SYNCING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

pub fn mailbox_syncing() -> bool {
    MAILBOX_SYNCING.load(std::sync::atomic::Ordering::Relaxed)
}

pub fn set_mailbox_syncing(syncing: bool) {
    MAILBOX_SYNCING.store(syncing, std::sync::atomic::Ordering::Relaxed);
}

/// 进程级最近一次「与云端/对端达成一致」的时间。engine 会话的
/// `mark_synced` 与 auto-sync proxy 的邮箱 batch 路径（无 engine 实例，
/// 空 batch 即「与云端一致」的信号）都会更新它；`get_sync_status` 在会话
/// 没有 last_sync_at 时用它兜底。
static LAST_SYNC_AT: std::sync::RwLock<Option<String>> = std::sync::RwLock::new(None);

/// 进程级最近同步时间（见 LAST_SYNC_AT）。
pub fn last_sync_at() -> Option<String> {
    LAST_SYNC_AT.read().unwrap().clone()
}

/// 记录「刚刚与云端对齐」（无 engine 会话的路径调用，如 proxy 收到邮箱
/// batch——包括空 batch）。
pub fn note_synced_now() {
    *LAST_SYNC_AT.write().unwrap() = Some(crate::core::time::now_iso());
}

/// 进程级同步认证错误（设备令牌被拒：已移除/吊销）。auto-sync proxy 在
/// 认证失败后设置；`get_sync_status` 在会话没有 last_error 时并入，让
/// 同步设置页显示「重新登录」引导而不是静默断同步。
static SYNC_AUTH_ERROR: std::sync::RwLock<Option<String>> = std::sync::RwLock::new(None);

pub fn sync_auth_error() -> Option<String> {
    SYNC_AUTH_ERROR.read().unwrap().clone()
}

pub fn set_sync_auth_error(error: Option<String>) {
    *SYNC_AUTH_ERROR.write().unwrap() = error;
}

/// Wire message envelope exchanged over the sync DataChannel.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum SyncMessage {
    #[serde(rename = "changeset")]
    Changeset(ChangesetMessage),
    #[serde(rename = "full_snapshot")]
    FullSnapshot { statements: Vec<String> },
    /// zlib-compressed changeset: base64 of the deflated `ChangesetMessage`
    /// JSON. Mailbox full-history snapshots only — incremental slices stay
    /// plain JSON so receivers on older builds never lose live changes (they
    /// skip this unknown variant, which is safe: the snapshot is a periodic
    /// redundancy refresh, not the primary channel). Receivers inflate it
    /// back to `Changeset` inside `decrypt_mailbox_message`, so no other
    /// code path ever sees this variant.
    #[serde(rename = "changeset_zlib")]
    CompressedChangeset { data: String },
    #[serde(rename = "chunk")]
    Chunk {
        id: String,
        index: usize,
        total: usize,
        data: String, // base64 slice
    },
    #[serde(rename = "pull")]
    Pull,
    #[serde(rename = "attachment_request")]
    AttachmentRequest { hashes: Vec<(String, String)> },
    #[serde(rename = "attachment_payload")]
    AttachmentPayload {
        hash: String,
        ext: String,
        data: String, // base64
    },
    /// Resume request for a partially received chunked blob: the answerer
    /// deposits only the listed chunk indices.
    #[serde(rename = "attachment_chunk_request")]
    AttachmentChunkRequest {
        hash: String,
        ext: String,
        missing_indices: Vec<u32>,
    },
    /// One slice of a large blob (> MAX_MAILBOX_BLOB_BYTES). Self-describing
    /// (`index`/`total`) so chunks may arrive out of order and across
    /// sessions; the receiver stages them and assembles once all `total`
    /// slices are present.
    #[serde(rename = "attachment_chunk")]
    AttachmentChunk {
        hash: String,
        ext: String,
        index: u32,
        total: u32,
        data: String, // base64 slice
    },
    /// Encrypted content-addressed objects represent the real payload. The
    /// mailbox copy stays small so a control-channel poll cannot be blocked
    /// by multi-megabyte rows. Only E2EE clients create this variant.
    #[serde(rename = "object_ref")]
    ObjectRef { key_version: u32, objects: Vec<String> },
}

impl SyncMessage {
    /// Kind label for logs. Never Debug-dump a whole message: attachment
    /// variants carry multi-MB base64 payloads that would flood the log.
    pub fn kind_name(&self) -> &'static str {
        match self {
            SyncMessage::Changeset(_) => "changeset",
            SyncMessage::FullSnapshot { .. } => "full_snapshot",
            SyncMessage::CompressedChangeset { .. } => "changeset_zlib",
            SyncMessage::Chunk { .. } => "chunk",
            SyncMessage::Pull => "pull",
            SyncMessage::AttachmentRequest { .. } => "attachment_request",
            SyncMessage::AttachmentPayload { .. } => "attachment_payload",
            SyncMessage::AttachmentChunkRequest { .. } => "attachment_chunk_request",
            SyncMessage::AttachmentChunk { .. } => "attachment_chunk",
            SyncMessage::ObjectRef { .. } => "object_ref",
        }
    }
}

/// Short capped prefix of a raw wire message for parse-failure logs — the full
/// text can be a multi-MB base64 attachment frame.
fn wire_prefix(text: &str) -> String {
    text.chars().take(160).collect()
}

/// DataChannel messages above this size are split into chunks: WebRTC SCTP
/// rejects oversized datagrams (default max message size is 16KB, so keep a
/// conservative threshold — snapshots with hundreds of rows easily exceed it).
const MAX_WIRE_MSG: usize = 16_000;

/// Interval of the background incremental push loop (seconds). While a sync
/// session is alive, local changes are pushed to the peer on this cadence —
/// no manual "sync now" needed for continuous sync.
const SYNC_PUSH_INTERVAL_SECS: u64 = 15;

/// How long to wait for the relay's `MailboxDepositAck` before treating a
/// deposit as unconfirmed (queued to the outbox / retried). This is only the
/// floor: `deposit_await_ack` scales the wait with the payload size (large
/// frames take seconds just to transmit), capped at 60s. It is deliberately
/// longer than the 3s base: even though control frames now have priority over
/// mailbox batches, one large batch frame already in flight can still delay
/// the ACK on a slow uplink.
const MAILBOX_ACK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Short timeout for the small, priority-routed deposit-status probe.
const MAILBOX_STATUS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// JSON budget for one changeset slice deposited to the mailbox. The wire
/// frame is ~4/3 of this after encryption + base64 (plus a small envelope),
/// so a slice stays comfortably under the relay's 16 MiB hard frame cap
/// (`RELAY_MAX_FRAME_BYTES`). Larger exports are delivered as multiple
/// slices, the cursor advancing per acked slice — an unbounded single-frame
/// changeset (production: a 22MB chat-history backlog) got the connection
/// killed on every flush and blocked ALL sync for days.
const MAILBOX_CHANGESET_BUDGET_BYTES: usize = 6 * 1024 * 1024;

/// Absolute ceiling for one mailbox message's serialized JSON (changeset
/// slice or full snapshot). ~4/3 of this on the wire ≈ 10.7MB, still under
/// the relay cap with margin. A slice can only exceed this when a SINGLE row
/// is bigger than the whole budget — such rows are skipped for the mailbox
/// (a live P2P session chunks arbitrarily large rows) instead of poisoning
/// the connection.
const MAX_MAILBOX_JSON_BYTES: usize = 8 * 1024 * 1024;

/// Split a changeset into slices whose serialized JSON stays under `budget`
/// bytes, breaking only at row boundaries (a single row larger than the
/// budget forms its own slice). Rows arrive ordered by (db_version, seq), so
/// a slice's `to_db_version` is its last row's version; slices chain via
/// from/to_db_version and each acked slice can advance the delivery cursor
/// independently. The original export watermark (`cs.to_db_version`, which
/// covers filtered echo rows beyond the last kept row) is NOT preserved on
/// the slices — the caller advances to it after the final slice lands.
fn split_changeset_by_budget(cs: ChangesetMessage, budget: usize) -> Vec<ChangesetMessage> {
    let mut slices = Vec::new();
    let mut cur: Vec<CrsqlChange> = Vec::new();
    let mut cur_bytes = 0usize;
    let mut from = cs.from_db_version;
    for change in cs.changes {
        // +1 for the array comma; exact enough for a budget check.
        let row_len = serde_json::to_string(&change).map(|s| s.len() + 1).unwrap_or(1024);
        if !cur.is_empty() && cur_bytes + row_len > budget {
            let to = cur.last().map(|c| c.db_version).unwrap_or(from);
            slices.push(ChangesetMessage {
                changes: std::mem::take(&mut cur),
                from_db_version: from,
                to_db_version: to,
            });
            from = to;
            cur_bytes = 0;
        }
        cur_bytes += row_len;
        cur.push(change);
    }
    if !cur.is_empty() {
        let to = cur.last().map(|c| c.db_version).unwrap_or(from);
        slices.push(ChangesetMessage {
            changes: cur,
            from_db_version: from,
            to_db_version: to,
        });
    }
    slices
}

/// device_settings keys persisting sync progress per peer. Progress must be
/// keyed by peer: a global watermark would make a freshly reconnected peer
/// skip changes that were only delivered to a different peer.
const CURSOR_KEY_PREFIX: &str = "sync.cursor.sent.";
const SNAPSHOT_SENT_KEY_PREFIX: &str = "sync.snapshot.sent.";

/// device_settings key storing the last db_version successfully sent to a peer.
pub fn sent_cursor_key(peer_key: &str) -> String {
    format!("{CURSOR_KEY_PREFIX}{peer_key}")
}

/// device_settings key storing whether the full snapshot was already sent to a
/// peer (avoids re-sending the whole database on every reconnect).
pub fn snapshot_sent_key(peer_key: &str) -> String {
    format!("{SNAPSHOT_SENT_KEY_PREFIX}{peer_key}")
}

/// Load persisted sync progress for a peer: `(last sent db_version,
/// full_snapshot_sent)`. Unknown peers start from zero (full re-export).
pub async fn load_peer_progress(
    db: &sqlx::SqlitePool,
    peer_key: &str,
) -> (i64, bool) {
    let sent = crate::core::settings_service::get_device_setting(db, &sent_cursor_key(peer_key))
        .await
        .ok()
        .flatten()
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(0);
    let snapshot_sent = crate::core::settings_service::get_device_setting(
        db,
        &snapshot_sent_key(peer_key),
    )
    .await
    .ok()
    .flatten()
    .map(|v| v == "1")
    .unwrap_or(false);
    (sent, snapshot_sent)
}

/// Reassembles chunked messages on the receiving side.
struct ChunkAssembler {
    parts: HashMap<String, (usize, Vec<Option<Vec<u8>>>)>,
}

impl ChunkAssembler {
    fn new() -> Self {
        Self {
            parts: HashMap::new(),
        }
    }

    /// Feed one chunk; returns the full message bytes when complete.
    fn push(&mut self, id: &str, index: usize, total: usize, data: &str) -> Option<Vec<u8>> {
        use base64::Engine as _;
        let entry = self
            .parts
            .entry(id.to_string())
            .or_insert_with(|| (total, vec![None; total]));
        if index >= total {
            return None;
        }
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(data)
            .unwrap_or_default();
        entry.1[index] = Some(decoded);
        if entry.1.iter().all(|p| p.is_some()) {
            let mut out = Vec::new();
            for part in &entry.1 {
                if let Some(p) = part {
                    out.extend_from_slice(p);
                }
            }
            self.parts.remove(id);
            return Some(out);
        }
        None
    }
}

/// Manages a single sync session with a peer: WebRTC DataChannel + CR-SQLite changesets + blobs.
pub struct SyncEngine {
    session: Arc<SyncSession>,
    db: SqlitePool,
    app_data_dir: PathBuf,
    last_sent_db_version: Mutex<i64>,
    last_applied_db_version: Mutex<i64>,
    status: Mutex<SyncStatus>,
    mailbox: Option<MailboxClient>,
    /// Control-role relay connection used exclusively for ephemeral sync
    /// control messages. Data messages never travel here.
    control: Option<crate::sync::relay_client::RelayClient>,
    self_device_id: Option<String>,
    sync_key: Option<[u8; crate::sync::crypto::SYNC_KEY_LEN]>,
    full_snapshot_sent: Mutex<bool>,
    assembler: std::sync::Mutex<ChunkAssembler>,
    /// Set by `stop()`; message handlers spawned by `start()` bail out when
    /// set, so a "disconnected" engine stops applying peer data even though
    /// the callback closures still hold an Arc to this engine.
    stopped: std::sync::atomic::AtomicBool,
    /// Session kind: "lan" / "cloud" / "unknown" (see SyncStatus::kind).
    kind: String,
    /// Stable identity of the peer used to persist sync progress
    /// (device id, or "lan" when unknown).
    peer_key: String,
}

impl SyncEngine {
    pub fn new(
        session: Arc<SyncSession>,
        db: SqlitePool,
        app_data_dir: PathBuf,
        peer_device_id: Option<String>,
    ) -> Self {
        Self {
            session,
            db,
            app_data_dir,
            last_sent_db_version: Mutex::new(0),
            last_applied_db_version: Mutex::new(0),
            status: Mutex::new(SyncStatus {
                connected: true,
                peer_device_id,
                transport: "p2p".to_string(),
                ..Default::default()
            }),
            mailbox: None,
            control: None,
            self_device_id: None,
            sync_key: None,
            full_snapshot_sent: Mutex::new(false),
            assembler: std::sync::Mutex::new(ChunkAssembler::new()),
            stopped: std::sync::atomic::AtomicBool::new(false),
            kind: "unknown".to_string(),
            peer_key: String::new(),
        }
    }

    /// Tag this session as a LAN pairing or cloud auto-sync session.
    pub fn with_kind(mut self, kind: &str) -> Self {
        self.kind = kind.to_string();
        self
    }

    /// Set the stable peer identity used to persist sync progress. Falls back
    /// to the peer device id; callers with a LAN guest that carries no id may
    /// pass an explicit key.
    pub fn with_peer_key(mut self, peer_key: &str) -> Self {
        self.peer_key = peer_key.to_string();
        self
    }

    /// Restore persisted sync progress for the peer: the last db_version
    /// already sent to it and whether the full snapshot was delivered. New
    /// sessions then only send the delta instead of the whole history.
    pub fn with_peer_progress(mut self, sent_db_version: i64, snapshot_sent: bool) -> Self {
        *self.last_sent_db_version.get_mut() = sent_db_version;
        *self.full_snapshot_sent.get_mut() = snapshot_sent;
        self
    }

    /// Stop this engine: mark it stopped so in-flight handlers bail out,
    /// close the WebRTC connection and shut down the mailbox transport.
    /// Safe to call multiple times.
    pub async fn stop(&self) {
        self.stopped.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = self.session.close().await;
        if let Some(mb) = &self.mailbox {
            mb.shutdown();
        }
        self.status.lock().await.connected = false;
        info!("sync engine stopped");
    }

    /// Send a message, splitting it into chunks when it exceeds the SCTP
    /// datagram limit.
    async fn send_message(&self, msg: &SyncMessage) -> Result<()> {
        if crate::sync::control_channel::is_control_message(msg) {
            anyhow::bail!(
                "control message {} must use the control channel, not the data channel",
                msg.kind_name()
            );
        }
        let json = serde_json::to_string(msg).context("serialize sync message")?;
        if json.len() <= MAX_WIRE_MSG {
            info!(bytes = json.len(), "sending sync message");
            return self.session.send_text(json).await.context("send sync message");
        }
        let id = uuid::Uuid::new_v4().to_string();
        let bytes = json.into_bytes();
        let total = bytes.len().div_ceil(MAX_WIRE_MSG);
        info!(bytes = bytes.len(), total, "splitting large sync message into chunks");
        for (index, part) in bytes.chunks(MAX_WIRE_MSG).enumerate() {
            use base64::Engine as _;
            let chunk = SyncMessage::Chunk {
                id: id.clone(),
                index,
                total,
                data: base64::engine::general_purpose::STANDARD.encode(part),
            };
            let chunk_json = serde_json::to_string(&chunk).context("serialize chunk")?;
            self.session
                .send_text(chunk_json)
                .await
                .with_context(|| format!("send chunk {index}/{total}"))?;
        }
        Ok(())
    }

    /// Attach an encrypted mailbox transport. When set, changes that cannot be
    /// sent over the DataChannel fall back to the mailbox.
    pub fn with_mailbox(mut self, mailbox: MailboxClient) -> Self {
        self.mailbox = Some(mailbox);
        self
    }

    /// Attach the control-role relay connection. Control messages use this
    /// connection exclusively; the mailbox and WebRTC data channel carry data.
    pub fn with_control(
        mut self,
        relay: crate::sync::relay_client::RelayClient,
        self_device_id: &str,
    ) -> Self {
        self.control = Some(relay);
        self.self_device_id = Some(self_device_id.to_string());
        self
    }

    /// Send control over the relay control WebSocket, or over the LAN
    /// dedicated control data channel. When neither exists (legacy peer or
    /// old tests), callers may explicitly use the legacy data-channel path.
    async fn send_control_over_transport(&self, msg: &SyncMessage) -> Result<()> {
        if self.control.is_some() {
            return self.send_control_message(msg).await;
        }
        if self.session.has_control_channel() {
            let json = serde_json::to_string(msg).context("serialize control message")?;
            return self
                .session
                .send_control_text(json)
                .await
                .context("send control data channel");
        }
        anyhow::bail!("control transport unavailable");
    }

    /// Send a control message over the control channel. Returns an error when
    /// no control transport is attached; callers may fall back to the legacy
    /// LAN data-channel control path only when no control transport exists.
    async fn send_control_message(&self, msg: &SyncMessage) -> Result<()> {
        let Some(relay) = &self.control else {
            anyhow::bail!("control transport unavailable");
        };
        let Some(self_id) = &self.self_device_id else {
            anyhow::bail!("self device id unavailable");
        };
        let Some(key) = &self.sync_key else {
            anyhow::bail!("sync key unavailable");
        };
        let peer = self
            .status
            .lock()
            .await
            .peer_device_id
            .clone()
            .ok_or_else(|| anyhow::anyhow!("peer device id unavailable"))?;
        crate::sync::control_channel::send_control(relay, key, self_id, &peer, msg)
    }

    /// Send a control message to an explicit peer. Used when the data path
    /// (mailbox) identified the peer separately from the active P2P status.
    async fn send_control_message_to(&self, peer_device_id: &str, msg: &SyncMessage) -> Result<()> {
        let Some(relay) = &self.control else {
            if self.session.has_control_channel() {
                let json = serde_json::to_string(msg).context("serialize control message")?;
                return self
                    .session
                    .send_control_text(json)
                    .await
                    .context("send control data channel");
            }
            anyhow::bail!("control transport unavailable");
        };
        let Some(self_id) = &self.self_device_id else {
            anyhow::bail!("self device id unavailable");
        };
        let Some(key) = &self.sync_key else {
            anyhow::bail!("sync key unavailable");
        };
        crate::sync::control_channel::send_control(relay, key, self_id, peer_device_id, msg)
    }

    /// Set the account sync key used to encrypt mailbox payloads.
    pub fn with_sync_key(mut self, key: [u8; crate::sync::crypto::SYNC_KEY_LEN]) -> Self {
        self.sync_key = Some(key);
        self
    }

    pub async fn status(&self) -> SyncStatus {
        let mut s = self.status.lock().await.clone();
        s.kind = Some(self.kind.clone());
        s
    }

    pub async fn mark_synced(&self) {
        let now = crate::core::time::now_iso();
        self.status.lock().await.last_sync_at = Some(now.clone());
        *LAST_SYNC_AT.write().unwrap() = Some(now);
    }

    /// Persist the sent watermark for this peer so a future session (or the
    /// offline mailbox path) can resume from here instead of re-exporting the
    /// whole history. Best-effort: failures only log.
    async fn persist_sent_cursor(&self) {
        if self.peer_key.is_empty() {
            return;
        }
        let v = *self.last_sent_db_version.lock().await;
        let _ = crate::core::settings_service::set_device_setting(
            &self.db,
            &sent_cursor_key(&self.peer_key),
            &v.to_string(),
        )
        .await;
    }

    async fn persist_snapshot_sent(&self) {
        if self.peer_key.is_empty() {
            return;
        }
        let _ = crate::core::settings_service::set_device_setting(
            &self.db,
            &snapshot_sent_key(&self.peer_key),
            "1",
        )
        .await;
    }

    pub async fn set_connected(&self, connected: bool) {
        self.status.lock().await.connected = connected;
    }

    pub async fn set_last_error(&self, error: Option<String>) {
        self.status.lock().await.last_error = error;
    }

    /// Send the current local changeset to the peer.
    pub async fn push(&self) -> Result<()> {
        let since = *self.last_sent_db_version.lock().await;
        // Incremental pushes export own-site rows only: foreign-site rows in
        // range are echoes of what we just received and must not bounce back.
        let msg = export_own_changes_since(&self.db, since).await?;
        if msg.changes.is_empty() {
            info!("no local changes to push");
            return Ok(());
        }
        let sent = msg.changes.len() as i64;
        let envelope = SyncMessage::Changeset(msg);
        self.send_message(&envelope).await.context("send changeset")?;
        *self.last_sent_db_version.lock().await = envelope.to_db_version().unwrap_or(since);
        self.persist_sent_cursor().await;
        self.status.lock().await.pushed += sent;
        self.mark_synced().await;
        info!(
            to_db_version = envelope.to_db_version().unwrap_or(since),
            "pushed changeset"
        );
        Ok(())
    }

    /// Request missing blobs after a changeset has been applied.
    ///
    /// Tries the live DataChannel first; if that fails and a mailbox transport
    /// is attached, deposits the request into the peer's mailbox so offline
    /// devices can fetch PDFs/attachments when they come back online. Blobs
    /// with partial chunk staging are requested as `AttachmentChunkRequest`
    /// (resume: only the missing indices), the rest as one `AttachmentRequest`.
    async fn request_missing_blobs(&self) -> Result<()> {
        // E2EE accounts keep attachments in the durable cloud catalog. Try
        // that first; the peer path remains only as a fallback for legacy
        // accounts or a manifest that has not caught up yet.
        if let Some(key) = self.sync_key {
            if let Err(e) =
                crate::commands::e2ee::fill_missing_blobs_from_cloud(&self.db, &self.app_data_dir, &key)
                    .await
            {
                tracing::warn!(error = %e.message, "cloud attachment fetch failed; falling back to peer");
            }
        }
        let missing = collect_missing_blob_hashes(&self.db, &self.app_data_dir).await?;
        if missing.is_empty() {
            return Ok(());
        }
        // Throttle: every applied changeset lands here, so a batch of N
        // changesets would otherwise fire N identical full-list requests —
        // each one answered with the full blob set by the peer.
        let peer_key = self
            .status
            .lock()
            .await
            .peer_device_id
            .clone()
            .unwrap_or_default();
        if blob_request_on_cooldown(&peer_key) {
            return Ok(());
        }
        let msgs = blob_request_messages(&self.app_data_dir, missing);
        if msgs.is_empty() {
            return Ok(());
        }
        note_blob_request_sent(&peer_key);
        info!(count = msgs.len(), "requesting missing blobs");
        for msg in &msgs {
            self.send_control_over_transport(msg)
                .await
                .context("send control attachment request")?;
        }
        Ok(())
    }

    /// Receive and apply a changeset from the peer.
    pub async fn handle_changeset(&self, msg: ChangesetMessage) -> Result<()> {
        let applied_rows = apply_changes(&self.db, &msg).await? as i64;
        let mut applied = self.last_applied_db_version.lock().await;
        *applied = applied.max(msg.to_db_version);
        drop(applied);
        self.status.lock().await.pulled += applied_rows;
        self.mark_synced().await;
        // Notify the frontend only when rows actually changed; a changeset
        // fully filtered out by LWW/sync-scope must not trigger a reload.
        if applied_rows > 0 {
            crate::sync::emit_remote_applied(applied_rows);
        }
        self.request_missing_blobs().await?;
        Ok(())
    }

    /// Handle an attachment-related message from the peer.
    pub async fn handle_attachment_message(
        &self,
        msg: SyncMessage,
        allow_control: bool,
    ) -> Result<()> {
        if !allow_control
            && matches!(
                msg,
                SyncMessage::AttachmentRequest { .. }
                    | SyncMessage::AttachmentChunkRequest { .. }
            )
        {
            warn!(
                kind = msg.kind_name(),
                "ignoring attachment request received over WebRTC data channel; requests must use the control channel"
            );
            return Ok(());
        }
        match msg {
            SyncMessage::AttachmentRequest { hashes } => {
                info!(count = hashes.len(), "received blob request");
                for (hash, ext) in hashes {
                    // Dedup: the same hash may be requested by several queued
                    // request messages; answer it once per cooldown window.
                    if blob_answer_on_cooldown(&hash) {
                        continue;
                    }
                    match read_blob_base64(&self.app_data_dir, &hash, &ext) {
                        Ok(Some(data)) => {
                            // Route through send_message: real PDFs/blobs exceed
                            // the SCTP datagram limit and must be chunked.
                            let payload = SyncMessage::AttachmentPayload {
                                hash: hash.clone(),
                                ext: ext.clone(),
                                data,
                            };
                            let mut answered = false;
                            if let Err(e) = self.send_message(&payload).await {
                                // DataChannel unavailable: fall back to the
                                // mailbox (chunked when oversized) when we know
                                // which peer asked and have a mailbox transport.
                                let peer = self.status.lock().await.peer_device_id.clone();
                                match (&self.mailbox, &self.sync_key, peer) {
                                    (Some(mailbox), Some(key), Some(peer)) => {
                                        warn!(error = %e, hash = %hash, "data channel failed; serving blob over mailbox");
                                        serve_blob_over_mailbox(
                                            &self.db,
                                            &self.app_data_dir,
                                            key,
                                            mailbox.relay(),
                                            &peer,
                                            &hash,
                                            &ext,
                                            None,
                                        )
                                        .await;
                                        answered = true;
                                    }
                                    _ => warn!(error = %e, hash = %hash, "failed to send blob payload"),
                                }
                            } else {
                                answered = true;
                            }
                            if answered {
                                note_blob_answered(&hash);
                            }
                        }
                        Ok(None) => warn!(hash = %hash, "peer requested blob we do not have"),
                        Err(e) => warn!(error = %e, hash = %hash, "failed to read blob"),
                    }
                }
            }
            SyncMessage::AttachmentChunkRequest {
                hash,
                ext,
                missing_indices,
            } => {
                // Resume request: serve only the missing slices over the mailbox.
                let peer = self.status.lock().await.peer_device_id.clone();
                match (&self.mailbox, &self.sync_key, peer) {
                    (Some(mailbox), Some(key), Some(peer)) => {
                        serve_blob_over_mailbox(
                            &self.db,
                            &self.app_data_dir,
                            key,
                            mailbox.relay(),
                            &peer,
                            &hash,
                            &ext,
                            Some(missing_indices),
                        )
                        .await;
                    }
                    _ => warn!(hash = %hash, "chunk request without mailbox transport; ignored"),
                }
            }
            SyncMessage::AttachmentPayload { hash, ext, data } => {
                if let Err(e) = write_blob_from_base64(&self.app_data_dir, &hash, &ext, &data) {
                    warn!(error = %e, hash = %hash, "failed to write received blob");
                }
            }
            SyncMessage::AttachmentChunk {
                hash,
                ext,
                index,
                total,
                data,
            } => {
                receive_blob_chunk(&self.app_data_dir, &hash, &ext, index, total, &data);
            }
            _ => {}
        }
        Ok(())
    }

    /// One-shot bidirectional sync: push then pull. Records the outcome in
    /// `last_error` so the UI can show the failure reason.
    pub async fn sync_once(&self) -> Result<()> {
        match self.sync_once_inner().await {
            Ok(()) => {
                self.status.lock().await.last_error = None;
                Ok(())
            }
            Err(e) => {
                self.status.lock().await.last_error = Some(e.to_string());
                Err(e)
            }
        }
    }

    async fn sync_once_inner(&self) -> Result<()> {
        info!("sync_once starting");
        // First time on this connection: send a full-history changeset
        // (everything in crsql_changes since db_version 0, tombstones
        // included) so pre-existing history reaches the peer. The receiver
        // runs it through the same cr-sqlite merge as incremental sync, so
        // rows deleted on either side stay deleted — plain INSERT snapshots
        // used to resurrect them. Idempotent, so re-sending is harmless.
        {
            let mut sent = self.full_snapshot_sent.lock().await;
            if !*sent {
                let msg = export_changes_since(&self.db, 0).await?;
                if !msg.changes.is_empty() {
                    let count = msg.changes.len();
                    self.send_message(&SyncMessage::Changeset(msg))
                        .await
                        .context("send full-history changeset")?;
                    info!(count, "sent full-history changeset");
                    self.persist_snapshot_sent().await;
                }
                *sent = true;
            }
        }
        self.push().await?;
        // Request peer changes by sending a lightweight pull request. Cloud
        // sessions must use the control channel; only LAN sessions without a
        // control transport retain the old DataChannel fallback.
        let msg = SyncMessage::Pull;
        self.send_control_over_transport(&msg)
            .await
            .context("send control pull request")?;
        self.mark_synced().await;
        info!("sync_once done");
        Ok(())
    }

    /// Handle a decrypted mailbox message: apply the changeset (and any
    /// attachment request/response), then ack.
    pub async fn handle_mailbox_message(&self, mb_msg: MailboxMessage) -> Result<()> {
        let Some(mailbox) = &self.mailbox else {
            return Ok(());
        };
        let Some(key) = &self.sync_key else {
            return Ok(());
        };
        use base64::Engine as _;
        let nonce = base64::engine::general_purpose::STANDARD
            .decode(&mb_msg.nonce)
            .context("decode nonce")?;
        let ciphertext = base64::engine::general_purpose::STANDARD
            .decode(&mb_msg.ciphertext)
            .context("decode ciphertext")?;
        let plaintext = crate::sync::crypto::decrypt_bytes(key, &nonce, &ciphertext)
            .map_err(anyhow::Error::msg)?;
        let envelope: SyncMessage = serde_json::from_slice(&plaintext).context("parse changeset")?;
        let envelope = expand_object_ref(&self.db, key, envelope).await?;
        match envelope {
            SyncMessage::Changeset(cs) => {
                self.handle_changeset(cs).await?;
                info!(from = %mb_msg.from_device_id, "applied mailbox changeset");
                // The changeset may reference blobs (paper PDFs, note images)
                // that the mailbox path does not automatically carry. Request
                // them from the sender so they arrive as follow-up mailbox
                // messages.
                if let Err(e) = self.request_missing_blobs_from(&mb_msg.from_device_id).await {
                    warn!(error = %e, from = %mb_msg.from_device_id, "mailbox blob request failed");
                }
            }
            SyncMessage::Pull => {
                warn!(
                    from = %mb_msg.from_device_id,
                    "ignoring control pull received through mailbox; control messages must use the control channel"
                );
            }
            SyncMessage::FullSnapshot { statements } => {
                // A peer shipped its whole database through the mailbox so
                // pre-CRR history (rows that never appear in crsql_changes)
                // reaches a device that has never had a P2P session.
                match crate::sync::crdt::apply_full_snapshot(&self.db, &statements).await {
                    Ok(applied) => {
                        let applied = applied as i64;
                        info!(count = applied, "applied mailbox full snapshot");
                        if applied > 0 {
                            self.status.lock().await.pulled += applied;
                            self.mark_synced().await;
                            crate::sync::emit_remote_applied(applied);
                        }
                        // Snapshot rows may reference blobs (paper PDFs, note
                        // images) the mailbox does not carry — request them
                        // from the sender, same as the changeset branch.
                        if let Err(e) =
                            self.request_missing_blobs_from(&mb_msg.from_device_id).await
                        {
                            warn!(error = %e, from = %mb_msg.from_device_id, "mailbox blob request after snapshot failed");
                        }
                    }
                    Err(e) => warn!(error = %e, "apply mailbox full snapshot failed"),
                }
            }
            attachment_msg @ (SyncMessage::AttachmentPayload { .. }
            | SyncMessage::AttachmentChunk { .. }) => {
                if let Err(e) = self.handle_attachment_data_message(attachment_msg).await {
                    warn!(error = %e, from = %mb_msg.from_device_id, "mailbox attachment data failed");
                }
            }
            SyncMessage::AttachmentRequest { .. } | SyncMessage::AttachmentChunkRequest { .. } => {
                warn!(
                    from = %mb_msg.from_device_id,
                    "ignoring attachment request received through mailbox; requests must use the control channel"
                );
            }
            other => warn!(kind = other.kind_name(), "ignoring unsupported mailbox message"),
        }
        mailbox.ack(vec![mb_msg.id]).await.ok();
        self.set_transport("mailbox").await;
        Ok(())
    }

    /// Request missing blobs from a specific peer via mailbox. Blobs with
    /// partial chunk staging resume via `AttachmentChunkRequest` (only the
    /// missing indices); the rest go in one `AttachmentRequest`.
    async fn request_missing_blobs_from(&self, peer_device_id: &str) -> Result<()> {
        if let Some(key) = self.sync_key {
            if let Err(e) =
                crate::commands::e2ee::fill_missing_blobs_from_cloud(&self.db, &self.app_data_dir, &key)
                    .await
            {
                tracing::warn!(error = %e.message, "cloud attachment fetch failed; falling back to peer");
            }
        }
        if blob_request_on_cooldown(peer_device_id) {
            return Ok(());
        }
        let missing = collect_missing_blob_hashes(&self.db, &self.app_data_dir).await?;
        if missing.is_empty() {
            return Ok(());
        }
        let msgs = blob_request_messages(&self.app_data_dir, missing);
        if msgs.is_empty() {
            return Ok(());
        }
        note_blob_request_sent(peer_device_id);
        info!(count = msgs.len(), to = %peer_device_id, "requesting missing blobs over control channel");
        for msg in &msgs {
            // The peer id for this data-connection path is the sender of the
            // mailbox message. The engine's control transport routes to the
            // active peer, so use the explicit destination form here.
            self.send_control_message_to(peer_device_id, msg).await?;
        }
        Ok(())
    }

    /// Handle attachment payload data that arrived through the mailbox. Only
    /// data variants are accepted; requests are control and are rejected here.
    async fn handle_attachment_data_message(&self, msg: SyncMessage) -> Result<()> {
        match msg {
            SyncMessage::AttachmentPayload { hash, ext, data } => {
                write_blob_from_base64(&self.app_data_dir, &hash, &ext, &data)?;
            }
            SyncMessage::AttachmentChunk {
                hash,
                ext,
                index,
                total,
                data,
            } => {
                receive_blob_chunk(&self.app_data_dir, &hash, &ext, index, total, &data);
            }
            other => {
                anyhow::bail!("non-data attachment message in mailbox: {}", other.kind_name());
            }
        }
        Ok(())
    }

    /// Retry delivering queued outbox messages; drop ones that succeed.
    /// The outbox stores the ciphertext base64-encoded (see `write_outbox`);
    /// the flush validates and re-sends it as-is — feeding the base64 text
    /// through `deposit_encrypted` would double-encode it and the peer could
    /// never decrypt it.
    pub async fn flush_outbox(&self) -> Result<()> {
        let Some(mailbox) = &self.mailbox else {
            return Ok(());
        };
        flush_outbox_with(&self.db, mailbox.relay()).await
    }

    async fn set_transport(&self, transport: &str) {
        self.status.lock().await.transport = transport.to_string();
    }    /// Start continuous sync in the background.
    pub fn start(self: Arc<Self>) {
        let engine = self.clone();
        // Mark the session disconnected when the peer closes the channel, so
        // the UI stops showing "connected" and manual syncs fail fast with a
        // meaningful state instead of a dead-channel send error.
        self.session.on_close({
            let engine = engine.clone();
            move || {
                let engine = engine.clone();
                tokio::spawn(async move {
                    engine.status.lock().await.connected = false;
                    info!("sync engine connection closed by peer");
                });
            }
        });
        let control_engine = engine.clone();
        self.session.on_message(move |text| {
            let engine = engine.clone();
            tokio::spawn(async move {
                if engine.stopped.load(std::sync::atomic::Ordering::Relaxed) {
                    return;
                }
                match serde_json::from_str::<SyncMessage>(&text) {
                    Ok(SyncMessage::Pull) => {
                        warn!("ignoring control pull received over WebRTC data channel");
                    }
                    Ok(SyncMessage::Chunk {
                        id,
                        index,
                        total,
                        data,
                    }) => {
                        let complete = {
                            let mut asm = engine.assembler.lock().unwrap();
                            asm.push(&id, index, total, &data)
                        };
                        if let Some(bytes) = complete {
                            match serde_json::from_slice::<SyncMessage>(&bytes) {
                                Ok(SyncMessage::Changeset(cs)) => {
                                    if let Err(e) = engine.handle_changeset(cs).await {
                                        warn!(error = %e, "apply chunked changeset failed");
                                    }
                                }
                                Ok(SyncMessage::FullSnapshot { statements }) => {
                                    match crate::sync::crdt::apply_full_snapshot(&engine.db, &statements).await {
                                        Ok(applied) => {
                                            let applied = applied as i64;
                                            if applied > 0 {
                                                engine.status.lock().await.pulled += applied;
                                                crate::sync::emit_remote_applied(applied);
                                            }
                                            // A snapshot can bring in rows (e.g. note
                                            // Markdown referencing `blobs/...`) without a
                                            // following changeset; request the referenced
                                            // files explicitly or they never arrive.
                                            if let Err(e) = engine.request_missing_blobs().await {
                                                warn!(error = %e, "request missing blobs after chunked snapshot failed");
                                            }
                                        }
                                        Err(e) => {
                                            warn!(error = %e, "apply chunked snapshot failed");
                                        }
                                    }
                                }
                                Ok(SyncMessage::Pull) => {
                                    warn!("ignoring chunked control pull received over WebRTC data channel");
                                }
                                Ok(
                                    msg @ (SyncMessage::AttachmentRequest { .. }
                                    | SyncMessage::AttachmentPayload { .. }
                                    | SyncMessage::AttachmentChunkRequest { .. }
                                    | SyncMessage::AttachmentChunk { .. }),
                                ) => {
                                    if let Err(e) = engine.handle_attachment_message(msg, false).await {
                                        warn!(error = %e, "handle chunked attachment message failed");
                                    }
                                }
                                Ok(other) => warn!(kind = other.kind_name(), "unexpected chunked message"),
                                Err(e) => warn!(error = %e, "parse chunked message failed"),
                            }
                        }
                    }
                    Ok(SyncMessage::Changeset(cs)) => {
                        if let Err(e) = engine.handle_changeset(cs).await {
                            warn!(error = %e, "apply changeset failed");
                        }
                    }
                    // Mailbox-only wire format; inflate defensively if a peer
                    // ever sends it over the DataChannel.
                    Ok(env @ SyncMessage::CompressedChangeset { .. }) => {
                        match inflate_envelope(env) {
                            Ok(SyncMessage::Changeset(cs)) => {
                                if let Err(e) = engine.handle_changeset(cs).await {
                                    warn!(error = %e, "apply compressed changeset failed");
                                }
                            }
                            Ok(other) => warn!(kind = other.kind_name(), "unexpected inflated message"),
                            Err(e) => warn!(error = %e, "inflate compressed changeset failed"),
                        }
                    }
                    Ok(SyncMessage::FullSnapshot { statements }) => {
                        match crate::sync::crdt::apply_full_snapshot(&engine.db, &statements).await {
                            Ok(applied) => {
                                let applied = applied as i64;
                                if applied > 0 {
                                    engine.status.lock().await.pulled += applied;
                                    crate::sync::emit_remote_applied(applied);
                                }
                                // Request blob files referenced by the snapshot
                                // (note images, paper PDFs) — see above.
                                if let Err(e) = engine.request_missing_blobs().await {
                                    warn!(error = %e, "request missing blobs after snapshot failed");
                                }
                            }
                            Err(e) => {
                                warn!(error = %e, "apply full snapshot failed");
                            }
                        }
                    }
                    Ok(
                        msg @ (SyncMessage::AttachmentRequest { .. }
                        | SyncMessage::AttachmentPayload { .. }
                        | SyncMessage::AttachmentChunkRequest { .. }
                        | SyncMessage::AttachmentChunk { .. }),
                    ) => {
                        if let Err(e) = engine.handle_attachment_message(msg, false).await {
                            warn!(error = %e, "handle attachment message failed");
                        }
                    }
                    Ok(SyncMessage::ObjectRef { key_version, .. }) => {
                        warn!(key_version, "unexpected object_ref over P2P transport");
                    }
                    Err(e) => warn!(error = %e, text_len = text.len(), text_prefix = %wire_prefix(&text), "failed to parse sync message"),
                }
            });
        });

        // LAN sessions use a dedicated WebRTC control data channel. Only
        // control variants are accepted there; data variants are ignored.
        self.session.on_control_message({
            let engine = control_engine.clone();
            move |text| {
                let engine = engine.clone();
                tokio::spawn(async move {
                    if engine.stopped.load(std::sync::atomic::Ordering::Relaxed) {
                        return;
                    }
                    match serde_json::from_str::<SyncMessage>(&text) {
                        Ok(SyncMessage::Pull) => {
                            if let Err(e) = engine.push().await {
                                warn!(error = %e, "push failed for control pull");
                            }
                        }
                        Ok(msg @ (SyncMessage::AttachmentRequest { .. }
                        | SyncMessage::AttachmentChunkRequest { .. })) => {
                            if let Err(e) = engine.handle_attachment_message(msg, true).await {
                                warn!(error = %e, "handle control attachment request failed");
                            }
                        }
                        Ok(other) => warn!(
                            kind = other.kind_name(),
                            "ignoring non-control message on control data channel"
                        ),
                        Err(e) => warn!(error = %e, "failed to parse control data channel message"),
                    }
                });
            }
        });

        let engine = self.clone();
        self.session.on_close(move || {
            let engine = engine.clone();
            tokio::spawn(async move {
                engine.set_connected(false).await;
                engine.set_transport("none").await;
                warn!("sync data channel closed");
            });
        });

        // Route encrypted mailbox batches into the same changeset pipeline;
        // relay Error messages surface in the engine status.
        if let Some(mailbox) = &self.mailbox {
            let engine = self.clone();
            let err_engine = self.clone();
            mailbox.on_batch(
                move |messages| {
                    let engine = engine.clone();
                    tokio::spawn(async move {
                        for msg in messages {
                            if let Err(e) = engine.handle_mailbox_message(msg).await {
                                warn!(error = %e, "handle mailbox message failed");
                            }
                        }
                    });
                },
                move |err| {
                    let engine = err_engine.clone();
                    tokio::spawn(async move {
                        warn!(error = %err, "mailbox relay error");
                        engine.set_last_error(Some(format!("relay: {err}"))).await;
                    });
                },
            );
        }

        // Continuous incremental sync: while the session is alive, push local
        // changes to the peer on a fixed cadence and drain the encrypted
        // outbox. `push` is a no-op when there is nothing new, so an idle
        // session costs one cheap query per tick.
        {
            let engine = self.clone();
            tokio::spawn(async move {
                let mut ticker = tokio::time::interval(std::time::Duration::from_secs(
                    SYNC_PUSH_INTERVAL_SECS,
                ));
                ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    ticker.tick().await;
                    if engine.stopped.load(std::sync::atomic::Ordering::Relaxed) {
                        break;
                    }
                    if !engine.status().await.connected {
                        // Marked disconnected (channel died / peer closed).
                        // Keep probing: only a message that actually crosses
                        // the wire proves the channel recovered (e.g. after a
                        // transient send failure). `push()` with nothing new
                        // returns Ok without sending anything, so it must not
                        // be used as the probe — on a dead channel it would
                        // flip the status back to "已连接" (host stopped, but
                        // the guest shows connected again). A `Pull` request is
                        // tiny and always hits the wire.
                        let probe = SyncMessage::Pull;
                        let probe_result = engine.send_control_over_transport(&probe).await;
                        if let Err(e) = probe_result {
                            warn!(error = %e, "push probe failed; still disconnected");
                            continue;
                        }
                        engine.set_connected(true).await;
                        engine.set_last_error(None).await;
                        continue;
                    }
                    if let Err(e) = engine.push().await {
                        // A real send failure means the peer is unreachable —
                        // surface it immediately so the UI does not keep
                        // showing "已连接" while syncs fail.
                        warn!(error = %e, "periodic push failed; marking session disconnected");
                        engine.set_connected(false).await;
                        engine.set_last_error(Some(e.to_string())).await;
                        continue;
                    }
                    if engine.mailbox.is_some() {
                        if let Err(e) = engine.flush_outbox().await {
                            warn!(error = %e, "periodic outbox flush failed");
                        }
                    }
                }
            });
        }
    }
}

/// Outbox rows are abandoned after this many delivery attempts — a message
/// that fails 50 times is poison (undeliverable), and retrying it forever
/// would let the outbox grow without bound while the relay is unreachable.
const MAX_OUTBOX_RETRIES: i64 = 50;

/// Process-level outbox-flush backoff. When a flush hits a transport-level
/// failure (ack timeout / send failure), the next flush is held off for a
/// growing window (10s, doubling on each consecutive failure, capped at 5
/// minutes) instead of retransmitting the whole backlog on every proxy tick —
/// production burned ~1GB of uplink re-sending a 13.4MB outbox every 10s
/// while the relay was congested. In-memory only: there is a single relay
/// connection per process and congestion is a property of the connection,
/// not of any outbox row. Reset as soon as any row is acked (or a flush
/// completes without transport failures).
static FLUSH_BACKOFF: std::sync::Mutex<Option<FlushBackoff>> = std::sync::Mutex::new(None);

struct FlushBackoff {
    next_flush_at: std::time::Instant,
    current: std::time::Duration,
}

const FLUSH_BACKOFF_INITIAL: std::time::Duration = std::time::Duration::from_secs(10);
const FLUSH_BACKOFF_MAX: std::time::Duration = std::time::Duration::from_secs(5 * 60);

/// Whether the outbox flush is currently held off by the backoff window.
fn flush_backoff_active() -> bool {
    let guard = FLUSH_BACKOFF.lock().unwrap();
    match &*guard {
        Some(b) => std::time::Instant::now() < b.next_flush_at,
        None => false,
    }
}

/// Record a transport-level flush failure: start the backoff, or double it on
/// consecutive failures (capped at FLUSH_BACKOFF_MAX).
fn flush_backoff_record_failure() {
    let mut guard = FLUSH_BACKOFF.lock().unwrap();
    let current = guard
        .as_ref()
        .map(|b| (b.current * 2).min(FLUSH_BACKOFF_MAX))
        .unwrap_or(FLUSH_BACKOFF_INITIAL);
    *guard = Some(FlushBackoff {
        next_flush_at: std::time::Instant::now() + current,
        current,
    });
}

/// Clear the backoff (any acknowledged row, or a flush without transport
/// failures, proves the connection is healthy again).
fn flush_backoff_reset() {
    *FLUSH_BACKOFF.lock().unwrap() = None;
}

/// Drop outbox rows that can never be delivered: poison messages (too many
/// retries) and expired ones (the relay keeps mailbox messages for the same
/// TTL anyway, so older payloads would be dropped on arrival).
async fn prune_outbox(db: &SqlitePool) -> Result<()> {
    let poisoned = sqlx::query("DELETE FROM sync_outbox WHERE retry_count >= ?")
        .bind(MAX_OUTBOX_RETRIES)
        .execute(db)
        .await
        .context("prune poisoned outbox rows")?
        .rows_affected();
    if poisoned > 0 {
        warn!(count = poisoned, "dropped poisoned outbox messages");
    }

    let rows: Vec<(String, i64, String)> =
        sqlx::query_as("SELECT id, ttl_seconds, created_at FROM sync_outbox")
            .fetch_all(db)
            .await
            .context("read outbox for expiry sweep")?;
    let now = chrono::Utc::now();
    for (id, ttl_seconds, created_at) in rows {
        let expired = chrono::DateTime::parse_from_rfc3339(&created_at)
            .map(|t| t.with_timezone(&chrono::Utc) + chrono::Duration::seconds(ttl_seconds) < now)
            .unwrap_or(false);
        if expired {
            sqlx::query("DELETE FROM sync_outbox WHERE id = ?")
                .bind(&id)
                .execute(db)
                .await
                .context("drop expired outbox row")?;
            info!(id = %id, "dropped expired outbox message");
        }
    }
    Ok(())
}

/// Deliver queued outbox messages through the given relay connection; drop
/// rows that are delivered, bump `retry_count` on explicit rejection. A dead
/// transport (send failure / ack timeout) does NOT count against the message
/// — it is not poison, just early; the row's TTL bounds how long it can
/// linger. Free function so the command layer can flush without a live
/// engine.
///
/// The stored ciphertext/nonce are already base64 in the exact form the
/// deposit payload expects; they are only validated here. Re-sending reuses
/// the stored `message_id`, so the relay dedupes retransmits of a deposit it
/// already stored (idempotent retry).
/// Record why a queued batch failed so the "查看待投递" dialog can explain it.
/// Transport outages don't bump `retry_count` (they are not poison messages),
/// but still update `last_attempt_at`/`last_error` for diagnostics.
async fn mark_outbox_failure(db: &SqlitePool, id: &str, error: &str, bump_retry: bool) {
    let _ = sqlx::query(
        "UPDATE sync_outbox
         SET last_error = ?, last_attempt_at = ?, retry_count = COALESCE(retry_count, 0) + ?
         WHERE id = ?",
    )
    .bind(error.chars().take(300).collect::<String>())
    .bind(crate::core::time::now_iso())
    .bind(if bump_retry { 1i64 } else { 0 })
    .bind(id)
    .execute(db)
    .await;
}

pub async fn flush_outbox_with(
    db: &SqlitePool,
    relay: &crate::sync::relay_client::RelayClient,
) -> Result<()> {
    // Backoff window after a transport-level failure: fast-return instead of
    // re-sending the whole backlog on every tick while the relay is down.
    if flush_backoff_active() {
        debug!("outbox flush skipped: transport backoff active");
        return Ok(());
    }
    prune_outbox(db).await?;
    let rows: Vec<(String, String, String, String, i64, Option<String>, i64)> = sqlx::query_as(
        "SELECT id, to_device_id, ciphertext, nonce, ttl_seconds, message_id, retry_count FROM sync_outbox ORDER BY created_at LIMIT 50",
    )
    .fetch_all(db)
    .await
    .context("read outbox")?;
    let mut any_acked = false;
    let mut transport_failed = false;
    for (id, to_device_id, ciphertext, nonce, ttl_seconds, message_id, _retries) in rows {
        if base64::engine::general_purpose::STANDARD.decode(&ciphertext).is_err()
            || base64::engine::general_purpose::STANDARD.decode(&nonce).is_err()
        {
            warn!(id = %id, "outbox row is not valid base64; dropping");
            sqlx::query("DELETE FROM sync_outbox WHERE id = ?")
                .bind(&id)
                .execute(db)
                .await?;
            continue;
        }
        // Undeliverable dead letter: the relay hard-closes the connection on
        // any frame over its 16 MiB cap, before an ack can exist — so this
        // row would be retransmitted forever, killing the connection on every
        // flush (production: a 22MB chat-history changeset looping for days,
        // blocking ALL sync). Drop it. Changeset rows are re-exported in
        // slices by `deliver_changes_mailbox` (the cursor never advanced past
        // them); blob payloads are re-served chunked when the peer re-asks.
        if ciphertext.len() + nonce.len() + 256 > RELAY_MAX_FRAME_BYTES {
            warn!(
                id = %id,
                bytes = ciphertext.len(),
                "outbox row exceeds relay frame cap; dropping undeliverable message"
            );
            sqlx::query("DELETE FROM sync_outbox WHERE id = ?")
                .bind(&id)
                .execute(db)
                .await?;
            continue;
        }
        // Rows written before the message_id column existed get a stable id
        // now, so later flushes retry with the SAME id.
        let message_id = match message_id {
            Some(m) => m,
            None => {
                let m = uuid::Uuid::new_v4().to_string();
                sqlx::query("UPDATE sync_outbox SET message_id = ? WHERE id = ?")
                    .bind(&m)
                    .bind(&id)
                    .execute(db)
                    .await?;
                m
            }
        };
        // A previous flush may have stored this id but lost its ACK. Ask the
        // relay before uploading the payload again; this is what lets an
        // outbox row survive delayed ACKs and reconnects without a full
        // re-upload. Status is a small priority RPC on protocol v4+.
        if relay.supports_deposit_status() {
            match relay.deposit_status(&message_id, MAILBOX_STATUS_TIMEOUT).await {
                Ok(true) => {
                    sqlx::query("DELETE FROM sync_outbox WHERE id = ?")
                        .bind(&id)
                        .execute(db)
                        .await?;
                    any_acked = true;
                    info!(id = %id, to = %to_device_id, "outbox row already stored; reconciled");
                    continue;
                }
                Ok(false) => {}
                Err(e @ (crate::sync::relay_client::AckError::TimedOut
                    | crate::sync::relay_client::AckError::SendFailed(_))) => {
                    // Do not immediately re-upload a payload whose status we
                    // could not confirm; keep the row for the next probe.
                    mark_outbox_failure(db, &id, &format!("状态查询未确认：{e}"), false).await;
                    warn!(id = %id, error = %e, "outbox status unconfirmed; pausing flush");
                    transport_failed = true;
                    break;
                }
                Err(crate::sync::relay_client::AckError::Rejected(e)) => {
                    // Unsupported/transient status error: fall through to the
                    // normal idempotent deposit rather than blocking sync.
                    warn!(id = %id, error = %e, "outbox status probe rejected; trying deposit");
                }
            }
        }
        let ack_result = relay
            .deposit_await_ack(
                crate::sync::types::MailboxDepositPayload {
                    to_device_id: to_device_id.clone(),
                    ciphertext,
                    nonce,
                    ttl_seconds: Some(ttl_seconds.max(0) as u64),
                    message_id: Some(message_id.clone()),
                    dedup_key: None,
                    slot: None,
                    // Outbox rows store only ciphertext; a retry cannot recover
                    // object ids from the encrypted envelope. Keeping it
                    // unindexed is the conservative path.
                    object_refs: None,
                },
                MAILBOX_ACK_TIMEOUT,
            )
            .await;
        match ack_result {
            Ok(()) => {
                sqlx::query("DELETE FROM sync_outbox WHERE id = ?")
                    .bind(&id)
                    .execute(db)
                    .await?;
                any_acked = true;
                info!(id = %id, to = %to_device_id, "outbox message delivered (acked)");
            }
            Err(e @ crate::sync::relay_client::AckError::Rejected(_))
                if e.is_quota_exceeded() =>
            {
                // 云端存储已满：保留该行但不计 retry_count —— 这不是 poison
                // 消息，计入次数会在 50 次后被 prune_outbox 丢弃（丢数据）。
                // 账号级配额对后续所有行同样生效，直接停止本轮 flush；消息
                // 留在 outbox，扩容后下一次 flush 自动恢复。
                set_quota_exceeded(true);
                mark_outbox_failure(db, &id, "云端存储已满，等待扩容后重试", false).await;
                warn!(id = %id, "outbox deposit rejected: quota exceeded; will retry after upgrade");
                break;
            }
            Err(crate::sync::relay_client::AckError::Rejected(e)) => {
                // Explicitly rejected (e.g. per-device target not in the room):
                // keep the row for a later retry — the peer may join later.
                mark_outbox_failure(db, &id, &e, true).await;
                warn!(id = %id, error = %e, "outbox deposit rejected; will retry");
            }
            Err(e @ (crate::sync::relay_client::AckError::TimedOut
                | crate::sync::relay_client::AckError::SendFailed(_))) => {
                // The deposit may already be durable even though its ACK was
                // delayed/lost (for example behind a large inbound batch).
                // Reconcile by id before declaring the transport unhealthy.
                if relay.supports_deposit_status() {
                    match relay.deposit_status(&message_id, MAILBOX_STATUS_TIMEOUT).await {
                        Ok(true) => {
                            sqlx::query("DELETE FROM sync_outbox WHERE id = ?")
                                .bind(&id)
                                .execute(db)
                                .await?;
                            any_acked = true;
                            info!(id = %id, to = %to_device_id, "outbox message reconciled via status");
                            continue;
                        }
                        Ok(false) => {}
                        Err(status_err) => {
                            warn!(id = %id, error = %status_err, "outbox status reconciliation failed");
                        }
                    }
                }
                // Unconfirmed: the transport is likely down. Stop the flush —
                // every remaining row would only time out again, and stalling
                // here blocks the sync loop. The retry count is NOT bumped:
                // a transport outage does not make the message poison. The
                // process-level backoff below keeps the next flush from
                // re-sending the whole backlog on the very next tick.
                mark_outbox_failure(db, &id, &format!("连接中断，等待网络恢复：{e}"), false).await;
                warn!(id = %id, error = %e, "outbox deposit unconfirmed; pausing flush");
                transport_failed = true;
                break;
            }
        }
    }
    if any_acked || !transport_failed {
        flush_backoff_reset();
    } else {
        flush_backoff_record_failure();
    }
    if any_acked {
        // 有 deposit 被确认存储，说明配额已恢复（扩容或用量回落）。
        set_quota_exceeded(false);
    }
    Ok(())
}

/// Encrypt and deposit local changes for `to_device_id` into its mailbox via
/// `relay`. Resumes from the peer's persisted cursor and advances it on
/// success; on a dead transport the changeset is queued into the outbox.
/// Used by the auto-sync proxy so changes reach a peer that is currently
/// offline — the relay stores them until the peer next connects.
pub async fn deliver_changes_mailbox(
    db: &SqlitePool,
    relay: &crate::sync::relay_client::RelayClient,
    key: &[u8; crate::sync::crypto::SYNC_KEY_LEN],
    to_device_id: &str,
    peer_key: &str,
) -> Result<i64> {
    use base64::Engine as _;
    let (since, _) = load_peer_progress(db, peer_key).await;
    // Backpressure: an undelivered outbox row for this target means a previous
    // deposit failed. Re-exporting the same (never-advanced) range and
    // queueing another copy on every tick would grow the outbox without bound
    // while the relay is unreachable — `flush_outbox_with` retries the queued
    // row instead.
    let pending: i64 = sqlx::query_scalar("SELECT count(*) FROM sync_outbox WHERE to_device_id = ?")
        .bind(to_device_id)
        .fetch_one(db)
        .await
        .context("check outbox backpressure")?;
    if pending > 0 {
        return Ok(since);
    }
    let changes = export_own_changes_since(db, since).await?;
    if changes.changes.is_empty() {
        return Ok(since);
    }
    // The export watermark covers filtered echo rows beyond the last own row;
    // advance to it once the final slice lands.
    let final_to = changes.to_db_version;
    // Slice the export so no single frame can exceed the relay's hard cap.
    let slices = split_changeset_by_budget(changes, MAILBOX_CHANGESET_BUDGET_BYTES);
    let n_slices = slices.len();
    let mut cursor = since;
    for (i, slice) in slices.into_iter().enumerate() {
        let slice_to = slice.to_db_version;
        let slice_rows = slice.changes.len();
        let cursor_target = if i + 1 == n_slices { final_to } else { slice_to };
        let summary = summarize_changeset(&slice);
        let message = SyncMessage::Changeset(slice);
        let json = serde_json::to_string(&message).context("serialize")?;
        let e2ee_active = crate::commands::e2ee::local_e2ee_state(db).await == "active";
        if !e2ee_active && json.len() > MAX_MAILBOX_JSON_BYTES {
            // Only reachable when a SINGLE row exceeds the whole budget (e.g.
            // a chat message with megabytes of inline base64). No frame can
            // ever carry it — the relay kills oversized frames on sight.
            // Skip it for the mailbox (P2P chunks rows of any size) instead
            // of poisoning the connection on every tick; the cursor still
            // advances so later changes are not blocked behind it.
            warn!(
                bytes = json.len(),
                to = %to_device_id,
                "changeset slice exceeds relay frame cap; skipping (P2P will carry it)"
            );
            let _ = crate::core::settings_service::set_device_setting(
                db,
                &sent_cursor_key(peer_key),
                &cursor_target.to_string(),
            )
            .await;
            cursor = cursor_target;
            continue;
        }
        let sealed = seal_mailbox_payload(db, key, &message).await?;
        let (ciphertext, nonce) = (sealed.ciphertext, sealed.nonce);
        // The message_id is fixed BEFORE the deposit so an outbox retry reuses it
        // (relay-side dedupe makes the retry idempotent even when the original
        // deposit was stored but its ack was lost).
        let message_id = uuid::Uuid::new_v4().to_string();
        let payload = crate::sync::types::MailboxDepositPayload {
            to_device_id: to_device_id.to_string(),
            ciphertext: base64::engine::general_purpose::STANDARD.encode(&ciphertext),
            nonce: base64::engine::general_purpose::STANDARD.encode(&nonce),
            // Account-archive WAL rows omit the TTL: on a v3 relay they never
            // expire (reclaimed by the next checkpoint commit); older relays
            // apply their 7-day default. Per-device deposits keep the
            // explicit 7-day TTL.
            ttl_seconds: if to_device_id.is_empty() { None } else { Some(7 * 24 * 3600) },
            message_id: Some(message_id.clone()),
            dedup_key: None,
            slot: None,
            object_refs: Some(sealed.object_refs),
        };
        // Advance the cursor ONLY after the relay acknowledges the deposit is
        // durably stored. A rejected deposit (e.g. per-device target not in room)
        // or a missing ack (dead transport) queues the slice for retry instead
        // of silently losing it behind an advanced watermark. Already-acked
        // slices keep their progress — only the failed slice is queued.
        match relay.deposit_await_ack(payload, MAILBOX_ACK_TIMEOUT).await {
            Ok(()) => {
                let _ = crate::core::settings_service::set_device_setting(
                    db,
                    &sent_cursor_key(peer_key),
                    &cursor_target.to_string(),
                )
                .await;
                info!(to = %to_device_id, to_db_version = cursor_target, slice = i + 1, n_slices, rows = slice_rows, "changeset slice deposited to mailbox (offline, acked)");
                // deposit 被确认存储，说明配额已恢复（扩容或用量回落）。
                set_quota_exceeded(false);
                cursor = cursor_target;
            }
            Err(e) => {
                if e.is_quota_exceeded() {
                    // 云端存储已满：标记同步状态（无 engine 实例时也生效）；
                    // changeset 照常入 outbox，扩容后 flush 自动恢复。
                    set_quota_exceeded(true);
                }
                warn!(to = %to_device_id, error = %e, slice = i + 1, n_slices, "mailbox deposit unacknowledged; queuing to outbox");
                write_outbox_row(
                    db,
                    to_device_id,
                    &ciphertext,
                    &nonce,
                    &message_id,
                    Some(&summary),
                    Some(&e.to_string()),
                )
                .await?;
                break;
            }
        }
    }
    Ok(cursor)
}

/// device_settings keys tracking the last checkpoint/snapshot. On v3 relays
/// the WAL is durable, so `sync.checkpoint.db_version` alone drives a
/// compaction decision (checkpoint when the WAL grew enough); it is separate
/// from the legacy keys so the FIRST v3 connection always establishes a
/// generation even when a legacy snapshot watermark exists. On legacy relays
/// the snapshot doubles as the TTL'd durability net: re-deposit on change, or
/// unchanged every ~3 days to refresh the TTL.
const SNAPSHOT_DB_VERSION_KEY: &str = "sync.snapshot.db_version";
const SNAPSHOT_AT_KEY: &str = "sync.snapshot.at";
const CHECKPOINT_DB_VERSION_KEY: &str = "sync.checkpoint.db_version";
const SNAPSHOT_TTL_REFRESH_SECS: i64 = 3 * 24 * 3600;

/// Checkpoint thresholds (v3 relays): deposit a new checkpoint once the WAL
/// grew past the last one by this many rows. Below the row floor, fall back
/// to a byte estimate so few-but-huge edits (e.g. a multi-MB inline payload)
/// still trigger a checkpoint; the O(1) row check keeps idle ticks cheap.
const CHECKPOINT_MIN_ROWS: i64 = 1500;
const CHECKPOINT_MIN_WAL_BYTES: i64 = 8 * 1024 * 1024;

/// Estimated WAL bytes since `since` (row payloads dominate). Runs only when
/// the cheap row-delta gate was inconclusive.
async fn wal_bytes_since(db: &SqlitePool, since: i64) -> Result<i64> {
    let bytes: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(LENGTH(pk) + LENGTH(cid) + LENGTH(COALESCE(val, ''))), 0)
         FROM crsql_changes WHERE db_version > ?",
    )
    .bind(since)
    .fetch_one(db)
    .await?;
    Ok(bytes)
}

/// Serialize a changeset, zlib-deflate it and wrap it in the compressed
/// envelope. Returns the final wire JSON (base64 payload included).
fn compressed_changeset_envelope(cs: &ChangesetMessage) -> Result<String> {
    use base64::Engine as _;
    use std::io::Write as _;
    let json = serde_json::to_string(cs).context("serialize changeset")?;
    let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    enc.write_all(json.as_bytes()).context("compress changeset")?;
    let zipped = enc.finish().context("finish changeset compression")?;
    serde_json::to_string(&SyncMessage::CompressedChangeset {
        data: base64::engine::general_purpose::STANDARD.encode(&zipped),
    })
    .context("serialize compressed envelope")
}

/// Inflate a compressed changeset envelope back to the plain `Changeset`
/// variant so every downstream consumer is compression-agnostic.
fn inflate_envelope(env: SyncMessage) -> Result<SyncMessage> {
    use base64::Engine as _;
    use std::io::Read as _;
    let SyncMessage::CompressedChangeset { data } = env else {
        return Ok(env);
    };
    let zipped = base64::engine::general_purpose::STANDARD
        .decode(&data)
        .context("decode compressed changeset")?;
    let mut json = String::new();
    flate2::read::ZlibDecoder::new(&zipped[..])
        .read_to_string(&mut json)
        .context("decompress changeset")?;
    let cs = serde_json::from_str(&json).context("parse compressed changeset")?;
    Ok(SyncMessage::Changeset(cs))
}

/// Checkpoint the full change history (everything in `crsql_changes` since
/// db_version 0 — including tombstones, which CR-SQLite backfills for
/// pre-CRR rows at registration), encrypt it as a changeset, and deposit it
/// into the ACCOUNT-LEVEL archive so any device of the account — including
/// one that never had a P2P session — can pick up the complete library. The
/// receiver applies it through the same cr-sqlite merge as incremental sync
/// (delete-wins preserved). Deliberately does NOT touch `sync.cursor.sent.*`:
/// the delta cursor is managed exclusively by `deliver_changes_mailbox`.
///
/// The payload is zlib-compressed; if even the compressed envelope exceeds
/// the relay frame budget it is sliced at row boundaries like the incremental
/// path. Gating depends on the relay protocol (ServerHello):
/// - v3+: WAL rows are durable, so a checkpoint is pure compaction — deposit
///   one when the WAL grew by `CHECKPOINT_MIN_ROWS` / `CHECKPOINT_MIN_WAL_BYTES`
///   since the last checkpoint. Slices carry slot metadata; the relay
///   atomically replaces the sender's older generation and purges the covered
///   WAL once the final slice lands.
/// - legacy: the archive TTLs everything at 7 days, so the snapshot doubles
///   as the durability net — re-deposit when the data changed, or unchanged
///   every ~3 days to refresh the TTL.
///
/// Caller contract: increment delivery and checkpoints are driven from the
/// same task (the auto-sync proxy loop), so no WAL row can interleave between
/// the checkpoint export and its slices — the relay purges WAL by deposit
/// order.
pub async fn deliver_full_snapshot_mailbox(
    db: &SqlitePool,
    relay: &crate::sync::relay_client::RelayClient,
    key: &[u8; crate::sync::crypto::SYNC_KEY_LEN],
) -> Result<()> {
    use base64::Engine as _;
    // E2EE accounts bootstrap from the encrypted object snapshot/manifest;
    // never push a full history changeset through the legacy mailbox path.
    let e2ee_state = crate::commands::e2ee::local_e2ee_state(db).await;
    if e2ee_state != "none" && !e2ee_state.is_empty() {
        return Ok(());
    }

    let state_slots = match relay.protocol_version() {
        // ServerHello has not arrived yet (fresh connection): capability is
        // unknown, and a slot-less deposit on a v3 relay would be stored as a
        // PERMANENT WAL row — repeated TTL-refresh snapshots would accumulate
        // instead of expiring. Defer to the next tick (2h) or reconnect, by
        // which time the handshake has resolved.
        None => return Ok(()),
        Some(v) => v >= 3,
    };
    if state_slots {
        let last_checkpoint = crate::core::settings_service::get_device_setting(db, CHECKPOINT_DB_VERSION_KEY)
            .await
            .ok()
            .flatten()
            .and_then(|v| v.parse::<i64>().ok());
        match last_checkpoint {
            None => {} // first v3 checkpoint: establish the generation
            Some(v) => {
                let delta = current_db_version(db).await? - v;
                if delta <= 0 {
                    return Ok(());
                }
                // Few rows changed: cheap O(1) gate passed, estimate bytes to
                // catch few-but-huge edits before paying for a full export.
                if delta < CHECKPOINT_MIN_ROWS
                    && wal_bytes_since(db, v).await? < CHECKPOINT_MIN_WAL_BYTES
                {
                    return Ok(());
                }
            }
        }
    } else {
        let last_version = crate::core::settings_service::get_device_setting(db, SNAPSHOT_DB_VERSION_KEY)
            .await
            .ok()
            .flatten()
            .and_then(|v| v.parse::<i64>().ok());
        let last_fresh = crate::core::settings_service::get_device_setting(db, SNAPSHOT_AT_KEY)
            .await
            .ok()
            .flatten()
            .and_then(|v| chrono::DateTime::parse_from_rfc3339(&v).ok())
            .map(|t| (chrono::Utc::now() - t.with_timezone(&chrono::Utc)).num_seconds() < SNAPSHOT_TTL_REFRESH_SECS)
            .unwrap_or(false);
        // Cheap gate first: crsql_db_version is O(1), the full-history scan
        // below is not — skip it entirely when nothing changed.
        if last_fresh && last_version == Some(current_db_version(db).await?) {
            return Ok(());
        }
    }

    let changes = export_changes_since(db, 0).await?;
    if changes.changes.is_empty() {
        return Ok(());
    }
    let exported_to = changes.to_db_version;
    let rows = changes.changes.len();

    // Fast path: one compressed envelope covers the whole history. Fallback:
    // slice the raw export by the same row-boundary budget as the incremental
    // path and compress each slice — the archive never hits the frame cap no
    // matter how large the library grows.
    let single = compressed_changeset_envelope(&changes)?;
    let envelopes = if single.len() <= MAX_MAILBOX_JSON_BYTES {
        vec![single]
    } else {
        let mut out = Vec::new();
        for slice in split_changeset_by_budget(changes, MAILBOX_CHANGESET_BUDGET_BYTES) {
            let env = compressed_changeset_envelope(&slice)?;
            if env.len() > MAX_MAILBOX_JSON_BYTES {
                // A single incompressible row bigger than the whole budget:
                // no frame can ever carry it. Skip the slice (a live P2P
                // session chunks rows of any size) instead of poisoning the
                // archive deposit; the watermark below is NOT recorded, so
                // the next tick retries.
                warn!(rows = slice.changes.len(), "snapshot slice exceeds relay frame cap even compressed; skipping");
                return Ok(());
            }
            out.push(env);
        }
        out
    };
    let n_slices = envelopes.len();
    let group = uuid::Uuid::new_v4().to_string();
    for (i, envelope) in envelopes.into_iter().enumerate() {
        let bytes = envelope.len();
        let (ciphertext, nonce) =
            crate::sync::crypto::encrypt_bytes(key, envelope.as_bytes()).map_err(anyhow::Error::msg)?;
        let payload = crate::sync::types::MailboxDepositPayload {
            to_device_id: String::new(), // account-level archive
            ciphertext: base64::engine::general_purpose::STANDARD.encode(&ciphertext),
            nonce: base64::engine::general_purpose::STANDARD.encode(&nonce),
            // No explicit TTL: v3 relays keep slot slices (30 days while the
            // group is incomplete, permanent once committed); legacy relays
            // apply their 7-day default, matching the old behavior.
            ttl_seconds: None,
            message_id: Some(uuid::Uuid::new_v4().to_string()),
            dedup_key: None,
            slot: if state_slots {
                Some(crate::sync::types::SlotMeta {
                    group: group.clone(),
                    index: i as u32,
                    total: n_slices as u32,
                })
            } else {
                None
            },
            object_refs: Some(Vec::new()),
        };
        // Record the skip-watermark only when every slice is durably stored;
        // an unacknowledged deposit retries on the next tick instead of
        // suppressing refreshes for data that never landed.
        match relay.deposit_await_ack(payload, MAILBOX_ACK_TIMEOUT).await {
            Ok(()) => {
                set_quota_exceeded(false);
                info!(rows, bytes, slice = i + 1, n_slices, "snapshot slice deposited to account archive (acked)");
            }
            Err(e) => {
                if e.is_quota_exceeded() {
                    set_quota_exceeded(true);
                }
                warn!(error = %e, slice = i + 1, n_slices, "snapshot deposit unacknowledged; will retry on next tick");
                return Ok(());
            }
        }
    }
    let version_key = if state_slots {
        CHECKPOINT_DB_VERSION_KEY
    } else {
        SNAPSHOT_DB_VERSION_KEY
    };
    let _ = crate::core::settings_service::set_device_setting(
        db,
        version_key,
        &exported_to.to_string(),
    )
    .await;
    let _ = crate::core::settings_service::set_device_setting(
        db,
        SNAPSHOT_AT_KEY,
        &crate::core::time::now_iso(),
    )
    .await;
    Ok(())
}

/// Decrypt one mailbox message into its wire envelope (no side effects).
pub async fn decrypt_mailbox_message(
    key: &[u8; crate::sync::crypto::SYNC_KEY_LEN],
    msg: &crate::sync::types::MailboxMessage,
) -> Result<SyncMessage> {
    use base64::Engine as _;
    let nonce = base64::engine::general_purpose::STANDARD
        .decode(&msg.nonce)
        .context("decode nonce")?;
    let ciphertext = base64::engine::general_purpose::STANDARD
        .decode(&msg.ciphertext)
        .context("decode ciphertext")?;
    let plaintext = crate::sync::crypto::decrypt_bytes(key, &nonce, &ciphertext)
        .map_err(anyhow::Error::msg)?;
    let envelope: SyncMessage = serde_json::from_slice(&plaintext).context("parse changeset")?;
    inflate_envelope(envelope)
}

/// Threshold above which an E2EE mailbox payload is offloaded to encrypted
/// object storage and replaced by a tiny object reference.
const E2EE_OBJECT_OFFLOAD_THRESHOLD: usize = 256 * 1024;
const E2EE_OBJECT_CHUNK_BYTES: usize = 1024 * 1024;

/// Serialize one wire message and encrypt it for the mailbox. For an active
/// E2EE account, large payloads are split into encrypted objects; only a
/// small `ObjectRef` travels through the mailbox. Non-E2EE accounts keep the
/// legacy inline path.
struct SealedMailboxPayload {
    ciphertext: Vec<u8>,
    nonce: [u8; crate::sync::crypto::NONCE_LEN],
    object_refs: Vec<String>,
}

async fn seal_mailbox_payload(
    db: &SqlitePool,
    key: &[u8; crate::sync::crypto::SYNC_KEY_LEN],
    msg: &SyncMessage,
) -> Result<SealedMailboxPayload> {
    if crate::sync::control_channel::is_control_message(msg) {
        anyhow::bail!(
            "control message {} must use the control channel, not the mailbox",
            msg.kind_name()
        );
    }
    let json = serde_json::to_string(msg).context("serialize mailbox sync message")?;
    if json.len() > E2EE_OBJECT_OFFLOAD_THRESHOLD {
        if let Some(key_version) = crate::commands::e2ee::active_key_version(db).await {
            if crate::commands::e2ee::local_e2ee_state(db).await == "active" {
                let root = crate::sync::e2ee::AccountRootKey::from_bytes(*key);
                let objects = crate::commands::e2ee::upload_chunked(
                    db,
                    key_version,
                    &root,
                    json.as_bytes(),
                    E2EE_OBJECT_CHUNK_BYTES,
                    None,
                    None,
                )
                .await
                .map_err(|e| anyhow::anyhow!(e.message))?;
                let reference = SyncMessage::ObjectRef {
                    key_version,
                    objects: objects.clone(),
                };
                let ref_json = serde_json::to_vec(&reference).context("serialize object ref")?;
                let (ciphertext, nonce) =
                    crate::sync::crypto::encrypt_bytes(key, &ref_json)
                        .map_err(anyhow::Error::msg)?;
                return Ok(SealedMailboxPayload {
                    ciphertext,
                    nonce,
                    object_refs: objects,
                });
            }
        }
    }
    let (ciphertext, nonce) =
        crate::sync::crypto::encrypt_bytes(key, json.as_bytes()).map_err(anyhow::Error::msg)?;
    Ok(SealedMailboxPayload {
        ciphertext,
        nonce,
        object_refs: Vec::new(),
    })
}

/// Decrypt an object-reference envelope into the real message. Object refs
/// carry the client-side encrypted chunks; the relay never has the key.
async fn expand_object_ref(
    db: &SqlitePool,
    key: &[u8; crate::sync::crypto::SYNC_KEY_LEN],
    mut envelope: SyncMessage,
) -> Result<SyncMessage> {
    for _ in 0..4 {
        match envelope {
            SyncMessage::ObjectRef { key_version, objects } => {
                let root = crate::sync::e2ee::AccountRootKey::from_bytes(*key);
                let (bytes, _) = crate::commands::e2ee::download_chunks(
                    db,
                    key_version,
                    &root,
                    &objects,
                )
                .await
                .map_err(|e| anyhow::anyhow!(e.message))?;
                envelope = serde_json::from_slice(&bytes).context("parse object-ref payload")?;
            }
            other => return Ok(other),
        }
    }
    anyhow::bail!("too many nested object references")
}

/// Decrypt one mailbox message and apply its changeset locally. Returns the
/// parsed envelope so callers can react to `Pull` requests.
#[cfg(test)]
pub async fn decrypt_and_apply_mailbox_message(
    db: &SqlitePool,
    key: &[u8; crate::sync::crypto::SYNC_KEY_LEN],
    msg: &crate::sync::types::MailboxMessage,
) -> Result<SyncMessage> {
    let envelope = decrypt_mailbox_message(key, msg).await?;
    if let SyncMessage::Changeset(cs) = &envelope {
        apply_changes(db, cs).await?;
    }
    Ok(envelope)
}

/// device_settings key recording the highest db_version already applied from
/// account-level archive messages sent by a given device.
pub fn account_applied_cursor_key(from_device_id: &str) -> String {
    format!("sync.cursor.applied.account.{from_device_id}")
}

/// Encrypt and deposit a sync message for a specific peer through a relay
/// connection. Used by the mailbox-only path (no live P2P DataChannel).
/// `dedup_key` (blob payloads/chunks only) lets the relay skip storing a
/// second copy of content another device of the account already deposited.
async fn deposit_sync_message_to(
    db: &SqlitePool,
    relay: &crate::sync::relay_client::RelayClient,
    key: &[u8; crate::sync::crypto::SYNC_KEY_LEN],
    to_device_id: &str,
    msg: &SyncMessage,
    dedup_key: Option<String>,
) -> Result<()> {
    use base64::Engine as _;
    let sealed = seal_mailbox_payload(db, key, msg).await?;
    let (ciphertext, nonce) = (sealed.ciphertext, sealed.nonce);
    relay
        .send(crate::sync::types::RelayClientMsg::MailboxDeposit {
            payload: crate::sync::types::MailboxDepositPayload {
                to_device_id: to_device_id.to_string(),
                ciphertext: base64::engine::general_purpose::STANDARD.encode(&ciphertext),
                nonce: base64::engine::general_purpose::STANDARD.encode(&nonce),
                ttl_seconds: Some(7 * 24 * 3600),
                message_id: Some(uuid::Uuid::new_v4().to_string()),
                dedup_key,
                slot: None,
                object_refs: Some(sealed.object_refs),
            },
        })
        .context("deposit sync message to mailbox")
}

/// Decrypt and apply a batch of mailbox messages, then acknowledge them.
/// `Pull` requests are answered by depositing our changeset back through the
/// same relay connection. Account-level messages (the offline archive shared
/// by every device of the account) are filtered by a per-sender applied
/// cursor so repeated fetches are no-ops. Used by the auto-sync proxy so a
/// freshly logged-in device picks up changes its peers deposited while it was
/// offline — no P2P session required.
pub async fn handle_mailbox_batch(
    db: &SqlitePool,
    app_data_dir: &std::path::Path,
    key: &[u8; crate::sync::crypto::SYNC_KEY_LEN],
    relay: &crate::sync::relay_client::RelayClient,
    control_relay: &crate::sync::relay_client::RelayClient,
    self_device_id: &str,
    messages: Vec<crate::sync::types::MailboxMessage>,
) -> Result<()> {
    let mut ack_ids = Vec::with_capacity(messages.len());
    let mut ack_seen = HashSet::with_capacity(messages.len());
    let mut applied_changes: i64 = 0;
    for mb_msg in messages {
        // The relay may redeliver an account message until it observes the
        // ACK. Never apply/ack the same id twice inside one batch; the relay
        // makes repeated ACKs idempotent too, but this avoids wasted work.
        if !ack_seen.insert(mb_msg.id.clone()) {
            continue;
        }
        ack_ids.push(mb_msg.id.clone());
        let envelope = match decrypt_mailbox_message(key, &mb_msg).await {
            Ok(e) => e,
            Err(e) => {
                warn!(error = %e, from = %mb_msg.from_device_id, "mailbox message decrypt failed");
                continue;
            }
        };
        // Object references are resolved before ACKing, so a failed download
        // leaves the relay row pending and it will be retried.
        let envelope = match expand_object_ref(db, key, envelope).await {
            Ok(e) => e,
            Err(e) => {
                warn!(error = %e, from = %mb_msg.from_device_id, "mailbox object-ref resolution failed");
                continue;
            }
        };
        match envelope {
            SyncMessage::Changeset(cs) => {
                if mb_msg.account_level {
                    // Account-level archive: skip what we already applied from
                    // this sender, then record the new watermark.
                    let cursor_key = account_applied_cursor_key(&mb_msg.from_device_id);
                    let applied: i64 =
                        crate::core::settings_service::get_device_setting(db, &cursor_key)
                            .await
                            .ok()
                            .flatten()
                            .and_then(|v| v.parse().ok())
                            .unwrap_or(0);
                    if cs.to_db_version <= applied {
                        continue;
                    }
                    applied_changes += apply_changes(db, &cs).await? as i64;
                    let _ = crate::core::settings_service::set_device_setting(
                        db,
                        &cursor_key,
                        &cs.to_db_version.to_string(),
                    )
                    .await;
                    info!(from = %mb_msg.from_device_id, to_db_version = cs.to_db_version, "applied account-level mailbox changeset");
                } else {
                    applied_changes += apply_changes(db, &cs).await? as i64;
                    info!(from = %mb_msg.from_device_id, "applied per-device mailbox changeset");
                }
                // The mailbox path carries row changes, not blob files. Ask the
                // sender for any referenced blobs (paper PDFs, note images).
                if let Err(e) = request_missing_blobs_over_relay(
                    db,
                    app_data_dir,
                    key,
                    control_relay,
                    self_device_id,
                    &mb_msg.from_device_id,
                )
                .await
                {
                    warn!(error = %e, from = %mb_msg.from_device_id, "mailbox blob request failed");
                }
            }
            SyncMessage::Pull => {
                warn!(
                    from = %mb_msg.from_device_id,
                    "ignoring control pull received through account mailbox"
                );
            }
            SyncMessage::FullSnapshot { statements } => {
                // Full-snapshot delivery through the account archive: covers
                // pre-CRR history (rows that never appear in crsql_changes) so
                // a device that only ever syncs via the mailbox still receives
                // the complete library. INSERT OR IGNORE is idempotent.
                match crate::sync::crdt::apply_full_snapshot(db, &statements).await {
                    Ok(applied) => {
                        // Count only rows actually inserted — a re-applied
                        // archive snapshot IGNOREs almost every row, and
                        // counting it would spam a full frontend reload.
                        applied_changes += applied as i64;
                        info!(count = applied, "applied account-level full snapshot");
                        // Snapshot rows may reference blobs (paper PDFs, note
                        // images) the mailbox does not carry — ask the sender.
                        if let Err(e) = request_missing_blobs_over_relay(
                            db,
                            app_data_dir,
                            key,
                            control_relay,
                            self_device_id,
                            &mb_msg.from_device_id,
                        )
                        .await
                        {
                            warn!(error = %e, from = %mb_msg.from_device_id, "mailbox blob request after snapshot failed");
                        }
                    }
                    Err(e) => warn!(error = %e, "apply account-level full snapshot failed"),
                }
            }
            SyncMessage::AttachmentRequest { .. } | SyncMessage::AttachmentChunkRequest { .. } => {
                warn!(
                    from = %mb_msg.from_device_id,
                    "ignoring attachment request received through account mailbox"
                );
            }
            attachment_msg @ (SyncMessage::AttachmentPayload { .. }
            | SyncMessage::AttachmentChunk { .. }) => {
                if let Err(e) = handle_mailbox_attachment_message(
                    app_data_dir,
                    &mb_msg.from_device_id,
                    attachment_msg,
                )
                .await
                {
                    warn!(error = %e, from = %mb_msg.from_device_id, "mailbox attachment message failed");
                }
            }
            other => warn!(kind = other.kind_name(), "ignoring unsupported mailbox message"),
        }
    }
    if !ack_ids.is_empty() {
        let _ = relay.send(crate::sync::types::RelayClientMsg::MailboxAck {
            payload: crate::sync::types::MailboxAckPayload {
                message_ids: ack_ids,
            },
        });
    }
    // One notification per batch; the frontend debounces and reloads.
    if applied_changes > 0 {
        crate::sync::emit_remote_applied(applied_changes);
    }
    Ok(())
}

/// Request blobs referenced by synced rows from a specific peer via mailbox.
/// Handle one encrypted control frame received on the control WebSocket.
/// Data replies (changesets and blob payloads) are deposited to the peer's
/// mailbox; the control channel itself never carries them.
pub async fn handle_control_payload(
    db: &SqlitePool,
    app_data_dir: &std::path::Path,
    key: &[u8; crate::sync::crypto::SYNC_KEY_LEN],
    data_relay: &crate::sync::relay_client::RelayClient,
    self_device_id: &str,
    payload: &serde_json::Value,
) -> Result<()> {
    let from = payload
        .get("from_device_id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("control frame missing from_device_id"))?;
    let to = payload
        .get("to_device_id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("control frame missing to_device_id"))?;
    let wire = payload
        .get("ciphertext")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("control frame missing ciphertext"))?;
    let msg = crate::sync::control_channel::decrypt_control(key, self_device_id, from, to, wire)
        .map_err(|e| anyhow::anyhow!(e.to_string()))?;
    info!(from = %from, kind = msg.kind_name(), "handling sync control message");
    match msg {
        SyncMessage::Pull => {
            deliver_changes_mailbox(db, data_relay, key, from, from).await?;
        }
        SyncMessage::AttachmentRequest { hashes } => {
            for (hash, ext) in hashes {
                serve_blob_over_mailbox(
                    db,
                    app_data_dir,
                    key,
                    data_relay,
                    from,
                    &hash,
                    &ext,
                    None,
                )
                .await;
            }
        }
        SyncMessage::AttachmentChunkRequest {
            hash,
            ext,
            missing_indices,
        } => {
            serve_blob_over_mailbox(
                db,
                app_data_dir,
                key,
                data_relay,
                from,
                &hash,
                &ext,
                Some(missing_indices),
            )
            .await;
        }
        other => anyhow::bail!(
            "control frame contained non-control message {}",
            other.kind_name()
        ),
    }
    Ok(())
}

async fn request_missing_blobs_over_relay(
    db: &SqlitePool,
    app_data_dir: &std::path::Path,
    key: &[u8; crate::sync::crypto::SYNC_KEY_LEN],
    control_relay: &crate::sync::relay_client::RelayClient,
    self_device_id: &str,
    peer_device_id: &str,
) -> Result<()> {
    // E2EE accounts: prefer the durable cloud catalog so a file does not
    // require its source device to be online.
    if let Err(e) =
        crate::commands::e2ee::fill_missing_blobs_from_cloud(db, app_data_dir, key).await
    {
        tracing::warn!(error = %e.message, "cloud attachment fetch failed; falling back to peer");
    }
    // Throttle before scanning: a batch of N changesets from the same sender
    // would otherwise fire N identical full-list requests, each answered with
    // the full blob set — an amplification that once stalled the sender's own
    // outbox (deposit ack timeouts).
    if blob_request_on_cooldown(peer_device_id) {
        return Ok(());
    }
    let missing = collect_missing_blob_hashes(db, app_data_dir).await?;
    if missing.is_empty() {
        return Ok(());
    }
    note_blob_request_sent(peer_device_id);
    let msgs = blob_request_messages(app_data_dir, missing);
    if msgs.is_empty() {
        return Ok(());
    }
    info!(count = msgs.len(), to = %peer_device_id, "requesting missing blobs over control channel");
    for msg in &msgs {
        crate::sync::control_channel::send_control(
            control_relay,
            key,
            self_device_id,
            peer_device_id,
            msg,
        )
        .map_err(|e| anyhow::anyhow!(e.to_string()))?;
    }
    Ok(())
}

/// Startup self-heal: rows applied long ago may reference blobs whose
/// request/response was lost (7-day TTL expiry, older clients without blob
/// support). Nothing re-triggers a request until the peer sends another
/// changeset, so on auto-sync connect we re-scan once and ask every other
/// device of the account for whatever is still missing. Peers we ask
/// needlessly answer with "don't have it" warnings only.
pub async fn rescan_missing_blobs_at_startup(
    db: &SqlitePool,
    app_data_dir: &std::path::Path,
    key: &[u8; crate::sync::crypto::SYNC_KEY_LEN],
    relay: &crate::sync::relay_client::RelayClient,
    relay_url: &str,
    token: &str,
    self_device_id: &str,
) -> Result<()> {
    // Old notes may still embed absolute snapshots/ paths (pre-ingest writes);
    // rewrite them first so the rescan below can see the blob refs.
    if let Err(e) = migrate_note_snapshot_refs(db, app_data_dir).await {
        warn!(error = %e, "note snapshot ref migration failed");
    }
    if let Err(e) = crate::commands::e2ee::fill_missing_blobs_from_cloud(db, app_data_dir, key).await {
        warn!(error = %e.message, "startup cloud attachment fetch failed");
    }
    let missing = collect_missing_blob_hashes(db, app_data_dir).await?;
    if missing.is_empty() {
        return Ok(());
    }
    let peers = list_account_device_ids(relay_url, token)
        .await
        .unwrap_or_else(|e| {
            warn!(error = %e, "startup blob rescan: device list unavailable");
            Vec::new()
        });
    let mut asked = 0usize;
    for peer in peers.iter().filter(|p| p.as_str() != self_device_id) {
        if let Err(e) =
            request_missing_blobs_over_relay(db, app_data_dir, key, relay, self_device_id, peer)
                .await
        {
            warn!(error = %e, to = %peer, "startup blob rescan: request failed");
        } else {
            asked += 1;
        }
    }
    if asked == 0 {
        info!(
            count = missing.len(),
            "startup blob rescan: blobs missing but no peer device to ask"
        );
    }
    Ok(())
}

/// Fetch the account's device ids from the relay's HTTP API (best effort).
async fn list_account_device_ids(relay_url: &str, token: &str) -> Result<Vec<String>> {
    let base = crate::sync::onboarding::normalize_http_base(relay_url);
    let resp = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()?
        .get(format!("{}/api/devices", base.trim_end_matches('/')))
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .await?;
    if !resp.status().is_success() {
        anyhow::bail!("device list: HTTP {}", resp.status());
    }
    let rows: Vec<serde_json::Value> = resp.json().await?;
    Ok(rows
        .into_iter()
        .filter_map(|r| r.get("device_id").and_then(|v| v.as_str()).map(str::to_string))
        .collect())
}

/// Handle an attachment request/payload/chunk that arrived over the mailbox
/// path (auto-sync proxy, no live engine).
async fn handle_mailbox_attachment_message(
    app_data_dir: &std::path::Path,
    from_device_id: &str,
    msg: SyncMessage,
) -> Result<()> {
    match msg {
        SyncMessage::AttachmentRequest { .. } | SyncMessage::AttachmentChunkRequest { .. } => {
            warn!(
                from = %from_device_id,
                "ignoring attachment request received through mailbox"
            );
        }
        SyncMessage::AttachmentPayload { hash, ext, data } => {
            write_blob_from_base64(app_data_dir, &hash, &ext, &data)?;
        }
        SyncMessage::AttachmentChunk {
            hash,
            ext,
            index,
            total,
            data,
        } => {
            receive_blob_chunk(app_data_dir, &hash, &ext, index, total, &data);
        }
        _ => {}
    }
    Ok(())
}

/// Stage one received blob chunk and assemble the blob once every slice is
/// present. Out-of-order and duplicate chunks are fine (staging is
/// idempotent); a hash mismatch discards the staging dir so the next request
/// starts clean.
fn receive_blob_chunk(
    app_data_dir: &std::path::Path,
    hash: &str,
    ext: &str,
    index: u32,
    total: u32,
    data: &str,
) {
    if let Err(e) = write_incoming_chunk(app_data_dir, hash, index, total, data) {
        warn!(error = %e, hash = %hash, index, "failed to stage blob chunk");
        return;
    }
    match try_assemble_blob(app_data_dir, hash, ext, total) {
        Ok(true) => info!(hash = %hash, ext = %ext, "chunked blob assembled and stored"),
        Ok(false) => debug!(hash = %hash, index, total, "blob chunk staged; more slices pending"),
        Err(e) => warn!(error = %e, hash = %hash, "assembled blob failed verification; staging discarded"),
    }
}

/// Serve one blob to a requesting peer over the mailbox. Whole payload when
/// the blob fits a single message (`MAX_MAILBOX_BLOB_BYTES`) and no resume
/// list was given; otherwise 3MB `AttachmentChunk` slices (all of them, or
/// only `only_indices` for a resume request). Blobs beyond
/// `MAX_CHUNKED_BLOB_BYTES` are P2P-only. Answer throttling applies per hash
/// (whole payload) or per `hash:index` (chunks).
async fn serve_blob_over_mailbox(
    db: &SqlitePool,
    app_data_dir: &std::path::Path,
    key: &[u8; crate::sync::crypto::SYNC_KEY_LEN],
    relay: &crate::sync::relay_client::RelayClient,
    to_device_id: &str,
    hash: &str,
    ext: &str,
    only_indices: Option<Vec<u32>>,
) {
    let size = match std::fs::metadata(crate::file_store::blob_path(app_data_dir, hash, ext)) {
        Ok(m) => m.len(),
        Err(_) => {
            warn!(hash = %hash, "peer requested blob we do not have");
            return;
        }
    };
    if size <= MAX_MAILBOX_BLOB_BYTES && only_indices.is_none() {
        if blob_answer_on_cooldown(hash) {
            return;
        }
        match read_blob_base64(app_data_dir, hash, ext) {
            Ok(Some(data)) => {
                let payload = SyncMessage::AttachmentPayload {
                    hash: hash.to_string(),
                    ext: ext.to_string(),
                    data,
                };
                let dedup = Some(blob_dedup_key(key, hash));
                match deposit_sync_message_to(db, relay, key, to_device_id, &payload, dedup).await {
                    Ok(()) => {
                        note_blob_answered(hash);
                        info!(to = %to_device_id, hash = %hash, "deposited blob payload to mailbox");
                    }
                    Err(e) => warn!(error = %e, hash = %hash, "failed to deposit blob payload"),
                }
            }
            Ok(None) => warn!(hash = %hash, "peer requested blob we do not have"),
            Err(e) => warn!(error = %e, hash = %hash, "failed to read blob"),
        }
        return;
    }
    if size > MAX_CHUNKED_BLOB_BYTES {
        warn!(hash = %hash, size, "blob exceeds mailbox size limit; only P2P will carry it");
        return;
    }
    let total = chunk_count(size);
    let indices: Vec<u32> = match only_indices {
        Some(v) => v,
        None => (0..total).collect(),
    };
    for index in indices {
        if index >= total {
            continue;
        }
        let cooldown_key = format!("{hash}:{index}");
        if blob_answer_on_cooldown(&cooldown_key) {
            continue;
        }
        match read_blob_chunk_base64(app_data_dir, hash, ext, index) {
            Ok(Some(data)) => {
                let chunk = SyncMessage::AttachmentChunk {
                    hash: hash.to_string(),
                    ext: ext.to_string(),
                    index,
                    total,
                    data,
                };
                let dedup = Some(blob_dedup_key(key, &cooldown_key));
                match deposit_sync_message_to(db, relay, key, to_device_id, &chunk, dedup).await {
                    Ok(()) => note_blob_answered(&cooldown_key),
                    Err(e) => {
                        warn!(error = %e, hash = %hash, index, "failed to deposit blob chunk")
                    }
                }
            }
            Ok(None) => {
                warn!(hash = %hash, "peer requested blob we do not have");
                return;
            }
            Err(e) => warn!(error = %e, hash = %hash, index, "failed to read blob chunk"),
        }
    }
}

/// Split the missing-blob list into request messages: blobs with partial
/// chunk staging resume via per-hash `AttachmentChunkRequest` (only the
/// missing indices), the rest merge into one `AttachmentRequest`.
fn blob_request_messages(
    app_data_dir: &std::path::Path,
    missing: Vec<(String, String)>,
) -> Vec<SyncMessage> {
    let mut whole = Vec::new();
    let mut msgs = Vec::new();
    for (hash, ext) in missing {
        match missing_chunk_indices(app_data_dir, &hash) {
            Some(indices) if !indices.is_empty() => {
                msgs.push(SyncMessage::AttachmentChunkRequest {
                    hash,
                    ext,
                    missing_indices: indices,
                });
            }
            _ => whole.push((hash, ext)),
        }
    }
    if !whole.is_empty() {
        msgs.insert(0, SyncMessage::AttachmentRequest { hashes: whole });
    }
    msgs
}

/// Push locally written blobs (marked via `mark_blob_pending_push`) into the
/// account-level mailbox archive, so peers receive them without a request
/// round-trip. Blobs up to `MAX_MAILBOX_BLOB_BYTES` go as one
/// `AttachmentPayload`; larger ones (up to `PROACTIVE_PUSH_CHUNK_MAX_BYTES`)
/// go as `AttachmentChunk` slices, resumable via a persisted per-hash chunk
/// cursor and capped per tick so changeset delivery is not starved. Deposits
/// are acked (`deposit_await_ack` scales the wait with payload size); on
/// success the mark is cleared, on failure the mark is re-armed with a
/// 5-minute backoff. Missing local files just clear the mark.
/// Per-blob failures never abort the batch.
pub async fn flush_pending_blob_pushes(
    db: &SqlitePool,
    app_data_dir: &std::path::Path,
    key: &[u8; crate::sync::crypto::SYNC_KEY_LEN],
    relay: &crate::sync::relay_client::RelayClient,
) -> Result<()> {
    use base64::Engine as _;
    const PUSH_RETRY_DELAY_SECS: u64 = 300;
    /// Chunks pushed per tick per blob: keeps the tick short enough that
    /// changeset delivery is not starved by a large push; the remainder
    /// resumes (from the persisted cursor) on the next tick.
    const CHUNK_PUSH_PER_TICK: u32 = 8;
    for (hash, ext) in pending_blob_pushes(db).await {
        if !crate::file_store::has_blob(app_data_dir, &hash) {
            // The blob was deleted locally; nothing to push, clear the mark.
            mark_blob_pushed(db, &hash).await;
            continue;
        }
        let raw_size = std::fs::metadata(crate::file_store::blob_path(app_data_dir, &hash, &ext))
            .map(|m| m.len())
            .unwrap_or(0);
        if raw_size > PROACTIVE_PUSH_CHUNK_MAX_BYTES {
            // Beyond even the chunked-push limit (e.g. a mark written under an
            // older, larger limit): stays request-served — an archive copy
            // this size is not worth the account quota.
            warn!(hash = %hash, size = raw_size, "blob exceeds chunked-push limit; clearing mark (peer will pull on demand)");
            mark_blob_pushed(db, &hash).await;
            continue;
        }
        if raw_size > MAX_MAILBOX_BLOB_BYTES {
            // ── Chunked push: one AttachmentChunk per deposit, acked one by
            // one, resumable via the persisted chunk cursor. The peer's
            // existing staging/assembly path handles the rest — it never
            // needs to send a request. ──
            let total = chunk_count(raw_size);
            let mut index = blob_push_chunk_cursor(db, &hash).await;
            let mut sent_this_tick = 0u32;
            let mut failed = false;
            while index < total && sent_this_tick < CHUNK_PUSH_PER_TICK {
                let data = match read_blob_chunk_base64(app_data_dir, &hash, &ext, index) {
                    Ok(Some(d)) => d,
                    Ok(None) => {
                        // Blob vanished mid-push; clear the mark.
                        mark_blob_pushed(db, &hash).await;
                        failed = true; // skip the completion check below
                        break;
                    }
                    Err(e) => {
                        warn!(error = %e, hash = %hash, index, "blob chunk push: read failed");
                        mark_push_retry(db, &hash, &ext, PUSH_RETRY_DELAY_SECS).await;
                        failed = true;
                        break;
                    }
                };
                let message = SyncMessage::AttachmentChunk {
                    hash: hash.clone(),
                    ext: ext.clone(),
                    index,
                    total,
                    data,
                };
                let sealed = seal_mailbox_payload(db, key, &message).await?;
                let (ciphertext, nonce) = (sealed.ciphertext, sealed.nonce);
                let payload = crate::sync::types::MailboxDepositPayload {
                    to_device_id: String::new(), // account-level archive
                    ciphertext: base64::engine::general_purpose::STANDARD.encode(&ciphertext),
                    nonce: base64::engine::general_purpose::STANDARD.encode(&nonce),
                    ttl_seconds: Some(7 * 24 * 3600),
                    message_id: None,
                    dedup_key: Some(blob_dedup_key(key, &format!("{hash}:{index}"))),
                    slot: None,
                    object_refs: Some(sealed.object_refs),
                };
                match relay.deposit_await_ack(payload, MAILBOX_ACK_TIMEOUT).await {
                    Ok(()) => {
                        index += 1;
                        sent_this_tick += 1;
                        note_blob_chunks_pushed(db, &hash, index).await;
                        set_quota_exceeded(false);
                    }
                    Err(e) => {
                        if e.is_quota_exceeded() {
                            set_quota_exceeded(true);
                        }
                        warn!(error = %e, hash = %hash, index, total, "blob chunk push failed; backing off");
                        mark_push_retry(db, &hash, &ext, PUSH_RETRY_DELAY_SECS).await;
                        failed = true;
                        break;
                    }
                }
            }
            if !failed && index >= total {
                mark_blob_pushed(db, &hash).await;
                info!(hash = %hash, ext = %ext, total, "chunked blob pushed to account archive");
            }
            continue;
        }
        let data = match read_blob_base64(app_data_dir, &hash, &ext) {
            Ok(Some(d)) => d,
            Ok(None) => {
                mark_blob_pushed(db, &hash).await;
                continue;
            }
            Err(e) => {
                warn!(error = %e, hash = %hash, "blob push: read failed");
                mark_push_retry(db, &hash, &ext, PUSH_RETRY_DELAY_SECS).await;
                continue;
            }
        };
        let message = SyncMessage::AttachmentPayload {
            hash: hash.clone(),
            ext: ext.clone(),
            data,
        };
        let sealed = seal_mailbox_payload(db, key, &message).await?;
        let (ciphertext, nonce) = (sealed.ciphertext, sealed.nonce);
        let payload = crate::sync::types::MailboxDepositPayload {
            to_device_id: String::new(), // account-level archive
            ciphertext: base64::engine::general_purpose::STANDARD.encode(&ciphertext),
            nonce: base64::engine::general_purpose::STANDARD.encode(&nonce),
            ttl_seconds: Some(7 * 24 * 3600),
            message_id: None,
            dedup_key: Some(blob_dedup_key(key, &hash)),
            slot: None,
            object_refs: Some(sealed.object_refs),
        };
        match relay.deposit_await_ack(payload, MAILBOX_ACK_TIMEOUT).await {
            Ok(()) => {
                mark_blob_pushed(db, &hash).await;
                set_quota_exceeded(false);
                info!(hash = %hash, ext = %ext, "pushed blob to account archive");
            }
            Err(e) => {
                if e.is_quota_exceeded() {
                    set_quota_exceeded(true);
                }
                warn!(error = %e, hash = %hash, "blob push failed; backing off");
                mark_push_retry(db, &hash, &ext, PUSH_RETRY_DELAY_SECS).await;
            }
        }
    }
    Ok(())
}

/// Queue an encrypted changeset into the local outbox for later delivery.
/// `message_id` is the id of the original deposit attempt; the flush path
/// reuses it so the relay dedupes retransmits (idempotent retry).
/// Free function so the command layer (offline mailbox fallback) can enqueue
/// without a live engine.
/// Compact per-table row counts for the "待投递" UI. Values/payloads are never
/// included: the changeset body itself stays encrypted in `ciphertext`.
pub fn summarize_changeset(changeset: &ChangesetMessage) -> String {
    let mut tables: std::collections::BTreeMap<&str, usize> = std::collections::BTreeMap::new();
    for change in &changeset.changes {
        *tables.entry(change.table.as_str()).or_default() += 1;
    }
    let tables: serde_json::Map<String, serde_json::Value> = tables
        .into_iter()
        .map(|(table, rows)| (table.to_string(), serde_json::Value::from(rows)))
        .collect();
    serde_json::json!({
        "rows": changeset.changes.len(),
        "tables": tables,
    })
    .to_string()
}

pub async fn write_outbox_row(
    db: &SqlitePool,
    to_device_id: &str,
    ciphertext: &[u8],
    nonce: &[u8],
    message_id: &str,
    summary: Option<&str>,
    last_error: Option<&str>,
) -> Result<()> {
    use base64::Engine as _;
    let now = crate::core::time::now_iso();
    sqlx::query(
        "INSERT INTO sync_outbox
         (id, to_device_id, ciphertext, nonce, ttl_seconds, created_at, message_id, kind, summary, last_error, last_attempt_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, 'changeset', ?, ?, ?)",
    )
    .bind(uuid::Uuid::new_v4().to_string())
    .bind(to_device_id)
    .bind(base64::engine::general_purpose::STANDARD.encode(ciphertext))
    .bind(base64::engine::general_purpose::STANDARD.encode(nonce))
    .bind(7 * 24 * 3600i64)
    .bind(&now)
    .bind(message_id)
    .bind(summary)
    .bind(last_error)
    .bind(last_error.map(|_| now.as_str()))
    .execute(db)
    .await
    .context("write outbox")?;
    Ok(())
}

impl SyncMessage {
    fn to_db_version(&self) -> Option<i64> {
        match self {
            SyncMessage::Changeset(cs) => Some(cs.to_db_version),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::db::{
        register_crr_tables, tests::connect_with_crsqlite, CORE_SYNC_TABLES, SCHEMA_INIT_SQL,
    };
    use anyhow::Context;
    use std::time::Duration;
    use tokio::sync::mpsc;
    use tokio::time::timeout;
    use webrtc::api::interceptor_registry::register_default_interceptors;
    use webrtc::api::media_engine::MediaEngine;
    use webrtc::api::setting_engine::SettingEngine;
    use webrtc::api::APIBuilder;
    use webrtc::ice_transport::ice_candidate::RTCIceCandidateInit;
    use webrtc::ice_transport::ice_server::RTCIceServer;
    use webrtc::peer_connection::configuration::RTCConfiguration;
    use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
    use webrtc::peer_connection::RTCPeerConnection;

    /// Serializes tests that call `flush_outbox_with`: the flush backoff is
    /// process-global state, so a test that engages it must not overlap with
    /// other tests' flushes (they would fast-return and never deliver).
    static FLUSH_TEST_MUTEX: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn summarize_changeset_counts_tables_without_values() {
        let change = |table: &str| crate::sync::crdt::CrsqlChange {
            table: table.to_string(),
            pk: vec![],
            cid: String::new(),
            val: None,
            col_version: 0,
            db_version: 0,
            site_id: vec![],
            cl: 0,
            seq: 0,
        };
        let changeset = ChangesetMessage {
            changes: vec![change("notes"), change("notes"), change("papers")],
            from_db_version: 0,
            to_db_version: 1,
        };
        let summary: serde_json::Value =
            serde_json::from_str(&summarize_changeset(&changeset)).unwrap();
        assert_eq!(summary["rows"], 3);
        assert_eq!(summary["tables"]["notes"], 2);
        assert_eq!(summary["tables"]["papers"], 1);
        assert!(summary["tables"]["papers"].is_number());
    }

    async fn create_test_db() -> anyhow::Result<(SqlitePool, PathBuf)> {
        let dir = std::env::temp_dir().join(format!(
            "siku-engine-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        let path = dir.join("test.db");
        let db = connect_with_crsqlite(&path).await?;
        sqlx::query(SCHEMA_INIT_SQL).execute(&db).await?;
        register_crr_tables(&db, CORE_SYNC_TABLES).await?;
        Ok((db, dir))
    }

    async fn start_mock_object_server(
    ) -> (String, Arc<std::sync::Mutex<HashMap<String, Vec<u8>>>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let store: Arc<std::sync::Mutex<HashMap<String, Vec<u8>>>> =
            Arc::new(std::sync::Mutex::new(HashMap::new()));
        let store2 = store.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let store = store2.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 8192];
                    let header_end = loop {
                        let n = match socket.read(&mut tmp).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => n,
                        };
                        buf.extend_from_slice(&tmp[..n]);
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break pos + 4;
                        }
                    };
                    let header = String::from_utf8_lossy(&buf[..header_end]).to_string();
                    let content_length = header
                        .lines()
                        .find_map(|line| {
                            let lower = line.to_ascii_lowercase();
                            lower
                                .strip_prefix("content-length:")
                                .and_then(|v| v.trim().parse::<usize>().ok())
                        })
                        .unwrap_or(0);
                    let total = header_end + content_length;
                    while buf.len() < total {
                        let n = match socket.read(&mut tmp).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => n,
                        };
                        buf.extend_from_slice(&tmp[..n]);
                    }
                    let first = header.lines().next().unwrap_or("");
                    let mut parts = first.split_whitespace();
                    let method = parts.next().unwrap_or("");
                    let path = parts.next().unwrap_or("").split('?').next().unwrap_or("");
                    let (status, body) = if method == "PUT" {
                        store
                            .lock()
                            .unwrap()
                            .insert(path.to_string(), buf[header_end..total].to_vec());
                        ("200 OK", Vec::new())
                    } else if method == "GET" {
                        match store.lock().unwrap().get(path).cloned() {
                            Some(v) => ("200 OK", v),
                            None => ("404 Not Found", Vec::new()),
                        }
                    } else {
                        ("405 Method Not Allowed", Vec::new())
                    };
                    let head = format!(
                        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = socket.write_all(head.as_bytes()).await;
                    let _ = socket.write_all(&body).await;
                });
            }
        });
        (format!("http://{addr}"), store)
    }

    #[tokio::test]
    async fn e2ee_large_mailbox_message_roundtrips_through_object_refs() -> anyhow::Result<()> {
        let (db, dir) = create_test_db().await?;
        let (base, store) = start_mock_object_server().await;
        let settings = &db;
        crate::core::settings_service::set_device_setting(
            settings,
            "account.relay_url",
            &base,
        )
        .await
        .map_err(anyhow::Error::msg)?;
        crate::core::settings_service::set_device_setting(
            settings,
            "account.token",
            "test-token",
        )
        .await
        .map_err(anyhow::Error::msg)?;
        crate::core::settings_service::set_device_setting(
            settings,
            "account.e2ee.state",
            "active",
        )
        .await
        .map_err(anyhow::Error::msg)?;
        crate::core::settings_service::set_device_setting(
            settings,
            "account.e2ee.key_version",
            "1",
        )
        .await
        .map_err(anyhow::Error::msg)?;

        let root = crate::sync::e2ee::AccountRootKey::generate();
        let root_bytes = root.to_bytes();
        let payload = "A".repeat(300 * 1024);
        let message = SyncMessage::AttachmentPayload {
            hash: "h".repeat(64),
            ext: "bin".to_string(),
            data: payload.clone(),
        };
        let sealed = seal_mailbox_payload(&db, &root_bytes, &message).await?;
        let (ciphertext, nonce) = (sealed.ciphertext, sealed.nonce);
        let plaintext = crate::sync::crypto::decrypt_bytes(&root_bytes, &nonce, &ciphertext)
            .map_err(anyhow::Error::msg)?;
        let outer: SyncMessage = serde_json::from_slice(&plaintext)?;
        let SyncMessage::ObjectRef { key_version, objects } = outer.clone() else {
            anyhow::bail!("large payload was not offloaded: {:?}", outer.kind_name());
        };
        assert_eq!(key_version, 1);
        assert!(!objects.is_empty());
        assert_eq!(objects, sealed.object_refs);
        assert!(!store.lock().unwrap().is_empty());

        let expanded = expand_object_ref(&db, &root_bytes, outer).await?;
        match expanded {
            SyncMessage::AttachmentPayload { data, .. } => {
                assert_eq!(data, payload);
            }
            other => anyhow::bail!("unexpected expanded message {}", other.kind_name()),
        }
        let _ = std::fs::remove_dir_all(dir);
        Ok(())
    }

    async fn create_peer_connection() -> anyhow::Result<Arc<RTCPeerConnection>> {
        let mut m = MediaEngine::default();
        m.register_default_codecs()?;
        let mut registry = webrtc::interceptor::registry::Registry::new();
        registry = register_default_interceptors(registry, &mut m)?;
        let api = APIBuilder::new()
            .with_media_engine(m)
            .with_interceptor_registry(registry)
            .with_setting_engine(SettingEngine::default())
            .build();
        let config = RTCConfiguration {
            ice_servers: vec![RTCIceServer {
                urls: vec!["stun:stun.l.google.com:19302".to_string()],
                ..Default::default()
            }],
            ..Default::default()
        };
        Ok(Arc::new(api.new_peer_connection(config).await?))
    }

    async fn connect_sessions() -> anyhow::Result<(SyncSession, SyncSession)> {
        // Tests don't go through run(), so the process-level rustls
        // CryptoProvider (aws-lc-rs vs ring ambiguity) is not installed yet.
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let pc_a = create_peer_connection().await?;
        let pc_b = create_peer_connection().await?;

        let dc_a = pc_a
            .create_data_channel("siku-sync", None)
            .await
            .context("create data channel")?;
        let dc_a_control = pc_a
            .create_data_channel("siku-sync-control", None)
            .await
            .context("create control data channel")?;

        let (dc_b_tx, mut dc_b_rx) =
            mpsc::unbounded_channel::<Arc<webrtc::data_channel::RTCDataChannel>>();
        let (control_b_tx, mut control_b_rx) =
            mpsc::unbounded_channel::<Arc<webrtc::data_channel::RTCDataChannel>>();
        pc_b.on_data_channel(Box::new(move |d| {
            let is_control = d.label() == "siku-sync-control";
            let tx = if is_control {
                control_b_tx.clone()
            } else {
                dc_b_tx.clone()
            };
            Box::pin(async move {
                let _ = tx.send(d);
            })
        }));

        // Exchange SDP.
        let offer = pc_a.create_offer(None).await.context("create offer")?;
        pc_a.set_local_description(offer.clone()).await?;
        pc_b.set_remote_description(RTCSessionDescription::offer(offer.sdp)?)
            .await?;
        let answer = pc_b.create_answer(None).await.context("create answer")?;
        pc_b.set_local_description(answer.clone()).await?;
        pc_a.set_remote_description(RTCSessionDescription::answer(answer.sdp)?)
            .await?;

        // Exchange ICE candidates.
        let (ice_a_tx, mut ice_a_rx) = mpsc::unbounded_channel::<RTCIceCandidateInit>();
        pc_a.on_ice_candidate(Box::new(move |c| {
            let tx = ice_a_tx.clone();
            Box::pin(async move {
                if let Some(c) = c {
                    if let Ok(init) = c.to_json() {
                        let _ = tx.send(init);
                    }
                }
            })
        }));
        let (ice_b_tx, mut ice_b_rx) = mpsc::unbounded_channel::<RTCIceCandidateInit>();
        pc_b.on_ice_candidate(Box::new(move |c| {
            let tx = ice_b_tx.clone();
            Box::pin(async move {
                if let Some(c) = c {
                    if let Ok(init) = c.to_json() {
                        let _ = tx.send(init);
                    }
                }
            })
        }));

        let pc_a2 = pc_a.clone();
        let pc_b2 = pc_b.clone();
        tokio::spawn(async move {
            while let Some(init) = ice_a_rx.recv().await {
                let _ = pc_b2.add_ice_candidate(init).await;
            }
        });
        tokio::spawn(async move {
            while let Some(init) = ice_b_rx.recv().await {
                let _ = pc_a2.add_ice_candidate(init).await;
            }
        });

        // Wait for both data and control channels to open on A and be
        // received on B.
        let (open_tx, mut open_rx) = mpsc::channel::<()>(1);
        dc_a.on_open(Box::new(move || {
            let _ = open_tx.try_send(());
            Box::pin(async {})
        }));
        let (control_open_tx, mut control_open_rx) = mpsc::channel::<()>(1);
        dc_a_control.on_open(Box::new(move || {
            let _ = control_open_tx.try_send(());
            Box::pin(async {})
        }));

        timeout(Duration::from_secs(30), open_rx.recv())
            .await
            .context("data channel open timeout")?
            .context("open channel closed")?;
        timeout(Duration::from_secs(30), control_open_rx.recv())
            .await
            .context("control data channel open timeout")?
            .context("control channel closed")?;

        let dc_b = timeout(Duration::from_secs(5), dc_b_rx.recv())
            .await
            .context("wait for data channel on B")?
            .context("dc channel closed")?;
        let dc_b_control = timeout(Duration::from_secs(5), control_b_rx.recv())
            .await
            .context("wait for control data channel on B")?
            .context("control channel closed")?;

        Ok((
            SyncSession { pc: pc_a, dc: dc_a, dc_control: Some(dc_a_control) },
            SyncSession { pc: pc_b, dc: dc_b, dc_control: Some(dc_b_control) },
        ))
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn sync_engine_exchanges_changes_over_datachannel() -> anyhow::Result<()> {
        let (sess_a, sess_b) = connect_sessions().await?;
        let (db_a, dir_a) = create_test_db().await?;
        let (db_b, dir_b) = create_test_db().await?;

        let engine_a = Arc::new(SyncEngine::new(
            Arc::new(sess_a),
            db_a.clone(),
            dir_a.clone(),
            None,
        ));
        let engine_b = Arc::new(SyncEngine::new(
            Arc::new(sess_b),
            db_b.clone(),
            dir_b.clone(),
            None,
        ));
        engine_a.clone().start();
        engine_b.clone().start();

        // Insert a paper and note on A.
        sqlx::query(
            "INSERT INTO papers (id, title, created_at, updated_at, imported_at) \
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind("p1")
        .bind("Paper One")
        .bind("2026-01-01T00:00:00Z")
        .bind("2026-01-01T00:00:00Z")
        .bind("2026-01-01T00:00:00Z")
        .execute(&db_a)
        .await?;
        sqlx::query(
            "INSERT INTO notes (id, vault_id, title, content, content_plain, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?)"
        )
        .bind("n1")
        .bind(1i64)
        .bind("Note One")
        .bind("Hello **world**")
        .bind("Hello world")
        .bind("2026-01-01T00:00:00Z")
        .bind("2026-01-01T00:00:00Z")
        .execute(&db_a)
        .await?;

        engine_a.sync_once().await?;

        // Give async message handlers time to run.
        tokio::time::sleep(Duration::from_millis(800)).await;

        let paper_count: (i64,) = sqlx::query_as("SELECT count(*) FROM papers WHERE id = 'p1'")
            .fetch_one(&db_b)
            .await?;
        assert_eq!(paper_count.0, 1, "paper should be synced to B");
        let note_count: (i64,) = sqlx::query_as("SELECT count(*) FROM notes WHERE id = 'n1'")
            .fetch_one(&db_b)
            .await?;
        assert_eq!(note_count.0, 1, "note should be synced to B");

        sqlx::query("SELECT crsql_finalize()")
            .execute(&db_a)
            .await?;
        sqlx::query("SELECT crsql_finalize()")
            .execute(&db_b)
            .await?;
        db_a.close().await;
        db_b.close().await;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn sync_engine_transfers_missing_blobs() -> anyhow::Result<()> {
        let (sess_a, sess_b) = connect_sessions().await?;
        let (db_a, dir_a) = create_test_db().await?;
        let (db_b, dir_b) = create_test_db().await?;

        let engine_a = Arc::new(SyncEngine::new(
            Arc::new(sess_a),
            db_a.clone(),
            dir_a.clone(),
            None,
        ));
        let engine_b = Arc::new(SyncEngine::new(
            Arc::new(sess_b),
            db_b.clone(),
            dir_b.clone(),
            None,
        ));
        engine_a.clone().start();
        engine_b.clone().start();

        // Create a blob on A and reference it from a paper.
        let blob_bytes = b"fake pdf content".to_vec();
        let rel_path = crate::file_store::write_blob(&dir_a, &blob_bytes, "pdf")?;
        let hash = crate::file_store::sha256_hex(&blob_bytes);

        sqlx::query(
            "INSERT INTO papers (id, title, file_path, created_at, updated_at, imported_at) \
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind("p1")
        .bind("Paper One")
        .bind(&rel_path)
        .bind("2026-01-01T00:00:00Z")
        .bind("2026-01-01T00:00:00Z")
        .bind("2026-01-01T00:00:00Z")
        .execute(&db_a)
        .await?;

        engine_a.sync_once().await?;

        // Wait for changeset + blob request + blob payload.
        tokio::time::sleep(Duration::from_millis(1500)).await;

        let paper_count: (i64,) = sqlx::query_as("SELECT count(*) FROM papers WHERE id = 'p1'")
            .fetch_one(&db_b)
            .await?;
        assert_eq!(paper_count.0, 1, "paper metadata should be synced to B");

        let blob_exists = crate::file_store::has_blob(&dir_b, &hash);
        assert!(blob_exists, "blob should be transferred to B");

        sqlx::query("SELECT crsql_finalize()")
            .execute(&db_a)
            .await?;
        sqlx::query("SELECT crsql_finalize()")
            .execute(&db_b)
            .await?;
        db_a.close().await;
        db_b.close().await;
        Ok(())
    }

    /// Real PDFs are hundreds of KB to several MB — far above the 16KB SCTP
    /// datagram limit, so blob payloads must be split into chunks and
    /// reassembled on the receiving side. The small-blob test above only
    /// exercises the direct-send path; this one proves the chunked path
    /// transfers a large blob byte-for-byte.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn sync_engine_transfers_large_blob_in_chunks() -> anyhow::Result<()> {
        let (sess_a, sess_b) = connect_sessions().await?;
        let (db_a, dir_a) = create_test_db().await?;
        let (db_b, dir_b) = create_test_db().await?;

        let engine_a = Arc::new(SyncEngine::new(
            Arc::new(sess_a),
            db_a.clone(),
            dir_a.clone(),
            None,
        ));
        let engine_b = Arc::new(SyncEngine::new(
            Arc::new(sess_b),
            db_b.clone(),
            dir_b.clone(),
            None,
        ));
        engine_a.clone().start();
        engine_b.clone().start();

        // ~300KB pseudo-PDF: representative of a real paper, guaranteed to
        // exceed MAX_WIRE_MSG and exercise the chunker.
        let blob_bytes: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        let rel_path = crate::file_store::write_blob(&dir_a, &blob_bytes, "pdf")?;
        let hash = crate::file_store::sha256_hex(&blob_bytes);
        assert!(blob_bytes.len() > super::MAX_WIRE_MSG, "test must exceed the chunk threshold");

        sqlx::query(
            "INSERT INTO papers (id, title, file_path, created_at, updated_at, imported_at) \
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind("p-big")
        .bind("Big Paper")
        .bind(&rel_path)
        .bind("2026-01-01T00:00:00Z")
        .bind("2026-01-01T00:00:00Z")
        .bind("2026-01-01T00:00:00Z")
        .execute(&db_a)
        .await?;

        engine_a.sync_once().await?;

        // Wait for changeset + blob request + chunked blob payloads.
        tokio::time::sleep(Duration::from_millis(3000)).await;

        let paper_count: (i64,) = sqlx::query_as("SELECT count(*) FROM papers WHERE id = 'p-big'")
            .fetch_one(&db_b)
            .await?;
        assert_eq!(paper_count.0, 1, "paper metadata should be synced to B");

        assert!(
            crate::file_store::has_blob(&dir_b, &hash),
            "large blob should be transferred to B"
        );
        let received = std::fs::read(crate::file_store::blob_path(&dir_b, &hash, "pdf"))?;
        assert_eq!(
            received,
            blob_bytes,
            "chunked transfer must reproduce the blob byte-for-byte"
        );

        sqlx::query("SELECT crsql_finalize()")
            .execute(&db_a)
            .await?;
        sqlx::query("SELECT crsql_finalize()")
            .execute(&db_b)
            .await?;
        db_a.close().await;
        db_b.close().await;
        Ok(())
    }

    /// Note images are embedded in note Markdown as `![...](blobs/<hash>.png)`
    /// and must be transferred along with the note, or synced devices show
    /// broken images.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn sync_engine_transfers_note_image_blob() -> anyhow::Result<()> {
        let (sess_a, sess_b) = connect_sessions().await?;
        let (db_a, dir_a) = create_test_db().await?;
        let (db_b, dir_b) = create_test_db().await?;

        let engine_a = Arc::new(SyncEngine::new(
            Arc::new(sess_a),
            db_a.clone(),
            dir_a.clone(),
            None,
        ));
        let engine_b = Arc::new(SyncEngine::new(
            Arc::new(sess_b),
            db_b.clone(),
            dir_b.clone(),
            None,
        ));
        engine_a.clone().start();
        engine_b.clone().start();

        // A note on A references a pasted image stored in the blob store.
        let img_bytes: Vec<u8> = (0..40_000u32).map(|i| (i % 200) as u8).collect();
        let rel_path = crate::file_store::write_blob(&dir_a, &img_bytes, "png")?;
        let hash = crate::file_store::sha256_hex(&img_bytes);
        let content = format!("![Pasted image]({rel_path})");

        sqlx::query(
            "INSERT INTO notes (id, vault_id, title, content, content_plain, tags, aliases, created_at, updated_at) \
             VALUES ('n1', 1, 'note-with-img', ?, ?, '[]', '[]', ?, ?)",
        )
        .bind(&content)
        .bind(&content)
        .bind("2026-01-01T00:00:00Z")
        .bind("2026-01-01T00:00:00Z")
        .execute(&db_a)
        .await?;

        engine_a.sync_once().await?;

        // Wait for note changeset + blob request + blob payload.
        tokio::time::sleep(Duration::from_millis(2500)).await;

        let note_count: (i64,) = sqlx::query_as("SELECT count(*) FROM notes WHERE id = 'n1'")
            .fetch_one(&db_b)
            .await?;
        assert_eq!(note_count.0, 1, "note should be synced to B");

        assert!(
            crate::file_store::has_blob(&dir_b, &hash),
            "note image blob should be transferred to B"
        );
        let received = std::fs::read(crate::file_store::blob_path(&dir_b, &hash, "png"))?;
        assert_eq!(received, img_bytes, "note image must be byte-identical");

        sqlx::query("SELECT crsql_finalize()")
            .execute(&db_a)
            .await?;
        sqlx::query("SELECT crsql_finalize()")
            .execute(&db_b)
            .await?;
        db_a.close().await;
        db_b.close().await;
        Ok(())
    }

    /// Offline delivery: A encrypts a changeset into a mailbox message; B
    /// decrypts and applies it without any live P2P session. This is the core
    /// of the "edit on device A while B is offline, then B logs in and gets
    /// the changes" flow.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn mailbox_message_decrypt_and_apply() -> anyhow::Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "siku-mailbox-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;

        let db_a_path = dir.join("a.db");
        let db_b_path = dir.join("b.db");
        let db_a = crate::core::db::tests::connect_with_crsqlite(&db_a_path).await?;
        let db_b = crate::core::db::tests::connect_with_crsqlite(&db_b_path).await?;
        sqlx::query(crate::core::db::SCHEMA_INIT_SQL).execute(&db_a).await?;
        sqlx::query(crate::core::db::SCHEMA_INIT_SQL).execute(&db_b).await?;
        crate::core::db::register_crr_tables(&db_a, crate::core::db::CORE_SYNC_TABLES).await?;
        crate::core::db::register_crr_tables(&db_b, crate::core::db::CORE_SYNC_TABLES).await?;

        // A edits a note, then (offline) exports the changeset and encrypts it.
        sqlx::query(
            "INSERT INTO notes (id, vault_id, title, content, content_plain, tags, aliases, created_at, updated_at) \
             VALUES ('n-offline', 1, 'offline-note', 'body', 'body', '[]', '[]', ?, ?)",
        )
        .bind("2026-01-01T00:00:00Z")
        .bind("2026-01-01T00:00:00Z")
        .execute(&db_a)
        .await?;
        let changes = crate::sync::crdt::export_changes_since(&db_a, 0).await?;
        assert!(!changes.changes.is_empty(), "A must have changes to deliver");

        let key = crate::sync::crypto::generate_sync_key();
        let json = serde_json::to_string(&SyncMessage::Changeset(changes))?;
        let (ciphertext, nonce) = crate::sync::crypto::encrypt_bytes(&key, json.as_bytes())
            .map_err(anyhow::Error::msg)?;
        use base64::Engine as _;
        let msg = crate::sync::types::MailboxMessage {
            id: "m1".to_string(),
            from_device_id: "device-a".to_string(),
            ciphertext: base64::engine::general_purpose::STANDARD.encode(&ciphertext),
            nonce: base64::engine::general_purpose::STANDARD.encode(&nonce),
            account_level: false,
        };

        // B (no session, no peer) decrypts and applies the message.
        let envelope =
            decrypt_and_apply_mailbox_message(&db_b, &key, &msg).await?;
        assert!(
            matches!(envelope, SyncMessage::Changeset(_)),
            "envelope should be a changeset"
        );

        let note_count: (i64,) =
            sqlx::query_as("SELECT count(*) FROM notes WHERE id = 'n-offline'")
                .fetch_one(&db_b)
                .await?;
        assert_eq!(note_count.0, 1, "offline note must appear on B after mailbox apply");

        // Tampered ciphertext must be rejected.
        let mut tampered = msg.clone();
        let last = tampered.ciphertext.len() - 1;
        let mut bytes = tampered.ciphertext.into_bytes();
        bytes[last] = if bytes[last] == b'A' { b'B' } else { b'A' };
        tampered.ciphertext = String::from_utf8(bytes)?;
        assert!(
            decrypt_and_apply_mailbox_message(&db_b, &key, &tampered).await.is_err(),
            "tampered mailbox message must be rejected"
        );

        sqlx::query("SELECT crsql_finalize()").execute(&db_a).await?;
        sqlx::query("SELECT crsql_finalize()").execute(&db_b).await?;
        db_a.close().await;
        db_b.close().await;
        Ok(())
    }

    /// The mailbox-only path (no live P2P DataChannel) must still transfer
    /// referenced blobs. A sends a paper changeset, B applies it and requests
    /// the missing PDF, A deposits the blob payload back, and B writes it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mailbox_batch_transfers_missing_blob() -> anyhow::Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "siku-mailbox-blob-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;

        let db_a = crate::core::db::tests::connect_with_crsqlite(&dir.join("a.db")).await?;
        let db_b = crate::core::db::tests::connect_with_crsqlite(&dir.join("b.db")).await?;
        sqlx::query(crate::core::db::SCHEMA_INIT_SQL).execute(&db_a).await?;
        sqlx::query(crate::core::db::SCHEMA_INIT_SQL).execute(&db_b).await?;
        crate::core::db::register_crr_tables(&db_a, crate::core::db::CORE_SYNC_TABLES).await?;
        crate::core::db::register_crr_tables(&db_b, crate::core::db::CORE_SYNC_TABLES).await?;

        let dir_a = dir.join("a_blobs");
        let dir_b = dir.join("b_blobs");
        std::fs::create_dir_all(&dir_a)?;
        std::fs::create_dir_all(&dir_b)?;

        // A creates a paper whose PDF lives in A's blob store.
        let blob_bytes = b"fake pdf content for mailbox sync".to_vec();
        let rel_path = crate::file_store::write_blob(&dir_a, &blob_bytes, "pdf")?;
        let hash = crate::file_store::sha256_hex(&blob_bytes);
        sqlx::query(
            "INSERT INTO papers (id, title, file_path, created_at, updated_at, imported_at) \
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind("p1")
        .bind("Paper One")
        .bind(&rel_path)
        .bind("2026-01-01T00:00:00Z")
        .bind("2026-01-01T00:00:00Z")
        .bind("2026-01-01T00:00:00Z")
        .execute(&db_a)
        .await?;

        let key = crate::sync::crypto::generate_sync_key();
        use base64::Engine as _;

        // A sends the changeset to B as an encrypted mailbox message.
        let changes = crate::sync::crdt::export_changes_since(&db_a, 0).await?;
        let changeset_json = serde_json::to_string(&SyncMessage::Changeset(changes))?;
        let (ct, nonce) = crate::sync::crypto::encrypt_bytes(&key, changeset_json.as_bytes())
            .map_err(anyhow::Error::msg)?;
        let msg_to_b = crate::sync::types::MailboxMessage {
            id: "m1".to_string(),
            from_device_id: "device-a".to_string(),
            ciphertext: base64::engine::general_purpose::STANDARD.encode(&ct),
            nonce: base64::engine::general_purpose::STANDARD.encode(&nonce),
            account_level: false,
        };

        // B applies the changeset and should request the missing blob over
        // the control channel (never the mailbox).
        let (b_to_a_tx, mut b_to_a_rx) = mpsc::unbounded_channel::<crate::sync::types::RelayClientMsg>();
        let relay_b = crate::sync::relay_client::RelayClient::new_for_test(b_to_a_tx);
        handle_mailbox_batch(
            &db_b,
            &dir_b,
            &key,
            &relay_b,
            &relay_b,
            "device-b",
            vec![msg_to_b],
        )
        .await?;

        let paper_count: (i64,) =
            sqlx::query_as("SELECT count(*) FROM papers WHERE id = 'p1'")
                .fetch_one(&db_b)
                .await?;
        assert_eq!(paper_count.0, 1, "paper metadata must be synced to B");

        let control_msg = b_to_a_rx
            .recv()
            .await
            .context("B did not send control attachment request")?;
        let crate::sync::types::RelayClientMsg::Relay { payload: control_payload } = control_msg else {
            anyhow::bail!("expected control frame from B, got {:?}", control_msg);
        };
        let wire = control_payload
            .get("ciphertext")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow::anyhow!("control frame missing ciphertext"))?
            .to_string();
        let req_envelope = crate::sync::control_channel::decrypt_control(
            &key,
            "device-a",
            "device-b",
            "device-a",
            &wire,
        )?;
        let SyncMessage::AttachmentRequest { hashes } = req_envelope else {
            anyhow::bail!("expected attachment request, got {:?}", req_envelope);
        };
        assert_eq!(hashes, vec![(hash.clone(), "pdf".to_string())]);

        // A receives the request on its control channel and deposits the blob
        // payload into B's mailbox.
        let (a_to_b_tx, mut a_to_b_rx) = mpsc::unbounded_channel::<crate::sync::types::RelayClientMsg>();
        let relay_a = crate::sync::relay_client::RelayClient::new_for_test(a_to_b_tx);
        handle_control_payload(
            &db_a,
            &dir_a,
            &key,
            &relay_a,
            "device-a",
            &serde_json::json!({
                "from_device_id": "device-b",
                "to_device_id": "device-a",
                "ciphertext": wire,
            }),
        )
        .await?;

        let payload_deposit = a_to_b_rx
            .recv()
            .await
            .context("A did not send blob payload")?;
        let crate::sync::types::RelayClientMsg::MailboxDeposit { payload: payload_payload } = payload_deposit else {
            anyhow::bail!("expected mailbox deposit from A, got {:?}", payload_deposit);
        };

        // B receives the payload and writes the blob.
        handle_mailbox_batch(
            &db_b,
            &dir_b,
            &key,
            &relay_b,
            &relay_b,
            "test-self",
            vec![crate::sync::types::MailboxMessage {
                id: "payload".to_string(),
                from_device_id: "device-a".to_string(),
                ciphertext: payload_payload.ciphertext,
                nonce: payload_payload.nonce,
                account_level: false,
            }],
        )
        .await?;

        assert!(
            crate::file_store::has_blob(&dir_b, &hash),
            "blob must be written on B after mailbox payload"
        );
        let received = std::fs::read(crate::file_store::blob_path(&dir_b, &hash, "pdf"))?;
        assert_eq!(received, blob_bytes, "mailbox-transferred blob must be byte-identical");

        sqlx::query("SELECT crsql_finalize()").execute(&db_a).await?;
        sqlx::query("SELECT crsql_finalize()").execute(&db_b).await?;
        db_a.close().await;
        db_b.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn prune_outbox_drops_expired_and_poisoned_rows() -> anyhow::Result<()> {
        let (db, _dir) = create_test_db().await?;
        let now = chrono::Utc::now();
        let old = (now - chrono::Duration::days(8))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let fresh = now.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);

        // fresh row: kept
        sqlx::query(
            "INSERT INTO sync_outbox (id, to_device_id, ciphertext, nonce, ttl_seconds, created_at, retry_count)
             VALUES ('fresh', 'dev', '', '', 604800, ?, 0)",
        )
        .bind(&fresh)
        .execute(&db)
        .await?;
        // expired row: created 8 days ago with a 7-day TTL
        sqlx::query(
            "INSERT INTO sync_outbox (id, to_device_id, ciphertext, nonce, ttl_seconds, created_at, retry_count)
             VALUES ('expired', 'dev', '', '', 604800, ?, 0)",
        )
        .bind(&old)
        .execute(&db)
        .await?;
        // poisoned row: hit the retry ceiling
        sqlx::query(
            "INSERT INTO sync_outbox (id, to_device_id, ciphertext, nonce, ttl_seconds, created_at, retry_count)
             VALUES ('poisoned', 'dev', '', '', 604800, ?, ?)",
        )
        .bind(&fresh)
        .bind(MAX_OUTBOX_RETRIES)
        .execute(&db)
        .await?;

        prune_outbox(&db).await?;

        let remaining: Vec<(String,)> =
            sqlx::query_as("SELECT id FROM sync_outbox ORDER BY id")
                .fetch_all(&db)
                .await?;
        assert_eq!(
            remaining,
            vec![("fresh".to_string(),)],
            "only the fresh row must survive pruning"
        );

        sqlx::query("SELECT crsql_finalize()").execute(&db).await?;
        db.close().await;
        Ok(())
    }

    /// The account-level archive path (what the auto-sync proxy actually uses
    /// for offline delivery) must bring library rows — papers, annotations,
    /// collections, paper_collections, tags, paper_tags — onto a peer that was
    /// offline, and re-delivering the same archive message must be a no-op
    /// (per-sender applied cursor). Regression guard for "我的图书馆不能离线同步".
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn mailbox_account_archive_applies_library_tables_once() -> anyhow::Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "siku-mailbox-account-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;

        let db_a = crate::core::db::tests::connect_with_crsqlite(&dir.join("a.db")).await?;
        let db_b = crate::core::db::tests::connect_with_crsqlite(&dir.join("b.db")).await?;
        sqlx::query(crate::core::db::SCHEMA_INIT_SQL).execute(&db_a).await?;
        sqlx::query(crate::core::db::SCHEMA_INIT_SQL).execute(&db_b).await?;
        crate::core::db::register_crr_tables(&db_a, crate::core::db::CORE_SYNC_TABLES).await?;
        crate::core::db::register_crr_tables(&db_b, crate::core::db::CORE_SYNC_TABLES).await?;

        // A edits its library: a paper, an annotation, a collection and its
        // membership row, a tag and its paper tag.
        let now = "2026-01-01T00:00:00Z";
        sqlx::query(
            "INSERT INTO papers (id, title, authors, keywords, file_path, created_at, updated_at, imported_at) \
             VALUES ('p1', 'Paper One', '[]', '[]', 'blobs/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.pdf', ?, ?, ?)",
        )
        .bind(now).bind(now).bind(now)
        .execute(&db_a)
        .await?;
        sqlx::query(
            "INSERT INTO annotations (id, paper_id, page, type, rect, color, created_at, updated_at) \
             VALUES ('a1', 'p1', 3, 'highlight', '0,0,1,1', '#ffeb3b', ?, ?)",
        )
        .bind(now).bind(now)
        .execute(&db_a)
        .await?;
        sqlx::query(
            "INSERT INTO collections (id, name, created_at) VALUES ('c1', 'Reading List', ?)",
        )
        .bind(now)
        .execute(&db_a)
        .await?;
        sqlx::query("INSERT INTO paper_collections (paper_id, collection_id) VALUES ('p1', 'c1')")
            .execute(&db_a)
            .await?;
        sqlx::query(
            "INSERT INTO tags (id, name, created_at) VALUES ('t1', 'important', ?)",
        )
        .bind(now)
        .execute(&db_a)
        .await?;
        sqlx::query("INSERT INTO paper_tags (paper_id, tag_id) VALUES ('p1', 't1')")
            .execute(&db_a)
            .await?;

        let key = crate::sync::crypto::generate_sync_key();
        use base64::Engine as _;

        // A deposits its changes into the account archive (to_device_id "",
        // account_level = true) exactly like the auto-sync proxy does.
        let changes = crate::sync::crdt::export_changes_since(&db_a, 0).await?;
        assert!(!changes.changes.is_empty(), "A must have library changes");
        let json = serde_json::to_string(&SyncMessage::Changeset(changes))?;
        let (ct, nonce) = crate::sync::crypto::encrypt_bytes(&key, json.as_bytes())
            .map_err(anyhow::Error::msg)?;
        let msg = crate::sync::types::MailboxMessage {
            id: "acct-1".to_string(),
            from_device_id: "device-a".to_string(),
            ciphertext: base64::engine::general_purpose::STANDARD.encode(&ct),
            nonce: base64::engine::general_purpose::STANDARD.encode(&nonce),
            account_level: true,
        };

        // B (offline until now) connects and gets the archive batch.
        let (b_tx, mut b_rx) =
            tokio::sync::mpsc::unbounded_channel::<crate::sync::types::RelayClientMsg>();
        let relay_b = crate::sync::relay_client::RelayClient::new_for_test(b_tx);
        handle_mailbox_batch(&db_b, &dir, &key, &relay_b, &relay_b, "test-self", vec![msg.clone()]).await?;

        for (table, id_col, id) in [
            ("papers", "id", "p1"),
            ("annotations", "id", "a1"),
            ("collections", "id", "c1"),
            ("paper_collections", "paper_id", "p1"),
            ("tags", "id", "t1"),
            ("paper_tags", "paper_id", "p1"),
        ] {
            let count: (i64,) = sqlx::query_as(&format!(
                "SELECT count(*) FROM {table} WHERE {id_col} = ?"
            ))
            .bind(id)
            .fetch_one(&db_b)
            .await?;
            assert_eq!(count.0, 1, "{table} row must reach B via the account archive");
        }

        // B acknowledges; the relay keeps account-level messages. Re-delivering
        // the same archive message must be a no-op (applied cursor), not a
        // duplicate.
        handle_mailbox_batch(&db_b, &dir, &key, &relay_b, &relay_b, "test-self", vec![msg]).await?;
        for table in [
            "papers",
            "annotations",
            "collections",
            "paper_collections",
            "tags",
            "paper_tags",
        ] {
            let count: (i64,) = sqlx::query_as(&format!("SELECT count(*) FROM {table}"))
                .fetch_one(&db_b)
                .await?;
            assert_eq!(count.0, 1, "{table} must not get duplicates on re-delivery");
        }

        // B's reply stream may carry an AttachmentRequest for the referenced
        // PDF; drain whatever was queued (the request itself is validated by
        // the dedicated blob test above).
        while b_rx.try_recv().is_ok() {}

        sqlx::query("SELECT crsql_finalize()").execute(&db_a).await?;
        sqlx::query("SELECT crsql_finalize()").execute(&db_b).await?;
        db_a.close().await;
        db_b.close().await;
        Ok(())
    }

    /// A full snapshot deposited into the account archive must reach a peer
    /// that applies it via `handle_mailbox_batch`. This is the safety net for
    /// rows the DELTA path cannot deliver — e.g. changesets the relay archive
    /// pruned (7-day TTL / 2000-message cap) after the sender's cursor already
    /// advanced past them, or a device that never had a P2P session. It is
    /// also what keeps a "我的图书馆" folder and its notes from being missing
    /// on a device that only ever syncs over the mailbox.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn mailbox_full_snapshot_fills_peer_database() -> anyhow::Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "siku-mailbox-snapshot-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;

        let db_a = crate::core::db::tests::connect_with_crsqlite(&dir.join("a.db")).await?;
        let db_b = crate::core::db::tests::connect_with_crsqlite(&dir.join("b.db")).await?;
        sqlx::query(crate::core::db::SCHEMA_INIT_SQL).execute(&db_a).await?;
        sqlx::query(crate::core::db::SCHEMA_INIT_SQL).execute(&db_b).await?;
        crate::core::db::register_crr_tables(&db_a, crate::core::db::CORE_SYNC_TABLES).await?;
        crate::core::db::register_crr_tables(&db_b, crate::core::db::CORE_SYNC_TABLES).await?;

        // A's library (post-CRR; would also sync as deltas, but the snapshot
        // must carry it regardless).
        let now = "2026-01-01T00:00:00Z";
        sqlx::query(
            "INSERT INTO notes (id, vault_id, title, content, content_plain, tags, aliases, created_at, updated_at) \
             VALUES ('snap-note', 1, 'Snapshot Note', 'body', 'body', '[]', '[]', ?, ?)",
        )
        .bind(now)
        .bind(now)
        .execute(&db_a)
        .await?;
        sqlx::query(
            "INSERT INTO papers (id, title, authors, keywords, created_at, updated_at, imported_at) \
             VALUES ('snap-paper', 'Snapshot Paper', '[]', '[]', ?, ?, ?)",
        )
        .bind(now).bind(now).bind(now)
        .execute(&db_a)
        .await?;

        let key = crate::sync::crypto::generate_sync_key();

        // A deposits a full snapshot into the account archive. The fake relay
        // reports protocol v3, so the deposit must carry slot metadata.
        let (a_tx, mut a_rx) =
            tokio::sync::mpsc::unbounded_channel::<crate::sync::types::RelayClientMsg>();
        let relay_a = crate::sync::relay_client::RelayClient::new_for_test(a_tx);
        relay_a.force_protocol(3);
        let relay_a2 = relay_a.clone();
        let db_a2 = db_a.clone();
        let deliver =
            tokio::spawn(async move { deliver_full_snapshot_mailbox(&db_a2, &relay_a2, &key).await });
        let crate::sync::types::RelayClientMsg::MailboxDeposit { payload } = a_rx
            .recv()
            .await
            .context("A must deposit a snapshot into the account archive")?
        else {
            anyhow::bail!("expected mailbox deposit");
        };
        let slot = payload
            .slot
            .as_ref()
            .expect("v3 checkpoint deposits carry slot metadata");
        assert_eq!(slot.total, 1, "tiny history fits in one slice");
        // Ack so the checkpoint watermark is recorded, then let it finish.
        relay_a.route_ack(crate::sync::types::MailboxDepositAckPayload {
            id: payload.message_id.clone().unwrap_or_default(),
            ok: true,
            error: None,
        });
        deliver.await??;
        let watermark = crate::core::settings_service::get_device_setting(
            &db_a,
            "sync.checkpoint.db_version",
        )
        .await
        .ok()
        .flatten();
        assert!(watermark.is_some(), "acked checkpoint records its watermark");

        // B (offline device) applies the snapshot.
        let (b_tx, _b_rx) =
            tokio::sync::mpsc::unbounded_channel::<crate::sync::types::RelayClientMsg>();
        let relay_b = crate::sync::relay_client::RelayClient::new_for_test(b_tx);
        handle_mailbox_batch(
            &db_b,
            &dir,
            &key,
            &relay_b,
            &relay_b,
            "test-self",
            vec![crate::sync::types::MailboxMessage {
                id: "snap-1".to_string(),
                from_device_id: "device-a".to_string(),
                ciphertext: payload.ciphertext,
                nonce: payload.nonce,
                account_level: true,
            }],
        )
        .await?;

        for (table, id) in [("notes", "snap-note"), ("papers", "snap-paper")] {
            let count: (i64,) = sqlx::query_as(&format!(
                "SELECT count(*) FROM {table} WHERE id = ?"
            ))
            .bind(id)
            .fetch_one(&db_b)
            .await?;
            assert_eq!(count.0, 1, "{table} row must reach B via the mailbox snapshot");
        }

        sqlx::query("SELECT crsql_finalize()").execute(&db_a).await?;
        sqlx::query("SELECT crsql_finalize()").execute(&db_b).await?;
        db_a.close().await;
        db_b.close().await;
        Ok(())
    }

    /// A fresh relay connection whose ServerHello has not arrived yet must NOT
    /// deposit anything: with the capability unknown, a slot-less deposit on a
    /// v3 relay would be stored as a permanent WAL row and accumulate.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn snapshot_deferred_until_relay_hello() -> anyhow::Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "siku-mailbox-defer-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        let db_a = crate::core::db::tests::connect_with_crsqlite(&dir.join("a.db")).await?;
        sqlx::query(crate::core::db::SCHEMA_INIT_SQL).execute(&db_a).await?;
        crate::core::db::register_crr_tables(&db_a, crate::core::db::CORE_SYNC_TABLES).await?;
        sqlx::query(
            "INSERT INTO notes (id, vault_id, title, content, content_plain, tags, aliases, created_at, updated_at) \
             VALUES ('n1', 1, 't', 'b', 'b', '[]', '[]', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
        )
        .execute(&db_a)
        .await?;

        let key = crate::sync::crypto::generate_sync_key();
        let (a_tx, mut a_rx) =
            tokio::sync::mpsc::unbounded_channel::<crate::sync::types::RelayClientMsg>();
        let relay_a = crate::sync::relay_client::RelayClient::new_for_test(a_tx);
        // Protocol Unknown (no ServerHello yet): nothing is deposited.
        deliver_full_snapshot_mailbox(&db_a, &relay_a, &key).await?;
        assert!(
            a_rx.try_recv().is_err(),
            "no snapshot deposit before the relay handshake resolves"
        );
        // Once the relay reports v2 (legacy), the deposit flows again.
        relay_a.force_protocol(2);
        let relay_a2 = relay_a.clone();
        let db_a2 = db_a.clone();
        let deliver =
            tokio::spawn(async move { deliver_full_snapshot_mailbox(&db_a2, &relay_a2, &key).await });
        let msg = a_rx.recv().await.context("legacy relay gets the snapshot")?;
        let crate::sync::types::RelayClientMsg::MailboxDeposit { payload } = msg else {
            anyhow::bail!("expected mailbox deposit");
        };
        assert!(payload.slot.is_none(), "legacy relay gets a slot-less deposit");
        relay_a.route_ack(crate::sync::types::MailboxDepositAckPayload {
            id: payload.message_id.clone().unwrap_or_default(),
            ok: true,
            error: None,
        });
        deliver.await??;

        sqlx::query("SELECT crsql_finalize()").execute(&db_a).await?;
        db_a.close().await;
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    /// The mailbox snapshot's compressed envelope must inflate back to the
    /// exact changeset — receivers never see the wire compression.
    #[test]
    fn compressed_changeset_envelope_roundtrips() -> anyhow::Result<()> {
        let cs = ChangesetMessage {
            changes: vec![CrsqlChange {
                table: "notes".to_string(),
                pk: b"pk-bytes".to_vec(),
                cid: "title".to_string(),
                val: Some("hello 压缩".to_string()),
                col_version: 3,
                db_version: 7,
                site_id: vec![1, 2, 3],
                cl: 1,
                seq: 0,
            }],
            from_db_version: 0,
            to_db_version: 7,
        };
        let env = compressed_changeset_envelope(&cs)?;
        let parsed: SyncMessage = serde_json::from_str(&env)?;
        assert!(
            matches!(parsed, SyncMessage::CompressedChangeset { .. }),
            "snapshot envelope must use the compressed variant"
        );
        match inflate_envelope(parsed)? {
            SyncMessage::Changeset(back) => {
                assert_eq!(back.to_db_version, 7);
                assert_eq!(back.changes.len(), 1);
                assert_eq!(back.changes[0].table, "notes");
                assert_eq!(back.changes[0].val.as_deref(), Some("hello 压缩"));
            }
            _ => anyhow::bail!("expected inflated changeset"),
        }
        // Plain envelopes pass through untouched.
        let plain = SyncMessage::Pull;
        assert!(matches!(inflate_envelope(plain)?, SyncMessage::Pull));
        Ok(())
    }

    /// Multi-hop topology: A creates a note, A→B syncs, then B→C syncs.
    /// Changes received from A carry A's db_version numbers; when B re-exports
    /// them to C using B's own sent cursor, they must NOT be skipped because
    /// their db_version is lower than B's cursor. Regression guard for
    /// "note created on A never reaches C when B is the middleman".
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn changes_received_from_a_are_relayed_through_b_to_c() -> anyhow::Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "siku-relay-hop-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;

        let db_a = crate::core::db::tests::connect_with_crsqlite(&dir.join("a.db")).await?;
        let db_b = crate::core::db::tests::connect_with_crsqlite(&dir.join("b.db")).await?;
        let db_c = crate::core::db::tests::connect_with_crsqlite(&dir.join("c.db")).await?;
        for db in [&db_a, &db_b, &db_c] {
            sqlx::query(crate::core::db::SCHEMA_INIT_SQL).execute(db).await?;
            crate::core::db::register_crr_tables(db, crate::core::db::CORE_SYNC_TABLES).await?;
        }

        let now = "2026-01-01T00:00:00Z";
        // B creates a note and syncs with C FIRST, so B's sent cursor for C is
        // already past B's own early db_versions.
        sqlx::query(
            "INSERT INTO notes (id, vault_id, title, content, content_plain, tags, aliases, created_at, updated_at) \
             VALUES ('b-note', 1, 'B Note', 'b', 'b', '[]', '[]', ?, ?)",
        )
        .bind(now).bind(now)
        .execute(&db_b)
        .await?;
        let b_to_c_1 = crate::sync::crdt::export_changes_since(&db_b, 0).await?;
        assert!(!b_to_c_1.changes.is_empty());
        let mut cursor_b_for_c = b_to_c_1.to_db_version;
        crate::sync::crdt::apply_changes(&db_c, &b_to_c_1).await?;

        // A creates a note and syncs it to B (A's db_version numbering is
        // independent of B's, typically much lower).
        sqlx::query(
            "INSERT INTO notes (id, vault_id, title, content, content_plain, tags, aliases, created_at, updated_at) \
             VALUES ('a-note', 1, 'A Note', 'a', 'a', '[]', '[]', ?, ?)",
        )
        .bind(now).bind(now)
        .execute(&db_a)
        .await?;
        let a_to_b = crate::sync::crdt::export_changes_since(&db_a, 0).await?;
        eprintln!("A→B export rows={} to_db_version={}", a_to_b.changes.len(), a_to_b.to_db_version);
        crate::sync::crdt::apply_changes(&db_b, &a_to_b).await?;

        // Inspect B's crsql_changes after applying A's changes.
        let b_rows: Vec<(String, String, Option<String>, i64, Vec<u8>)> = sqlx::query_as(
            "SELECT \"table\", cid, CAST(val AS TEXT), db_version, site_id FROM crsql_changes ORDER BY db_version",
        )
        .fetch_all(&db_b)
        .await?;
        eprintln!(
            "B crsql_changes after apply ({} rows): {:?}",
            b_rows.len(),
            b_rows
                .iter()
                .map(|(t, cid, val, dv, _)| format!("{t}.{cid}={val:?}@dv{dv}"))
                .collect::<Vec<_>>()
        );
        let b_db_version: (i64,) =
            sqlx::query_as("SELECT crsql_db_version()").fetch_one(&db_b).await?;
        eprintln!("B crsql_db_version()={}", b_db_version.0);

        // B relays to C using its persisted cursor for C. cr-sqlite re-versions
        // applied foreign rows with B's local db_version (see inspection
        // above), so they are NOT skipped even though A's numbering was lower.
        let b_to_c_2 = crate::sync::crdt::export_changes_since(&db_b, cursor_b_for_c).await?;
        eprintln!(
            "B→C cursor={} second export rows={} (a-note title among them: {})",
            cursor_b_for_c,
            b_to_c_2.changes.len(),
            b_to_c_2
                .changes
                .iter()
                .any(|c| c.table == "notes" && c.val.as_deref() == Some("A Note"))
        );
        cursor_b_for_c = cursor_b_for_c.max(b_to_c_2.to_db_version);
        crate::sync::crdt::apply_changes(&db_c, &b_to_c_2).await?;

        let count: (i64,) =
            sqlx::query_as("SELECT count(*) FROM notes WHERE id = 'a-note'")
                .fetch_one(&db_c)
                .await?;
        assert_eq!(
            count.0, 1,
            "A's note must reach C through B, even though its db_version predates B's cursor for C"
        );

        // The other direction: C's changes relayed back through B to A.
        sqlx::query(
            "INSERT INTO notes (id, vault_id, title, content, content_plain, tags, aliases, created_at, updated_at) \
             VALUES ('c-note', 1, 'C Note', 'c', 'c', '[]', '[]', ?, ?)",
        )
        .bind(now).bind(now)
        .execute(&db_c)
        .await?;
        let c_to_b = crate::sync::crdt::export_changes_since(&db_c, 0).await?;
        crate::sync::crdt::apply_changes(&db_b, &c_to_b).await?;
        let b_to_a = crate::sync::crdt::export_changes_since(&db_b, 0).await?;
        crate::sync::crdt::apply_changes(&db_a, &b_to_a).await?;
        let count_c: (i64,) =
            sqlx::query_as("SELECT count(*) FROM notes WHERE id = 'c-note'")
                .fetch_one(&db_a)
                .await?;
        assert_eq!(count_c.0, 1, "C's note must reach A through B");

        for db in [&db_a, &db_b, &db_c] {
            sqlx::query("SELECT crsql_finalize()").execute(db).await?;
            db.close().await;
        }
        Ok(())
    }

    /// Notes search runs against the device-local FTS index (notes_fts),
    /// which is maintained by triggers on the notes table. A note that only
    /// arrives via sync must still be searchable — i.e. cr-sqlite's apply
    /// path must fire the FTS triggers like any normal write.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn synced_note_is_searchable_via_fts() -> anyhow::Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "siku-fts-sync-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;

        let db_a = crate::core::db::tests::connect_with_crsqlite(&dir.join("a.db")).await?;
        let db_b = crate::core::db::tests::connect_with_crsqlite(&dir.join("b.db")).await?;
        for db in [&db_a, &db_b] {
            sqlx::query(crate::core::db::SCHEMA_INIT_SQL).execute(db).await?;
            crate::core::db::register_crr_tables(db, crate::core::db::CORE_SYNC_TABLES).await?;
        }

        let now = "2026-01-01T00:00:00Z";
        sqlx::query(
            "INSERT INTO notes (id, vault_id, title, content, content_plain, tags, aliases, created_at, updated_at) \
             VALUES ('fts-note', 1, 'Neural Sync Paper', 'searchable keyword zzzq', 'searchable keyword zzzq', '[]', '[]', ?, ?)",
        )
        .bind(now).bind(now)
        .execute(&db_a)
        .await?;

        let changes = crate::sync::crdt::export_changes_since(&db_a, 0).await?;
        crate::sync::crdt::apply_changes(&db_b, &changes).await?;

        // The note row exists on B...
        let count: (i64,) = sqlx::query_as("SELECT count(*) FROM notes WHERE id = 'fts-note'")
            .fetch_one(&db_b)
            .await?;
        assert_eq!(count.0, 1, "note must sync to B");

        // ...and must be found by the FTS-based notes search.
        let fts_count: (i64,) = sqlx::query_as(
            "SELECT count(*) FROM notes_fts WHERE notes_fts MATCH 'zzzq'",
        )
        .fetch_one(&db_b)
        .await?;
        assert_eq!(
            fts_count.0, 1,
            "synced note must be in the FTS index (triggers must fire on cr-sqlite apply)"
        );

        for db in [&db_a, &db_b] {
            sqlx::query("SELECT crsql_finalize()").execute(db).await?;
            db.close().await;
        }
        Ok(())
    }

    /// `attachments` rows (paper attachments, including the main-PDF record
    /// created at import) must sync like papers: previously the table was
    /// missing from CORE_SYNC_TABLES, so every paper's attachment list was
    /// empty on peers even though the papers themselves synced.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn paper_attachments_sync_to_peer() -> anyhow::Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "siku-attach-sync-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;

        let db_a = crate::core::db::tests::connect_with_crsqlite(&dir.join("a.db")).await?;
        let db_b = crate::core::db::tests::connect_with_crsqlite(&dir.join("b.db")).await?;
        for db in [&db_a, &db_b] {
            sqlx::query(crate::core::db::SCHEMA_INIT_SQL).execute(db).await?;
            crate::core::db::register_crr_tables(db, crate::core::db::CORE_SYNC_TABLES).await?;
        }

        let now = "2026-01-01T00:00:00Z";
        sqlx::query(
            "INSERT INTO papers (id, title, authors, keywords, file_path, created_at, updated_at, imported_at) \
             VALUES ('p-att', 'Attached Paper', '[]', '[]', 'blobs/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.pdf', ?, ?, ?)",
        )
        .bind(now).bind(now).bind(now)
        .execute(&db_a)
        .await?;
        sqlx::query(
            "INSERT INTO attachments (id, paper_id, file_name, file_path, file_type, description, created_at) \
             VALUES ('att-1', 'p-att', 'main.pdf', 'blobs/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.pdf', 'pdf', 'the pdf', ?)",
        )
        .bind(now)
        .execute(&db_a)
        .await?;
        sqlx::query(
            "INSERT INTO attachments (id, paper_id, file_name, file_path, file_type, created_at) \
             VALUES ('att-2', 'p-att', 'supplement.xlsx', 'blobs/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb.pdf', 'xlsx', ?)",
        )
        .bind(now)
        .execute(&db_a)
        .await?;

        let changes = crate::sync::crdt::export_changes_since(&db_a, 0).await?;
        crate::sync::crdt::apply_changes(&db_b, &changes).await?;

        for id in ["att-1", "att-2"] {
            let count: (i64,) = sqlx::query_as("SELECT count(*) FROM attachments WHERE id = ?")
                .bind(id)
                .fetch_one(&db_b)
                .await?;
            assert_eq!(count.0, 1, "attachment {id} must sync to B");
        }
        let paper_count: (i64,) =
            sqlx::query_as("SELECT count(*) FROM papers WHERE id = 'p-att'")
                .fetch_one(&db_b)
                .await?;
        assert_eq!(paper_count.0, 1);

        for db in [&db_a, &db_b] {
            sqlx::query("SELECT crsql_finalize()").execute(db).await?;
            db.close().await;
        }
        Ok(())
    }

    /// The mailbox cursor may only advance after the relay ACKNOWLEDGES the
    /// deposit (durably stored). A rejected deposit must NOT advance the
    /// cursor; the changeset goes to the outbox for retry instead of being
    /// lost behind the watermark.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn mailbox_cursor_advances_only_after_ack() -> anyhow::Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "siku-ack-cursor-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;

        let db = crate::core::db::tests::connect_with_crsqlite(&dir.join("a.db")).await?;
        sqlx::query(crate::core::db::SCHEMA_INIT_SQL).execute(&db).await?;
        crate::core::db::register_crr_tables(&db, crate::core::db::CORE_SYNC_TABLES).await?;
        let now = "2026-01-01T00:00:00Z";
        sqlx::query(
            "INSERT INTO notes (id, vault_id, title, content, content_plain, tags, aliases, created_at, updated_at) \
             VALUES ('ack-note', 1, 'Ack Note', 'body', 'body', '[]', '[]', ?, ?)",
        )
        .bind(now).bind(now)
        .execute(&db)
        .await?;
        let expected = crate::sync::crdt::export_changes_since(&db, 0).await?.to_db_version;
        let key = crate::sync::crypto::generate_sync_key();
        let cursor_key = sent_cursor_key("account");

        // 1) Accepted deposit → cursor advances.
        {
            let (tx, mut rx) = mpsc::unbounded_channel::<crate::sync::types::RelayClientMsg>();
            let relay = crate::sync::relay_client::RelayClient::new_for_test(tx);
            let relay_for_ack = relay.clone();
            let ack_task = tokio::spawn(async move {
                let msg = rx.recv().await.expect("deposit must be sent");
                let crate::sync::types::RelayClientMsg::MailboxDeposit { payload } = msg else {
                    panic!("expected mailbox deposit");
                };
                let id = payload.message_id.expect("client must send message_id");
                relay_for_ack.route_ack(crate::sync::types::MailboxDepositAckPayload {
                    id,
                    ok: true,
                    error: None,
                });
            });
            let delivered = deliver_changes_mailbox(&db, &relay, &key, "", "account").await?;
            assert_eq!(delivered, expected, "cursor should advance to the acked watermark");
            ack_task.await?;
            let cursor = crate::core::settings_service::get_device_setting(&db, &cursor_key)
                .await
                .ok()
                .flatten()
                .unwrap_or_default();
            assert_eq!(cursor, expected.to_string(), "cursor must be persisted after ack");
        }

        // 2) Rejected deposit → cursor NOT advanced, changeset queued.
        {
            // 2a) No new changes since the acked watermark → no deposit is
            // sent at all (a no-op); the cursor stays put.
            let (tx, _rx) = mpsc::unbounded_channel::<crate::sync::types::RelayClientMsg>();
            let relay = crate::sync::relay_client::RelayClient::new_for_test(tx);
            let delivered = deliver_changes_mailbox(&db, &relay, &key, "", "account").await?;
            assert_eq!(delivered, expected, "no-op call must not move the cursor");

            // 2b) Force a new change; the deposit is now sent and REJECTED by
            // the (fake) relay. The cursor must NOT advance and the changeset
            // must be queued to the outbox.
            sqlx::query(
                "UPDATE notes SET content = 'edited', updated_at = ? WHERE id = 'ack-note'",
            )
            .bind("2026-01-01T00:00:01Z")
            .execute(&db)
            .await?;
            let (tx2, mut rx2) = mpsc::unbounded_channel::<crate::sync::types::RelayClientMsg>();
            let relay2 = crate::sync::relay_client::RelayClient::new_for_test(tx2);
            let relay2_for_ack = relay2.clone();
            let ack_task2 = tokio::spawn(async move {
                let msg = rx2.recv().await.expect("deposit must be sent");
                let crate::sync::types::RelayClientMsg::MailboxDeposit { payload } = msg else {
                    panic!("expected mailbox deposit");
                };
                let id = payload.message_id.expect("client must send message_id");
                relay2_for_ack.route_ack(crate::sync::types::MailboxDepositAckPayload {
                    id,
                    ok: false,
                    error: Some("target device not in room".to_string()),
                });
            });
            let delivered2 = deliver_changes_mailbox(&db, &relay2, &key, "", "account").await?;
            assert_eq!(delivered2, expected, "cursor must NOT advance on rejection");
            ack_task2.await?;

            let outbox: (i64,) = sqlx::query_as("SELECT count(*) FROM sync_outbox")
                .fetch_one(&db)
                .await?;
            assert_eq!(outbox.0, 1, "rejected changeset must be queued for retry");
            let cursor2 = crate::core::settings_service::get_device_setting(&db, &cursor_key)
                .await
                .ok()
                .flatten()
                .unwrap_or_default();
            assert_eq!(cursor2, expected.to_string(), "cursor must stay at the acked watermark");
        }

        sqlx::query("SELECT crsql_finalize()").execute(&db).await?;
        db.close().await;
        Ok(())
    }

    /// Outbox rows are dropped only after the relay ACKS the re-deposit; a
    /// rejected re-deposit keeps the row (retry later).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn outbox_row_dropped_only_after_ack() -> anyhow::Result<()> {
        let _guard = FLUSH_TEST_MUTEX.lock().unwrap();
        flush_backoff_reset();
        let dir = std::env::temp_dir().join(format!(
            "siku-outbox-ack-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;

        let db = crate::core::db::tests::connect_with_crsqlite(&dir.join("a.db")).await?;
        sqlx::query(crate::core::db::SCHEMA_INIT_SQL).execute(&db).await?;
        // sync_outbox must exist (created by SCHEMA_INIT_SQL).
        let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        use base64::Engine as _;
        let ct = base64::engine::general_purpose::STANDARD.encode(b"cipher");
        let nonce_b64 = base64::engine::general_purpose::STANDARD.encode([0u8; 12]);
        sqlx::query(
            "INSERT INTO sync_outbox (id, to_device_id, ciphertext, nonce, ttl_seconds, created_at) \
             VALUES ('o1', 'dev-b', ?, ?, 604800, ?)",
        )
        .bind(&ct)
        .bind(&nonce_b64)
        .bind(&now)
        .execute(&db)
        .await?;

        // Ack accepted → row dropped.
        {
            let (tx, mut rx) = mpsc::unbounded_channel::<crate::sync::types::RelayClientMsg>();
            let relay = crate::sync::relay_client::RelayClient::new_for_test(tx);
            let relay_for_ack = relay.clone();
            let ack_task = tokio::spawn(async move {
                let msg = rx.recv().await.expect("deposit must be sent");
                let crate::sync::types::RelayClientMsg::MailboxDeposit { payload } = msg else {
                    panic!("expected mailbox deposit");
                };
                relay_for_ack.route_ack(crate::sync::types::MailboxDepositAckPayload {
                    id: payload.message_id.unwrap(),
                    ok: true,
                    error: None,
                });
            });
            flush_outbox_with(&db, &relay).await?;
            ack_task.await?;
            let remaining: (i64,) = sqlx::query_as("SELECT count(*) FROM sync_outbox")
                .fetch_one(&db)
                .await?;
            assert_eq!(remaining.0, 0, "acked outbox row must be dropped");
        }

        // Rejected → row kept with bumped retry_count.
        {
            sqlx::query(
                "INSERT INTO sync_outbox (id, to_device_id, ciphertext, nonce, ttl_seconds, created_at) \
                 VALUES ('o2', 'dev-b', ?, ?, 604800, ?)",
            )
            .bind(&ct)
            .bind(&nonce_b64)
            .bind(&now)
            .execute(&db)
            .await?;
            let (tx, mut rx) = mpsc::unbounded_channel::<crate::sync::types::RelayClientMsg>();
            let relay = crate::sync::relay_client::RelayClient::new_for_test(tx);
            let relay_for_ack = relay.clone();
            let ack_task = tokio::spawn(async move {
                let msg = rx.recv().await.expect("deposit must be sent");
                let crate::sync::types::RelayClientMsg::MailboxDeposit { payload } = msg else {
                    panic!("expected mailbox deposit");
                };
                relay_for_ack.route_ack(crate::sync::types::MailboxDepositAckPayload {
                    id: payload.message_id.unwrap(),
                    ok: false,
                    error: Some("target device not in room".to_string()),
                });
            });
            flush_outbox_with(&db, &relay).await?;
            ack_task.await?;
            let retries: (i64,) =
                sqlx::query_as("SELECT retry_count FROM sync_outbox WHERE id = 'o2'")
                    .fetch_one(&db)
                    .await?;
            assert_eq!(retries.0, 1, "rejected row must be kept for retry");
        }

        sqlx::query("SELECT crsql_finalize()").execute(&db).await?;
        db.close().await;
        Ok(())
    }

    /// Backpressure: while an outbox row for the same target is still
    /// pending, repeated deliver attempts must NOT queue duplicates — the
    /// cursor never advanced, so every tick re-exports the same range and
    /// would otherwise grow the outbox without bound while the relay is
    /// unreachable.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn deliver_changes_mailbox_backpressure_keeps_single_outbox_row() -> anyhow::Result<()> {
        let (db, _dir) = create_test_db().await?;
        let now = "2026-01-01T00:00:00Z";
        sqlx::query(
            "INSERT INTO notes (id, vault_id, title, content, content_plain, tags, aliases, created_at, updated_at) \
             VALUES ('bp-note', 1, 'Backpressure', 'body', 'body', '[]', '[]', ?, ?)",
        )
        .bind(now)
        .bind(now)
        .execute(&db)
        .await?;
        let key = crate::sync::crypto::generate_sync_key();

        // First deliver: the relay rejects → exactly one outbox row.
        {
            let (tx, mut rx) = mpsc::unbounded_channel::<crate::sync::types::RelayClientMsg>();
            let relay = crate::sync::relay_client::RelayClient::new_for_test(tx);
            let relay_for_ack = relay.clone();
            let ack_task = tokio::spawn(async move {
                let msg = rx.recv().await.expect("deposit must be sent");
                let crate::sync::types::RelayClientMsg::MailboxDeposit { payload } = msg else {
                    panic!("expected mailbox deposit");
                };
                relay_for_ack.route_ack(crate::sync::types::MailboxDepositAckPayload {
                    id: payload.message_id.unwrap(),
                    ok: false,
                    error: Some("relay overloaded".to_string()),
                });
            });
            deliver_changes_mailbox(&db, &relay, &key, "dev-b", "dev-b").await?;
            ack_task.await?;
        }

        // Further delivers see the pending row and skip entirely: no new
        // deposit is even sent.
        for _ in 0..2 {
            let (tx, mut rx) = mpsc::unbounded_channel::<crate::sync::types::RelayClientMsg>();
            let relay = crate::sync::relay_client::RelayClient::new_for_test(tx);
            deliver_changes_mailbox(&db, &relay, &key, "dev-b", "dev-b").await?;
            assert!(
                rx.try_recv().is_err(),
                "no new deposit may be sent while an outbox row is pending"
            );
        }

        let count: (i64,) =
            sqlx::query_as("SELECT count(*) FROM sync_outbox WHERE to_device_id = 'dev-b'")
                .fetch_one(&db)
                .await?;
        assert_eq!(count.0, 1, "outbox must hold exactly one row per pending range");

        sqlx::query("SELECT crsql_finalize()").execute(&db).await?;
        db.close().await;
        Ok(())
    }

    /// An outbox retry must re-deposit with the SAME message_id the row was
    /// queued with, so the relay dedupes retransmits of a deposit it already
    /// stored (idempotent retry after a lost ack).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn flush_outbox_reuses_stored_message_id() -> anyhow::Result<()> {
        let _guard = FLUSH_TEST_MUTEX.lock().unwrap();
        flush_backoff_reset();
        let (db, _dir) = create_test_db().await?;
        write_outbox_row(&db, "dev-b", b"cipher", &[7u8; 12], "mid-fixed-1", None, None).await?;

        let (tx, mut rx) = mpsc::unbounded_channel::<crate::sync::types::RelayClientMsg>();
        let relay = crate::sync::relay_client::RelayClient::new_for_test(tx);
        let relay_for_ack = relay.clone();
        let ack_task = tokio::spawn(async move {
            let msg = rx.recv().await.expect("deposit must be sent");
            let crate::sync::types::RelayClientMsg::MailboxDeposit { payload } = msg else {
                panic!("expected mailbox deposit");
            };
            assert_eq!(
                payload.message_id.as_deref(),
                Some("mid-fixed-1"),
                "flush must reuse the stored message_id"
            );
            relay_for_ack.route_ack(crate::sync::types::MailboxDepositAckPayload {
                id: "mid-fixed-1".to_string(),
                ok: true,
                error: None,
            });
        });
        flush_outbox_with(&db, &relay).await?;
        ack_task.await?;

        let remaining: (i64,) = sqlx::query_as("SELECT count(*) FROM sync_outbox")
            .fetch_one(&db)
            .await?;
        assert_eq!(remaining.0, 0, "acked outbox row must be dropped");

        sqlx::query("SELECT crsql_finalize()").execute(&db).await?;
        db.close().await;
        Ok(())
    }

    /// A queued row whose wire frame exceeds the relay's hard cap can never be
    /// acked (the relay kills the connection on sight). The flush must drop
    /// such dead letters WITHOUT attempting a deposit — retransmission would
    /// kill the connection on every tick and block all sync (the 22MB
    /// chat-history incident).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn flush_outbox_drops_oversized_dead_letter() -> anyhow::Result<()> {
        let _guard = FLUSH_TEST_MUTEX.lock().unwrap();
        flush_backoff_reset();
        let (db, _dir) = create_test_db().await?;
        // 13MB raw → ~17.3M base64 chars stored, over the 16 MiB frame cap.
        let jumbo = vec![1u8; 13 * 1024 * 1024];
        write_outbox_row(&db, "", &jumbo, &[7u8; 12], "mid-jumbo", None, None).await?;

        let (tx, mut rx) = mpsc::unbounded_channel::<crate::sync::types::RelayClientMsg>();
        let relay = crate::sync::relay_client::RelayClient::new_for_test(tx);
        flush_outbox_with(&db, &relay).await?;
        assert!(
            rx.try_recv().is_err(),
            "an oversized row must be dropped without any deposit attempt"
        );
        let remaining: (i64,) = sqlx::query_as("SELECT count(*) FROM sync_outbox")
            .fetch_one(&db)
            .await?;
        assert_eq!(remaining.0, 0, "oversized dead letter must be dropped");

        sqlx::query("SELECT crsql_finalize()").execute(&db).await?;
        db.close().await;
        Ok(())
    }

    fn test_change(db_version: i64, val_len: usize) -> CrsqlChange {
        CrsqlChange {
            table: "notes".into(),
            pk: b"pk".to_vec(),
            cid: "content".into(),
            val: Some("x".repeat(val_len)),
            col_version: 1,
            db_version,
            site_id: b"site".to_vec(),
            cl: 1,
            seq: 0,
        }
    }

    /// Changeset slicing: rows packed under the byte budget, breaks only at
    /// row boundaries, slices chain via from/to_db_version.
    #[test]
    fn split_changeset_packs_rows_under_budget() {
        let changes: Vec<CrsqlChange> = (1..=10).map(|v| test_change(v, 500)).collect();
        let cs = ChangesetMessage { changes, from_db_version: 0, to_db_version: 10 };
        let slices = split_changeset_by_budget(cs, 2_000);
        assert!(slices.len() >= 3, "10 x ~550B rows under a 2KB budget must produce several slices, got {}", slices.len());
        assert_eq!(slices.first().unwrap().from_db_version, 0);
        for w in slices.windows(2) {
            assert_eq!(w[0].to_db_version, w[1].from_db_version, "slices must chain");
            assert!(w[0].to_db_version < w[1].to_db_version, "versions must advance");
        }
        assert_eq!(slices.last().unwrap().to_db_version, 10);
        for s in &slices {
            let len = serde_json::to_string(&SyncMessage::Changeset(s.clone())).unwrap().len();
            assert!(len <= 2_000 + 600, "slice over budget+one row: {len}");
            assert!(!s.changes.is_empty());
        }
    }

    /// A single row larger than the whole budget forms its own slice (never
    /// silently merged or dropped at this layer).
    #[test]
    fn split_changeset_oversized_row_gets_own_slice() {
        let changes = vec![test_change(1, 100), test_change(2, 100_000), test_change(3, 100)];
        let cs = ChangesetMessage { changes, from_db_version: 0, to_db_version: 3 };
        let slices = split_changeset_by_budget(cs, 2_000);
        assert_eq!(slices.len(), 3);
        assert_eq!(slices[1].changes.len(), 1);
        assert_eq!(slices[1].to_db_version, 2);
        assert_eq!(slices[1].from_db_version, 1);
        assert_eq!(slices[2].from_db_version, 2);
    }

    /// Backoff growth: 10s initial, doubling on consecutive failures, capped
    /// at 5 minutes; reset clears it entirely.
    #[test]
    fn flush_backoff_doubles_and_caps() {
        let _guard = FLUSH_TEST_MUTEX.lock().unwrap();
        flush_backoff_reset();
        flush_backoff_record_failure();
        assert_eq!(
            FLUSH_BACKOFF.lock().unwrap().as_ref().unwrap().current,
            FLUSH_BACKOFF_INITIAL
        );
        flush_backoff_record_failure();
        assert_eq!(
            FLUSH_BACKOFF.lock().unwrap().as_ref().unwrap().current,
            FLUSH_BACKOFF_INITIAL * 2
        );
        for _ in 0..10 {
            flush_backoff_record_failure();
        }
        assert_eq!(
            FLUSH_BACKOFF.lock().unwrap().as_ref().unwrap().current,
            FLUSH_BACKOFF_MAX
        );
        flush_backoff_reset();
        assert!(FLUSH_BACKOFF.lock().unwrap().is_none());
    }

    /// After a transport-level flush failure (ack timeout), the process-level
    /// backoff holds off subsequent flushes instead of re-sending the whole
    /// backlog on the next proxy tick (production: a 13.4MB outbox
    /// retransmitted every 10s for 8 minutes). A successful ack clears it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn flush_outbox_backs_off_after_timeout_until_ack() -> anyhow::Result<()> {
        let _guard = FLUSH_TEST_MUTEX.lock().unwrap();
        flush_backoff_reset();
        let (db, _dir) = create_test_db().await?;
        write_outbox_row(&db, "dev-b", b"cipher", &[7u8; 12], "mid-backoff-1", None, None).await?;

        // No ack arrives → the deposit times out (ack-timeout floor, ~3s) and
        // the flush engages the backoff.
        let (tx, _rx) = mpsc::unbounded_channel::<crate::sync::types::RelayClientMsg>();
        let relay = crate::sync::relay_client::RelayClient::new_for_test(tx);
        flush_outbox_with(&db, &relay).await?;
        assert!(flush_backoff_active(), "a timed-out flush must engage the backoff");
        let kept: (i64,) = sqlx::query_as("SELECT count(*) FROM sync_outbox")
            .fetch_one(&db)
            .await?;
        assert_eq!(kept.0, 1, "an unconfirmed row stays queued (retry count untouched)");

        // Inside the backoff window the flush fast-returns without sending.
        let (tx2, mut rx2) = mpsc::unbounded_channel::<crate::sync::types::RelayClientMsg>();
        let relay2 = crate::sync::relay_client::RelayClient::new_for_test(tx2);
        let start = std::time::Instant::now();
        flush_outbox_with(&db, &relay2).await?;
        assert!(
            start.elapsed() < Duration::from_millis(500),
            "a backed-off flush must fast-return, took {:?}",
            start.elapsed()
        );
        assert!(rx2.try_recv().is_err(), "no deposit may be sent during the backoff");

        // Once the window clears, a successful ack delivers the row and the
        // backoff stays reset.
        flush_backoff_reset();
        let (tx3, mut rx3) = mpsc::unbounded_channel::<crate::sync::types::RelayClientMsg>();
        let relay3 = crate::sync::relay_client::RelayClient::new_for_test(tx3);
        let relay_for_ack = relay3.clone();
        let ack_task = tokio::spawn(async move {
            let msg = rx3.recv().await.expect("deposit must be sent");
            let crate::sync::types::RelayClientMsg::MailboxDeposit { payload } = msg else {
                panic!("expected mailbox deposit");
            };
            relay_for_ack.route_ack(crate::sync::types::MailboxDepositAckPayload {
                id: payload.message_id.unwrap(),
                ok: true,
                error: None,
            });
        });
        flush_outbox_with(&db, &relay3).await?;
        ack_task.await?;
        let remaining: (i64,) = sqlx::query_as("SELECT count(*) FROM sync_outbox")
            .fetch_one(&db)
            .await?;
        assert_eq!(remaining.0, 0, "the row is delivered once the transport recovers");
        assert!(!flush_backoff_active(), "a successful ack must clear the backoff");

        sqlx::query("SELECT crsql_finalize()").execute(&db).await?;
        db.close().await;
        Ok(())
    }

    /// Encrypt a wire message into a mailbox message the way a peer would
    /// have deposited it.
    fn to_mailbox_msg(
        key: &[u8; crate::sync::crypto::SYNC_KEY_LEN],
        msg: &SyncMessage,
        id: &str,
        from: &str,
    ) -> anyhow::Result<crate::sync::types::MailboxMessage> {
        use base64::Engine as _;
        let json = serde_json::to_string(msg)?;
        let (ct, nonce) = crate::sync::crypto::encrypt_bytes(key, json.as_bytes())
            .map_err(anyhow::Error::msg)?;
        Ok(crate::sync::types::MailboxMessage {
            id: id.to_string(),
            from_device_id: from.to_string(),
            ciphertext: base64::engine::general_purpose::STANDARD.encode(&ct),
            nonce: base64::engine::general_purpose::STANDARD.encode(nonce),
            account_level: false,
        })
    }

    /// Decrypt a captured mailbox deposit back into its wire envelope.
    async fn decrypt_deposit(
        key: &[u8; crate::sync::crypto::SYNC_KEY_LEN],
        payload: &crate::sync::types::MailboxDepositPayload,
    ) -> anyhow::Result<SyncMessage> {
        decrypt_mailbox_message(
            key,
            &crate::sync::types::MailboxMessage {
                id: "captured".to_string(),
                from_device_id: "captured".to_string(),
                ciphertext: payload.ciphertext.clone(),
                nonce: payload.nonce.clone(),
                account_level: false,
            },
        )
        .await
    }

    /// Receive the next mailbox deposit from a fake relay, skipping other
    /// frames (notably the `MailboxAck` a processed batch leaves behind).
    async fn recv_deposit(
        rx: &mut mpsc::UnboundedReceiver<crate::sync::types::RelayClientMsg>,
    ) -> anyhow::Result<crate::sync::types::MailboxDepositPayload> {
        loop {
            match rx.recv().await.context("relay channel closed")? {
                crate::sync::types::RelayClientMsg::MailboxDeposit { payload } => {
                    return Ok(payload)
                }
                _ => continue,
            }
        }
    }

    async fn control_payload_for(
        key: &[u8; crate::sync::crypto::SYNC_KEY_LEN],
        from_device_id: &str,
        to_device_id: &str,
        msg: &SyncMessage,
    ) -> anyhow::Result<serde_json::Value> {
        let (tx, mut rx) =
            mpsc::unbounded_channel::<crate::sync::types::RelayClientMsg>();
        let relay = crate::sync::relay_client::RelayClient::new_for_test(tx);
        crate::sync::control_channel::send_control(
            &relay,
            key,
            from_device_id,
            to_device_id,
            msg,
        )?;
        let msg = rx.recv().await.context("control frame must be emitted")?;
        let crate::sync::types::RelayClientMsg::Relay { payload } = msg else {
            anyhow::bail!("expected relay control frame, got {msg:?}");
        };
        Ok(serde_json::json!({
            "from_device_id": from_device_id,
            "to_device_id": to_device_id,
            "ciphertext": payload
                .get("ciphertext")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow::anyhow!("control frame missing ciphertext"))?,
        }))
    }

    /// A blob too large for a single mailbox message arrives as
    /// `AttachmentChunk` slices: the receiver stages them under
    /// `blobs/.incoming/` and assembles the file once every slice is present
    /// — byte-identical, out-of-order delivery included. (A real >20MB blob
    /// would take too long in a test; the chunk messages are self-describing,
    /// so small synthetic slices exercise the same staging/assembly path.)
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mailbox_batch_assembles_chunked_blob() -> anyhow::Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "siku-mailbox-chunk-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;

        let db = crate::core::db::tests::connect_with_crsqlite(&dir.join("b.db")).await?;
        sqlx::query(crate::core::db::SCHEMA_INIT_SQL).execute(&db).await?;
        crate::core::db::register_crr_tables(&db, crate::core::db::CORE_SYNC_TABLES).await?;

        use base64::Engine as _;
        let parts: [&[u8]; 3] = [b"chunk-zero", b"chunk-one", b"chunk-two"];
        let full: Vec<u8> = parts.concat();
        let hash = crate::file_store::sha256_hex(&full);
        let key = crate::sync::crypto::generate_sync_key();

        // Out-of-order delivery: 1, 2, then 0.
        let mut msgs = Vec::new();
        for (i, id) in [(1u32, "c1"), (2, "c2"), (0, "c0")] {
            msgs.push(to_mailbox_msg(
                &key,
                &SyncMessage::AttachmentChunk {
                    hash: hash.clone(),
                    ext: "pdf".to_string(),
                    index: i,
                    total: 3,
                    data: base64::engine::general_purpose::STANDARD.encode(parts[i as usize]),
                },
                id,
                "device-a",
            )?);
        }
        let (tx, _rx) = mpsc::unbounded_channel::<crate::sync::types::RelayClientMsg>();
        let relay = crate::sync::relay_client::RelayClient::new_for_test(tx);
        handle_mailbox_batch(&db, &dir, &key, &relay, &relay, "test-self", msgs).await?;

        assert!(
            crate::file_store::has_blob(&dir, &hash),
            "chunks must assemble into the blob store"
        );
        let received = std::fs::read(crate::file_store::blob_path(&dir, &hash, "pdf"))?;
        assert_eq!(received, full, "assembled blob must be byte-identical");

        sqlx::query("SELECT crsql_finalize()").execute(&db).await?;
        db.close().await;
        Ok(())
    }

    /// Resume: with some chunks already staged, the blob request goes out as
    /// an `AttachmentChunkRequest` carrying only the missing indices — not a
    /// full re-request.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mailbox_blob_resume_requests_only_missing_chunks() -> anyhow::Result<()> {
        let (db, dir) = create_test_db().await?;
        let hash = "c".repeat(64);
        sqlx::query(
            "INSERT INTO papers (id, title, file_path, created_at, updated_at, imported_at) \
             VALUES ('p-resume', 'Resume Paper', ?, ?, ?, ?)",
        )
        .bind(format!("blobs/{hash}.pdf"))
        .bind("2026-01-01T00:00:00Z")
        .bind("2026-01-01T00:00:00Z")
        .bind("2026-01-01T00:00:00Z")
        .execute(&db)
        .await?;

        // Stage chunks 0 and 2 of 4; 1 and 3 are still missing.
        use base64::Engine as _;
        crate::sync::attachments::write_incoming_chunk(
            &dir,
            &hash,
            0,
            4,
            &base64::engine::general_purpose::STANDARD.encode(b"aa"),
        )?;
        crate::sync::attachments::write_incoming_chunk(
            &dir,
            &hash,
            2,
            4,
            &base64::engine::general_purpose::STANDARD.encode(b"cc"),
        )?;

        let key = crate::sync::crypto::generate_sync_key();
        let (tx, mut rx) = mpsc::unbounded_channel::<crate::sync::types::RelayClientMsg>();
        let relay = crate::sync::relay_client::RelayClient::new_for_test(tx);
        request_missing_blobs_over_relay(&db, &dir, &key, &relay, "test-self", "dev-resume-peer").await?;

        let control = rx.recv().await.context("resume request must be sent")?;
        let crate::sync::types::RelayClientMsg::Relay { payload } = control else {
            anyhow::bail!("expected control frame, got {control:?}");
        };
        let wire = payload
            .get("ciphertext")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow::anyhow!("control frame missing ciphertext"))?;
        let envelope = crate::sync::control_channel::decrypt_control(
            &key,
            "dev-resume-peer",
            "test-self",
            "dev-resume-peer",
            wire,
        )?;
        let SyncMessage::AttachmentChunkRequest {
            hash: h,
            ext,
            missing_indices,
        } = envelope
        else {
            anyhow::bail!("expected chunk request, got {envelope:?}");
        };
        assert_eq!(h, hash);
        assert_eq!(ext, "pdf");
        assert_eq!(missing_indices, vec![1, 3], "only the missing slices may be requested");

        sqlx::query("SELECT crsql_finalize()").execute(&db).await?;
        db.close().await;
        Ok(())
    }

    /// Serving a blob over the mailbox attaches the relay dedup key: the
    /// whole-blob key for a single `AttachmentPayload`, `hash:index` keys for
    /// chunks. A chunk resume request is answered with only the requested
    /// slices.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mailbox_blob_answers_carry_dedup_keys() -> anyhow::Result<()> {
        let (db, dir) = create_test_db().await?;
        let blob_bytes = b"small blob served whole or by slice".to_vec();
        let rel = crate::file_store::write_blob(&dir, &blob_bytes, "pdf")?;
        let (hash, ext) = crate::file_store::parse_blob_path(&rel).unwrap();
        let key = crate::sync::crypto::generate_sync_key();

        let (tx, mut rx) = mpsc::unbounded_channel::<crate::sync::types::RelayClientMsg>();
        let relay = crate::sync::relay_client::RelayClient::new_for_test(tx);

        // 1) Whole-blob request (control plane) → one AttachmentPayload with
        // dedup_key = HMAC(key, hash) on the data plane.
        let control = control_payload_for(
            &key,
            "device-b",
            "test-self",
            &SyncMessage::AttachmentRequest {
                hashes: vec![(hash.clone(), ext.clone())],
            },
        )
        .await?;
        handle_control_payload(&db, &dir, &key, &relay, "test-self", &control).await?;
        let payload = recv_deposit(&mut rx).await?;
        assert_eq!(
            payload.dedup_key.as_deref(),
            Some(crate::sync::attachments::blob_dedup_key(&key, &hash).as_str()),
            "whole-blob deposits must carry the blob dedup key"
        );
        let envelope = decrypt_deposit(&key, &payload).await?;
        assert!(
            matches!(envelope, SyncMessage::AttachmentPayload { .. }),
            "small blob must be served whole, got {envelope:?}"
        );

        // 2) Chunk resume request (control plane) → one AttachmentChunk with
        // dedup_key = HMAC(key, "hash:0").
        let control = control_payload_for(
            &key,
            "device-b",
            "test-self",
            &SyncMessage::AttachmentChunkRequest {
                hash: hash.clone(),
                ext: ext.clone(),
                missing_indices: vec![0],
            },
        )
        .await?;
        handle_control_payload(&db, &dir, &key, &relay, "test-self", &control).await?;
        let payload = recv_deposit(&mut rx).await?;
        assert_eq!(
            payload.dedup_key.as_deref(),
            Some(crate::sync::attachments::blob_dedup_key(&key, &format!("{hash}:0")).as_str()),
            "chunk deposits must carry the hash:index dedup key"
        );
        let envelope = decrypt_deposit(&key, &payload).await?;
        let SyncMessage::AttachmentChunk { index, total, data, .. } = envelope else {
            anyhow::bail!("expected attachment chunk, got {envelope:?}");
        };
        assert_eq!((index, total), (0, 1));
        use base64::Engine as _;
        let decoded = base64::engine::general_purpose::STANDARD.decode(data)?;
        assert_eq!(decoded, blob_bytes, "single-slice chunk must carry the whole blob");

        sqlx::query("SELECT crsql_finalize()").execute(&db).await?;
        db.close().await;
        Ok(())
    }

    /// Proactive push: a blob marked pending at write time is deposited into
    /// the account-level archive (to_device_id "") with its dedup key, and the
    /// mark is cleared only after the relay acks. A rejected push re-arms the
    /// mark with a backoff instead of failing the flush.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn flush_pending_blob_pushes_deposits_and_backs_off() -> anyhow::Result<()> {
        let (db, dir) = create_test_db().await?;
        let blob_bytes = b"push me to the archive".to_vec();
        let rel = crate::file_store::write_blob(&dir, &blob_bytes, "pdf")?;
        let (hash, ext) = crate::file_store::parse_blob_path(&rel).unwrap();
        crate::sync::attachments::mark_blob_pending_push(&db, &dir, &hash, &ext).await;
        let key = crate::sync::crypto::generate_sync_key();

        // 1) Rejected push → mark re-armed with a backoff (skipped right now).
        {
            let (tx, mut rx) = mpsc::unbounded_channel::<crate::sync::types::RelayClientMsg>();
            let relay = crate::sync::relay_client::RelayClient::new_for_test(tx);
            let relay_ack = relay.clone();
            let ack_task = tokio::spawn(async move {
                let msg = rx.recv().await.expect("deposit must be sent");
                let crate::sync::types::RelayClientMsg::MailboxDeposit { payload } = msg else {
                    panic!("expected mailbox deposit");
                };
                relay_ack.route_ack(crate::sync::types::MailboxDepositAckPayload {
                    id: payload.message_id.clone().unwrap(),
                    ok: false,
                    error: Some("relay overloaded".to_string()),
                });
            });
            flush_pending_blob_pushes(&db, &dir, &key, &relay).await?;
            ack_task.await?;
            assert!(
                crate::sync::attachments::pending_blob_pushes(&db).await.is_empty(),
                "a failed push must back off, not retry immediately"
            );
        }

        // 2) Acked push → archive deposit with dedup key, mark cleared.
        crate::sync::attachments::mark_push_retry(&db, &hash, &ext, 0).await;
        {
            let (tx, mut rx) = mpsc::unbounded_channel::<crate::sync::types::RelayClientMsg>();
            let relay = crate::sync::relay_client::RelayClient::new_for_test(tx);
            let relay_ack = relay.clone();
            let ack_task = tokio::spawn(async move {
                let msg = rx.recv().await.expect("deposit must be sent");
                let crate::sync::types::RelayClientMsg::MailboxDeposit { payload } = msg else {
                    panic!("expected mailbox deposit");
                };
                relay_ack.route_ack(crate::sync::types::MailboxDepositAckPayload {
                    id: payload.message_id.clone().unwrap(),
                    ok: true,
                    error: None,
                });
                payload
            });
            flush_pending_blob_pushes(&db, &dir, &key, &relay).await?;
            let payload = ack_task.await?;
            assert_eq!(payload.to_device_id, "", "pushes target the account archive");
            assert_eq!(
                payload.dedup_key.as_deref(),
                Some(crate::sync::attachments::blob_dedup_key(&key, &hash).as_str())
            );
            let envelope = decrypt_deposit(&key, &payload).await?;
            let SyncMessage::AttachmentPayload { data, .. } = envelope else {
                anyhow::bail!("expected attachment payload, got {envelope:?}");
            };
            use base64::Engine as _;
            assert_eq!(
                base64::engine::general_purpose::STANDARD.decode(data)?,
                blob_bytes,
                "the archive copy must be byte-identical"
            );
            assert!(
                crate::sync::attachments::pending_blob_pushes(&db).await.is_empty(),
                "an acked push must clear the pending mark"
            );
            // And it must not be re-pended afterwards.
            crate::sync::attachments::mark_blob_pending_push(&db, &dir, &hash, &ext).await;
            assert!(crate::sync::attachments::pending_blob_pushes(&db).await.is_empty());
        }

        sqlx::query("SELECT crsql_finalize()").execute(&db).await?;
        db.close().await;
        Ok(())
    }

    /// A blob above the single-frame cap is pushed as AttachmentChunk slices:
    /// one acked deposit per chunk, `hash:index` dedup keys, mark and
    /// progress cursor cleared once all chunks land.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn flush_pending_blob_pushes_sends_large_blob_as_chunks() -> anyhow::Result<()> {
        let (db, dir) = create_test_db().await?;
        // 8 MiB + 1 byte → just over MAX_MAILBOX_BLOB_BYTES → 3 chunks.
        let blob_bytes = vec![7u8; (MAX_MAILBOX_BLOB_BYTES + 1) as usize];
        let rel = crate::file_store::write_blob(&dir, &blob_bytes, "pdf")?;
        let (hash, ext) = crate::file_store::parse_blob_path(&rel).unwrap();
        crate::sync::attachments::mark_blob_pending_push(&db, &dir, &hash, &ext).await;
        assert_eq!(
            pending_blob_pushes(&db).await.len(),
            1,
            "an over-single-frame blob must still be marked (chunked push)"
        );
        let key = crate::sync::crypto::generate_sync_key();

        let (tx, mut rx) = mpsc::unbounded_channel::<crate::sync::types::RelayClientMsg>();
        let relay = crate::sync::relay_client::RelayClient::new_for_test(tx);
        let relay_ack = relay.clone();
        let ack_task = tokio::spawn(async move {
            let mut payloads = Vec::new();
            for _ in 0..3 {
                let msg = rx.recv().await.expect("3 chunk deposits expected");
                let crate::sync::types::RelayClientMsg::MailboxDeposit { payload } = msg else {
                    panic!("expected mailbox deposit");
                };
                relay_ack.route_ack(crate::sync::types::MailboxDepositAckPayload {
                    id: payload.message_id.clone().unwrap(),
                    ok: true,
                    error: None,
                });
                payloads.push(payload);
            }
            payloads
        });
        flush_pending_blob_pushes(&db, &dir, &key, &relay).await?;
        let payloads = ack_task.await?;

        use base64::Engine as _;
        for (i, payload) in payloads.iter().enumerate() {
            assert_eq!(payload.to_device_id, "", "chunk pushes target the account archive");
            assert_eq!(
                payload.dedup_key.as_deref(),
                Some(crate::sync::attachments::blob_dedup_key(&key, &format!("{hash}:{i}")).as_str()),
                "chunk {i} must carry its hash:index dedup key"
            );
            let envelope = decrypt_deposit(&key, payload).await?;
            let SyncMessage::AttachmentChunk { index, total, data, .. } = envelope else {
                anyhow::bail!("expected attachment chunk, got {envelope:?}");
            };
            assert_eq!((index, total), (i as u32, 3));
            let decoded = base64::engine::general_purpose::STANDARD.decode(data)?;
            let start = i * crate::sync::attachments::CHUNK_RAW_BYTES;
            let end = ((i + 1) * crate::sync::attachments::CHUNK_RAW_BYTES).min(blob_bytes.len());
            assert_eq!(decoded, blob_bytes[start..end], "chunk {i} must match the source slice");
        }
        assert!(
            pending_blob_pushes(&db).await.is_empty(),
            "a completed chunked push must clear the mark"
        );
        assert_eq!(
            crate::sync::attachments::blob_push_chunk_cursor(&db, &hash).await,
            0,
            "the chunk progress key must be cleared with the mark"
        );

        sqlx::query("SELECT crsql_finalize()").execute(&db).await?;
        db.close().await;
        Ok(())
    }

    /// An interrupted chunked push resumes at the persisted chunk cursor
    /// instead of re-transmitting already-acked chunks.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn flush_pending_blob_pushes_chunk_resume_skips_acked() -> anyhow::Result<()> {
        let (db, dir) = create_test_db().await?;
        let blob_bytes = vec![9u8; (MAX_MAILBOX_BLOB_BYTES + 1) as usize];
        let rel = crate::file_store::write_blob(&dir, &blob_bytes, "pdf")?;
        let (hash, ext) = crate::file_store::parse_blob_path(&rel).unwrap();
        crate::sync::attachments::mark_blob_pending_push(&db, &dir, &hash, &ext).await;
        // Simulate an interruption after chunk 0 was acked.
        crate::sync::attachments::note_blob_chunks_pushed(&db, &hash, 1).await;
        let key = crate::sync::crypto::generate_sync_key();

        let (tx, mut rx) = mpsc::unbounded_channel::<crate::sync::types::RelayClientMsg>();
        let relay = crate::sync::relay_client::RelayClient::new_for_test(tx);
        let relay_ack = relay.clone();
        let ack_task = tokio::spawn(async move {
            let mut payloads = Vec::new();
            for _ in 0..2 {
                let msg = rx.recv().await.expect("only the 2 remaining chunks may be sent");
                let crate::sync::types::RelayClientMsg::MailboxDeposit { payload } = msg else {
                    panic!("expected mailbox deposit");
                };
                relay_ack.route_ack(crate::sync::types::MailboxDepositAckPayload {
                    id: payload.message_id.clone().unwrap(),
                    ok: true,
                    error: None,
                });
                payloads.push(payload);
            }
            payloads
        });
        flush_pending_blob_pushes(&db, &dir, &key, &relay).await?;
        let payloads = ack_task.await?;

        assert_eq!(payloads.len(), 2, "chunk 0 must not be re-transmitted");
        for (expect_index, payload) in payloads.iter().enumerate().map(|(k, p)| (k as u32 + 1, p)) {
            let envelope = decrypt_deposit(&key, payload).await?;
            let SyncMessage::AttachmentChunk { index, .. } = envelope else {
                anyhow::bail!("expected attachment chunk, got {envelope:?}");
            };
            assert_eq!(index, expect_index);
        }
        assert!(pending_blob_pushes(&db).await.is_empty());

        sqlx::query("SELECT crsql_finalize()").execute(&db).await?;
        db.close().await;
        Ok(())
    }
}
