use axum::{
    body::Bytes,
    extract::{DefaultBodyLimit, Json, Query, State, WebSocketUpgrade},
    http::StatusCode,
    response::IntoResponse,
    routing::get,
    Router,
};
use axum::extract::ws::{Message, WebSocket};
use rusqlite::OptionalExtension;
use futures::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tracing::{info, warn};

mod auth;
mod db;
mod e2ee;
mod mailbox;
mod object_store;
mod pay;
mod verify;

// ── Configuration ──────────────────────────────────────────────────────────

fn jwt_secret() -> String {
    std::env::var("JWT_SECRET").unwrap_or_else(|_| "siku-dev-secret-change-me".to_string())
}

fn listen_addr() -> String {
    let host = std::env::var("RELAY_HOST").unwrap_or_else(|_| "127.0.0.1".to_string());
    let port = std::env::var("RELAY_PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(8080u16);
    format!("{}:{}", host, port)
}

pub fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

fn unix_now() -> u64 {
    chrono::Utc::now().timestamp().max(0) as u64
}

fn heartbeat_interval() -> Duration {
    let secs = std::env::var("HEARTBEAT_INTERVAL_SECONDS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(30u64);
    Duration::from_secs(secs)
}

fn heartbeat_timeout() -> Duration {
    let secs = std::env::var("HEARTBEAT_TIMEOUT_SECONDS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(60u64);
    Duration::from_secs(secs)
}

/// Admin API token. When unset, all /api/admin/* endpoints return 404.
fn client_version_gate(
    state: &AppState,
    version: Option<&str>,
) -> Result<(), (StatusCode, String)> {
    let Some(minimum) = &state.min_client_version else {
        return Ok(());
    };
    let accepted = version
        .map(|v| version_at_least(v, minimum))
        .unwrap_or(false);
    if accepted {
        Ok(())
    } else {
        Err((
            StatusCode::UPGRADE_REQUIRED,
            format!("client update required (minimum version {minimum})"),
        ))
    }
}

fn admin_token() -> Option<String> {
    std::env::var("RELAY_ADMIN_TOKEN")
        .ok()
        .filter(|t| !t.is_empty())
}

/// Parse a simple `major.minor.patch` client version. Pre-release/build
/// suffixes are ignored; invalid strings are rejected instead of guessed.
fn parse_client_version(value: &str) -> Option<(u64, u64, u64)> {
    let value = value.trim().trim_start_matches('v');
    let core = value
        .split(|c: char| c == '-' || c == '+')
        .next()
        .unwrap_or(value);
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next().unwrap_or("0").parse().ok()?;
    let patch = parts.next().unwrap_or("0").parse().ok()?;
    Some((major, minor, patch))
}

fn version_at_least(version: &str, minimum: &str) -> bool {
    match (parse_client_version(version), parse_client_version(minimum)) {
        (Some(version), Some(minimum)) => version >= minimum,
        _ => false,
    }
}

fn min_client_version() -> Option<String> {
    let value = std::env::var("RELAY_MIN_CLIENT_VERSION")
        .ok()
        .filter(|v| !v.trim().is_empty())?;
    if parse_client_version(&value).is_none() {
        warn!(value = %value, "ignoring invalid RELAY_MIN_CLIENT_VERSION");
        return None;
    }
    Some(value)
}

/// Hard cutover switch: when enabled, accounts without an E2EE key bundle
/// cannot obtain the legacy server-held sync key or join a sync room. New
/// clients must bootstrap E2EE first. Default is off while rolling out the
/// new client; it is flipped only after the rollout is verified.
fn require_e2ee() -> bool {
    // The E2EE rollout has been validated; production defaults to enforcing
    // it. Operators can set RELAY_REQUIRE_E2EE=0 for a staged rollout.
    std::env::var("RELAY_REQUIRE_E2EE")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(true)
}

/// Deleting the last legacy sync keys/mailbox data is irreversible. Require an
/// explicit confirmation after the operator verified the client rollout. The
/// server still enforces E2EE and retains (but stops serving) legacy data
/// while this confirmation is absent.
/// R2 (all_devices) rotation requires every approved device to have a live
/// control connection so offline devices cannot silently fall out of the new
/// key version. The flush/ready barrier is a separate client-side step.
fn r2_require_online() -> bool {
    std::env::var("RELAY_E2EE_R2_REQUIRE_ONLINE")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(true)
}

fn e2ee_cutover_confirmed() -> bool {
    std::env::var("RELAY_E2EE_CUTOVER_CONFIRM")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
}

/// Default per-account mailbox quota (1 GiB) for users without an active
/// custom quota.
fn default_quota_bytes() -> i64 {
    std::env::var("RELAY_DEFAULT_QUOTA_BYTES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1 << 30)
}

/// Out-of-band payment instructions shown to the user when they create an
/// upgrade order (e.g. "Alipay 158xxxx, note your order id").
fn payment_info() -> String {
    std::env::var("RELAY_PAYMENT_INFO").unwrap_or_default()
}

// ── Storage plans ──────────────────────────────────────────────────────────
//
// Pricing is hardcoded here and served via GET /api/plans. Yearly = 10 ×
// monthly; a paid period lasts 30 days (month) or 365 days (year).

#[derive(Clone, Serialize)]
struct Plan {
    id: &'static str,
    name: &'static str,
    quota_bytes: i64,
    monthly_cny: f64,
    yearly_cny: f64,
}

const PLANS: &[Plan] = &[
    Plan { id: "free", name: "Free", quota_bytes: 1 << 30, monthly_cny: 0.0, yearly_cny: 0.0 },
    Plan { id: "plus", name: "Plus", quota_bytes: 10 << 30, monthly_cny: 6.0, yearly_cny: 60.0 },
    Plan { id: "pro", name: "Pro", quota_bytes: 50 << 30, monthly_cny: 15.0, yearly_cny: 150.0 },
    Plan { id: "max", name: "Max", quota_bytes: 200 << 30, monthly_cny: 30.0, yearly_cny: 300.0 },
];

fn find_plan(id: &str) -> Option<&'static Plan> {
    PLANS.iter().find(|p| p.id == id)
}

/// Best-effort label for the plan a quota corresponds to; "custom" when it
/// matches no plan (admin-adjusted quota).
fn plan_id_for_quota(quota_bytes: i64) -> &'static str {
    PLANS
        .iter()
        .find(|p| p.quota_bytes == quota_bytes)
        .map(|p| p.id)
        .unwrap_or("custom")
}

// ── Shared protocol types (mirror of the Siku client) ──────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum RelayClientMsg {
    Join { payload: JoinPayload },
    Signal { payload: SignalPayload },
    Relay { payload: RelayPayload },
    MailboxDeposit { payload: MailboxDepositPayload },
    /// Ask whether a previously deposited message id still exists on this room.
    MailboxDepositStatus { payload: MailboxDepositStatusPayload },
    MailboxPoll { payload: MailboxPollPayload },
    MailboxAck { payload: MailboxAckPayload },
    /// Reply to the server's periodic `Ping`; keeps the connection alive so an
    /// idle device is not dropped by the receive timeout.
    Pong,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct MailboxDepositPayload {
    to_device_id: String,
    ciphertext: String,
    nonce: String,
    #[serde(default)]
    ttl_seconds: Option<u64>,
    /// Client correlation id: echoed back in `MailboxDepositAck` so the sender
    /// only advances its sync cursor after the message is durably stored.
    /// Legacy clients omit it; the relay then generates its own id and sends
    /// an ack the client ignores.
    #[serde(default)]
    message_id: Option<String>,
    /// Opaque content key for blob payloads (`HMAC(sync_key, blob_hash)` — the
    /// relay cannot correlate it with any known file). A second deposit with
    /// the same key in this room is acknowledged without double-storing, so
    /// two devices pushing the same file don't double-spend the quota.
    /// Legacy clients omit it and are never deduped.
    #[serde(default)]
    dedup_key: Option<String>,
    /// State-slot metadata (protocol v3): this deposit is one slice of a
    /// checkpoint group. Account-level only. Legacy clients omit it and their
    /// deposits keep the legacy TTL semantics.
    #[serde(default)]
    slot: Option<mailbox::SlotMeta>,
    /// Object ids referenced by an encrypted ObjectRef envelope. Absent for
    /// legacy clients; Some(empty) marks a deposit as fully indexed. The ids
    /// are already visible to the object-storage API and are used only by GC.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    object_refs: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct MailboxPollPayload {
    #[serde(default)]
    max_count: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct MailboxAckPayload {
    message_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct MailboxMessage {
    id: String,
    from_device_id: String,
    ciphertext: String,
    nonce: String,
    /// True for account-level archive messages (shared by every device of the
    /// account); false for per-device messages.
    #[serde(default)]
    account_level: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct MailboxBatchPayload {
    messages: Vec<MailboxMessage>,
}

/// `MailboxDepositStatus` request/response. Request has only `message_id`;
/// response fills `stored` (or `error`).
#[derive(Debug, Clone, Serialize, Deserialize)]
struct MailboxDepositStatusPayload {
    message_id: String,
    #[serde(default)]
    stored: Option<bool>,
    #[serde(default)]
    error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RelayPayload {
    to_device_id: String,
    ciphertext: String,
    ttl_seconds: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct JoinPayload {
    room_id: String,
    /// PoC pairing: allow the guest to override the token's device identity.
    #[serde(default)]
    device_id: Option<String>,
    /// Transport role for this connection. `control` connections carry
    /// signaling/presence/ephemeral control messages, `data` connections
    /// carry durable mailbox traffic. Omitted by legacy clients, which keep
    /// the old combined behavior.
    #[serde(default)]
    role: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChannelRole {
    Legacy,
    Control,
    Data,
}

impl ChannelRole {
    fn parse(value: Option<&str>) -> Option<Self> {
        match value {
            None | Some("legacy") => Some(Self::Legacy),
            Some("control") => Some(Self::Control),
            Some("data") => Some(Self::Data),
            Some(_) => None,
        }
    }

    fn carries_control(self) -> bool {
        matches!(self, Self::Legacy | Self::Control)
    }

    fn carries_mailbox(self) -> bool {
        matches!(self, Self::Legacy | Self::Data)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SignalPayload {
    to_device_id: String,
    data: SignalData,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
enum SignalData {
    #[serde(alias = "offer")]
    Offer { sdp: String },
    #[serde(alias = "answer")]
    Answer { sdp: String },
    #[serde(alias = "ice")]
    Ice {
        candidate: String,
        sdp_mid: Option<String>,
        sdp_mline_index: Option<u16>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum RelayServerMsg {
    PeerOnline { payload: PeerPayload },
    PeerOffline { payload: PeerPayload },
    Presence { payload: PresencePayload },
    Signal { payload: RelaySignalPayload },
    Relay { payload: serde_json::Value },
    Ping,
    Error { payload: ErrorPayload },
    MailboxBatch { payload: MailboxBatchPayload },
    /// Acknowledges a `MailboxDeposit` after the message is durably stored
    /// (or rejected). `ok=false` means the deposit was NOT stored — the
    /// sender must retry / queue it rather than advance its cursor.
    MailboxDepositAck { payload: MailboxDepositAckPayload },
    /// Response to `MailboxDepositStatus`.
    MailboxDepositStatus { payload: MailboxDepositStatusPayload },
    /// Capability handshake sent right after a successful Join. Lets the
    /// client detect a legacy relay that never acks mailbox deposits instead
    /// of timing out on every deposit. Old clients ignore unknown message
    /// types, so this is safe to send to them.
    ServerHello { payload: ServerHelloPayload },
}

/// Relay protocol versions: 1 = legacy (no mailbox deposit acks), 2 = durable
/// mailbox with `MailboxDepositAck`, 3 = account-archive state slots
/// (persistent WAL, checkpoint groups), 4 = mailbox deposit status queries
/// for outbox reconciliation.
const RELAY_PROTOCOL_VERSION: u32 = 4;

/// Byte budget for one `MailboxBatch` frame. The websocket has no explicit
/// max_message_size (tungstenite's 64MB default applies); a single frame
/// carrying the whole poll result once exceeded that on accounts with large
/// snapshot backlogs, killing delivery. Payload size is approximated by
/// ciphertext + nonce lengths, which dominate the serialized frame.
const MAILBOX_BATCH_MAX_BYTES: usize = 256 * 1024;

/// Group mailbox messages into batches whose cumulative payload stays within
/// `max_bytes`, preserving order. A single message larger than the budget
/// gets its own frame — it must still be deliverable (a ~10MB snapshot is
/// ~16MB base64, well under the 64MB websocket cap). Keep the normal batch
/// small: a deposit ACK shares this WebSocket, and the forwarder can only
/// interleave control messages between frames, not inside one.
fn chunk_mailbox_messages(messages: Vec<MailboxMessage>, max_bytes: usize) -> Vec<Vec<MailboxMessage>> {
    let mut batches: Vec<Vec<MailboxMessage>> = Vec::new();
    let mut current: Vec<MailboxMessage> = Vec::new();
    let mut current_bytes = 0usize;
    for m in messages {
        let size = m.ciphertext.len() + m.nonce.len();
        if !current.is_empty() && current_bytes + size > max_bytes {
            batches.push(std::mem::take(&mut current));
            current_bytes = 0;
        }
        current_bytes += size;
        current.push(m);
    }
    if !current.is_empty() {
        batches.push(current);
    }
    batches
}

/// Send a poll result as one or more byte-budgeted `MailboxBatch` frames.
/// An empty result is still answered with an empty batch: without a frame the
/// client cannot distinguish "no new messages" from "no answer yet", and the
/// empty batch is the relay's explicit "you are up to date" signal. Old
/// clients treat an empty batch as a no-op, so this is additive.
fn send_mailbox_batches(tx: &mpsc::UnboundedSender<RelayServerMsg>, messages: Vec<MailboxMessage>) {
    let batches = chunk_mailbox_messages(messages, MAILBOX_BATCH_MAX_BYTES);
    if batches.is_empty() {
        let _ = tx.send(RelayServerMsg::MailboxBatch {
            payload: MailboxBatchPayload { messages: Vec::new() },
        });
        return;
    }
    for batch in batches {
        let _ = tx.send(RelayServerMsg::MailboxBatch {
            payload: MailboxBatchPayload { messages: batch },
        });
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ServerHelloPayload {
    protocol: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct MailboxDepositAckPayload {
    /// The stored message id (the client's `message_id` when provided).
    id: String,
    ok: bool,
    #[serde(default)]
    error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PeerPayload {
    device_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PresencePayload {
    device_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RelaySignalPayload {
    from_device_id: String,
    to_device_id: String,
    data: SignalData,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ErrorPayload {
    code: String,
    message: String,
}

// ── JWT authentication ─────────────────────────────────────────────────────

#[derive(Debug, Serialize, Deserialize)]
struct Claims {
    sub: String,       // user_id / authorized room_id
    device_id: String,
    exp: usize,
}

fn decode_token(token: &str) -> anyhow::Result<Claims> {
    use jsonwebtoken::{decode, Algorithm, DecodingKey, Validation};
    let mut validation = Validation::new(Algorithm::HS256);
    validation.validate_aud = false;
    let secret = jwt_secret();
    let token_data = decode::<Claims>(
        token,
        &DecodingKey::from_secret(secret.as_bytes()),
        &validation,
    )?;
    Ok(token_data.claims)
}

// ── Room state ─────────────────────────────────────────────────────────────

type DeviceId = String;
type RoomId = String;

struct DeviceConn {
    tx: mpsc::UnboundedSender<RelayServerMsg>,
    role: ChannelRole,
}

struct Room {
    /// device_id -> conn_seq -> connection. A device holds several live
    /// WebSocket connections at once (auto-sync discovery, per-session
    /// signaling, mailbox transports all join the same room under the same
    /// device id), so one connection closing must not mark the whole device
    /// offline while its other connections are still up.
    devices: HashMap<DeviceId, HashMap<u64, DeviceConn>>,
}

fn account_used_bytes(state: &AppState, user_id: &str) -> i64 {
    state.mailboxes.usage_bytes(user_id)
        + state.e2ee.object_used_bytes(user_id) as i64
        + state.e2ee.manifest_used_bytes(user_id) as i64
}

const E2EE_ROTATION_TTL_SECS: u64 = 3600;
const E2EE_PREFLIGHT_TTL_SECS: u64 = 120;
const E2EE_GC_MANIFEST_RETENTION_SECS: u64 = 7 * 24 * 3600;
const E2EE_GC_OBJECT_GRACE_SECS: u64 = 24 * 3600;

fn gc_manifest_retention_secs() -> u64 {
    std::env::var("RELAY_E2EE_GC_MANIFEST_RETENTION_DAYS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .map(|days| days.saturating_mul(24 * 3600))
        .unwrap_or(E2EE_GC_MANIFEST_RETENTION_SECS)
}

fn gc_object_grace_secs() -> u64 {
    std::env::var("RELAY_E2EE_GC_OBJECT_GRACE_HOURS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .map(|hours| hours.saturating_mul(3600))
        .unwrap_or(E2EE_GC_OBJECT_GRACE_SECS)
}

#[derive(Debug, Default, Serialize)]
struct E2eeGcReport {
    dry_run: bool,
    accounts_scanned: usize,
    manifests_selected: usize,
    objects_selected: usize,
    bytes_selected: u64,
    manifests_deleted: usize,
    objects_deleted: usize,
    bytes_reclaimed: u64,
}

#[derive(Debug, Deserialize)]
struct E2eeGcRequest {
    #[serde(default = "default_gc_dry_run")]
    dry_run: bool,
}

fn default_gc_dry_run() -> bool {
    true
}

#[derive(Debug, Default, Serialize)]
struct E2eeObjectMigrationReport {
    dry_run: bool,
    limit: usize,
    local_objects_seen: usize,
    selected: usize,
    migrated: usize,
    bytes_selected: u64,
    bytes_migrated: u64,
}

#[derive(Deserialize)]
struct E2eeObjectMigrationRequest {
    #[serde(default = "default_gc_dry_run")]
    dry_run: bool,
    #[serde(default = "default_object_migration_limit")]
    limit: usize,
}

fn default_object_migration_limit() -> usize {
    1000
}

struct AppState {
    rooms: Mutex<HashMap<RoomId, Room>>,
    db: db::Db,
    auth: auth::Auth,
    mailboxes: mailbox::Mailbox,
    e2ee: e2ee::E2eeStore,
    require_e2ee: bool,
    cutover_confirmed: bool,
    r2_require_online: bool,
    min_client_version: Option<String>,
    gc_lock: tokio::sync::Mutex<()>,
    /// Primary backend for new object writes.
    objects: object_store::ObjectStore,
    /// Local fallback used to read pre-migration objects and as the source for
    /// online object migration after switching the primary to S3.
    local_objects: object_store::LocalObjectStore,
    admin_token: Option<String>,
    default_quota: i64,
    payment_info: String,
    /// 支付宝配置（None = 未配置，在线支付整体降级为线下转账流程）。
    alipay: Option<pay::AlipayConfig>,
    /// 公网可达的 relay 地址（RELAY_PUBLIC_BASE），用于拼 notify/return URL。
    alipay_public_base: Option<String>,
    /// 注册验证码（内存态，重启失效）与发信器（None = 未配置 SMTP，注册
    /// 退化为无验证码的旧流程）。
    codes: verify::VerificationCodes,
    mailer: Option<verify::Mailer>,
}

impl AppState {
    fn new() -> Self {
        let db_path = std::env::var("RELAY_DB_PATH").unwrap_or_else(|_| ":memory:".to_string());
        // Mailbox persistence: separate SQLite file next to the account db.
        // ":memory:" account db → ":memory:" mailbox (ephemeral, tests/dev).
        // All metadata lives in one SQLite database by default. The env
        // overrides remain for deployments that intentionally split stores.
        let mailbox_db_path = std::env::var("RELAY_MAILBOX_DB_PATH")
            .unwrap_or_else(|_| db_path.clone());
        let e2ee_db_path = std::env::var("RELAY_E2EE_DB_PATH")
            .unwrap_or_else(|_| db_path.clone());
        let objects_dir = std::env::var("RELAY_OBJECTS_DIR").unwrap_or_else(|_| {
            if db_path == ":memory:" {
                std::env::temp_dir()
                    .join(format!("siku-relay-objects-{}", uuid::Uuid::new_v4()))
                    .to_string_lossy()
                    .into_owned()
            } else {
                format!("{db_path}.objects")
            }
        });
        let alipay = pay::AlipayConfig::from_env();
        let alipay_public_base = std::env::var("RELAY_PUBLIC_BASE")
            .ok()
            .filter(|v| !v.is_empty());
        if alipay.is_some() && alipay_public_base.is_none() {
            warn!("RELAY_PUBLIC_BASE 未配置，支付宝在线支付不可用（下单不返回 pay_url）");
        }
        let mailer = verify::Mailer::from_env();
        if mailer.is_none() {
            warn!("SMTP 未配置（SMTP_HOST/SMTP_USER/SMTP_PASS），注册退化为无验证码流程");
        }
        let local_objects = object_store::LocalObjectStore::open(&objects_dir)
            .expect("local object store");
        let state = Self {
            rooms: Mutex::new(HashMap::new()),
            db: db::Db::new(std::path::Path::new(&db_path)).expect("account db"),
            auth: auth::Auth::new(jwt_secret()),
            mailboxes: mailbox::Mailbox::open(std::path::Path::new(&mailbox_db_path))
                .expect("mailbox db"),
            e2ee: e2ee::E2eeStore::open(std::path::Path::new(&e2ee_db_path))
                .expect("e2ee metadata db"),
            require_e2ee: require_e2ee(),
            cutover_confirmed: e2ee_cutover_confirmed(),
            r2_require_online: r2_require_online(),
            min_client_version: min_client_version(),
            gc_lock: tokio::sync::Mutex::new(()),
            objects: object_store::ObjectStore::open(&objects_dir).expect("object store"),
            local_objects,
            admin_token: admin_token(),
            default_quota: default_quota_bytes(),
            payment_info: payment_info(),
            alipay,
            alipay_public_base,
            codes: verify::VerificationCodes::new(),
            mailer,
        };
        if state.require_e2ee {
            state.maybe_purge_legacy_for_cutover();
        }
        state
    }

    async fn object_exists_by_meta(
        &self,
        user_id: &str,
        object: &e2ee::ObjectMeta,
    ) -> bool {
        match object.backend.as_str() {
            "local" => self.local_objects.exists(user_id, &object.object_id).await,
            "s3" => match &self.objects {
                object_store::ObjectStore::S3(store) => {
                    store.exists(user_id, &object.object_id).await
                }
                _ => false,
            },
            _ => false,
        }
    }

    async fn object_get_by_meta(
        &self,
        user_id: &str,
        object: &e2ee::ObjectMeta,
    ) -> Result<Vec<u8>, String> {
        match object.backend.as_str() {
            "local" => self.local_objects.get(user_id, &object.object_id).await,
            "s3" => match &self.objects {
                object_store::ObjectStore::S3(store) => {
                    store.get(user_id, &object.object_id).await
                }
                _ => Err("object is on S3 but this relay is configured for local objects".to_string()),
            },
            other => Err(format!("unsupported object backend {other}")),
        }
    }

    async fn object_put_for_meta(
        &self,
        user_id: &str,
        object: &e2ee::ObjectMeta,
        bytes: &[u8],
    ) -> Result<(), String> {
        match object.backend.as_str() {
            "local" => self.local_objects.put(user_id, &object.object_id, bytes).await,
            "s3" => match &self.objects {
                object_store::ObjectStore::S3(store) => {
                    store.put(user_id, &object.object_id, bytes).await
                }
                _ => Err("object is on S3 but this relay is configured for local objects".to_string()),
            },
            other => Err(format!("unsupported object backend {other}")),
        }
    }

    async fn object_remove_by_meta(
        &self,
        user_id: &str,
        object: &e2ee::ObjectMeta,
    ) -> Result<(), String> {
        match object.backend.as_str() {
            "local" => self.local_objects.remove(user_id, &object.object_id).await,
            "s3" => match &self.objects {
                object_store::ObjectStore::S3(store) => {
                    store.remove(user_id, &object.object_id).await
                }
                _ => Err("object is on S3 but this relay is configured for local objects".to_string()),
            },
            other => Err(format!("unsupported object backend {other}")),
        }
    }

    /// Online one-object-at-a-time migration from the local fallback store to
    /// the S3 primary. Reads keep using metadata.backend until each object is
    /// copied, verified and switched, so live traffic is not interrupted.
    async fn run_object_migration(
        &self,
        dry_run: bool,
        limit: usize,
    ) -> Result<E2eeObjectMigrationReport, String> {
        let _guard = self.gc_lock.lock().await;
        let s3 = match &self.objects {
            object_store::ObjectStore::S3(store) => store,
            object_store::ObjectStore::Local(_) => {
                return Err("object migration requires RELAY_OBJECT_STORE=s3".to_string())
            }
        };
        let mut report = E2eeObjectMigrationReport {
            dry_run,
            limit,
            ..Default::default()
        };
        'outer: for user in self.db.list_users() {
            for object in self.e2ee.objects(&user.id) {
                if object.backend != "local" {
                    continue;
                }
                report.local_objects_seen += 1;
                if report.selected >= limit {
                    break 'outer;
                }
                report.selected += 1;
                if dry_run {
                    report.bytes_selected += object.size;
                    continue;
                }
                let payload = self
                    .local_objects
                    .get(&user.id, &object.object_id)
                    .await
                    .map_err(|e| format!("read local object {}: {e}", object.object_id))?;
                if payload.len() as u64 != object.size {
                    return Err(format!(
                        "local object {} size does not match metadata",
                        object.object_id
                    ));
                }
                s3.put(&user.id, &object.object_id, &payload)
                    .await
                    .map_err(|e| format!("copy object {}: {e}", object.object_id))?;
                let verified = s3
                    .get(&user.id, &object.object_id)
                    .await
                    .map_err(|e| format!("verify object {}: {e}", object.object_id))?;
                if verified != payload {
                    return Err(format!(
                        "copied object {} does not match local bytes",
                        object.object_id
                    ));
                }
                let digest = {
                    use sha2::Digest as _;
                    hex::encode(sha2::Sha256::digest(&payload))
                };
                self.e2ee
                    .mark_object_stored(
                        &user.id,
                        &object.object_id,
                        "s3",
                        &digest,
                        payload.len() as u64,
                    )
                    .map_err(|e| {
                        format!("update object {} metadata: {e}", object.object_id)
                    })?;
                report.migrated += 1;
                report.bytes_migrated += payload.len() as u64;
            }
        }
        Ok(report)
    }

    /// Startup guard: enforce E2EE immediately, but only physically purge
    /// retained legacy ciphertext after an explicit cutover confirmation.
    /// This lets an operator verify client rollout via the admin report while
    /// old clients are already blocked from syncing.
    fn maybe_purge_legacy_for_cutover(&self) {
        let legacy_accounts = self
            .db
            .list_users()
            .into_iter()
            .filter(|u| self.e2ee.account(&u.id).is_none())
            .count();
        if legacy_accounts > 0 {
            // The server-held plaintext sync_key must never survive in an
            // E2EE-enforced deployment, even while we retain the encrypted
            // mailbox long enough for rollout verification. Clearing the keys
            // makes the retained ciphertext undecryptable for old clients.
            let cleared_keys = self.clear_legacy_sync_keys();
            if !self.cutover_confirmed {
                warn!(
                    legacy_accounts,
                    cleared_keys,
                    "legacy sync_key values were removed; encrypted legacy mailbox data is retained until RELAY_E2EE_CUTOVER_CONFIRM=1 is set after verifying the client rollout"
                );
                return;
            }
        }
        self.purge_legacy_for_cutover();
    }

    fn clear_legacy_sync_keys(&self) -> usize {
        let mut cleared = 0usize;
        for user in self.db.list_users() {
            if self.e2ee.account(&user.id).is_some() || user.sync_key.is_empty() {
                continue;
            }
            if self.db.clear_user_sync_key(&user.id).is_ok() {
                cleared += 1;
            }
        }
        cleared
    }

    /// Final legacy cutover: after RELAY_REQUIRE_E2EE is enabled, remove the
    /// server-held old sync keys and legacy mailbox payloads for every account
    /// that has not yet installed an E2EE bundle. Clients keep their local
    /// data and must bootstrap E2EE; the relay must not retain decryptable
    /// legacy copies indefinitely.
    fn purge_legacy_for_cutover(&self) {
        let mut purged_users = 0usize;
        let mut purged_messages = 0usize;
        for user in self.db.list_users() {
            if self.e2ee.account(&user.id).is_some() {
                continue;
            }
            let had_key = !user.sync_key.is_empty();
            if had_key {
                let _ = self.db.clear_user_sync_key(&user.id);
            }
            if let Ok(messages) = self.mailboxes.purge_room(&user.id) {
                purged_messages += messages;
            }
            purged_users += 1;
        }
        if purged_users > 0 {
            info!(
                users = purged_users,
                messages = purged_messages,
                "E2EE cutover purged legacy server keys and mailbox data"
            );
        }
    }

    /// 该订单的在线支付页 URL：仅当订单仍 pending、选了支付宝渠道且在线支付
    /// 配置完整时可用。
    fn order_pay_url(&self, order: &db::Order) -> Option<String> {
        if order.status != db::OrderStatus::Pending || order.channel.as_deref() != Some("alipay") {
            return None;
        }
        let base = self.alipay_public_base.as_ref()?;
        self.alipay.as_ref()?;
        Some(format!("{}/pay/{}", base.trim_end_matches('/'), order.id))
    }

    /// The quota currently in force for a user: their custom quota while it
    /// has not expired (None expiry = permanent, admin-granted), otherwise
    /// the relay default. Computed on use — no expiry sweeper needed, and a
    /// lapsed subscription only rejects NEW writes (existing rows age out
    /// via TTL or ack).
    fn effective_quota(&self, user_id: &str) -> (i64, Option<String>) {
        if let Some((Some(quota), expires_at)) = self.db.get_user_quota(user_id) {
            let active = match &expires_at {
                None => true,
                Some(ts) => chrono::DateTime::parse_from_rfc3339(ts)
                    .map(|t| t > chrono::Utc::now())
                    .unwrap_or(false),
            };
            if active {
                return (quota, expires_at);
            }
        }
        (self.default_quota, None)
    }

    fn is_online(&self, device_id: &str) -> bool {
        let rooms = self.rooms.lock().unwrap();
        rooms.values().any(|room| room.devices.contains_key(device_id))
    }

    fn join(
        &self,
        room_id: &str,
        device_id: &str,
        conn_seq: u64,
        tx: mpsc::UnboundedSender<RelayServerMsg>,
        role: ChannelRole,
    ) {
        let mut rooms = self.rooms.lock().unwrap();
        let room = rooms.entry(room_id.to_string()).or_insert_with(|| Room {
            devices: HashMap::new(),
        });
        room.devices
            .entry(device_id.to_string())
            .or_default()
            .insert(conn_seq, DeviceConn { tx, role });
    }

    /// A device may hold several data transports. Only the first one should
    /// receive the pending mailbox page; later ones use explicit polls.
    fn should_deliver_pending_mailbox(
        &self,
        room_id: &str,
        device_id: &str,
        role: ChannelRole,
    ) -> bool {
        if !role.carries_mailbox() {
            return false;
        }
        let rooms = self.rooms.lock().unwrap();
        let Some(room) = rooms.get(room_id) else {
            return true;
        };
        let Some(conns) = room.devices.get(device_id) else {
            return true;
        };
        match role {
            // A legacy connection keeps the historical "first connection of
            // any kind" behavior.
            ChannelRole::Legacy => !conns.values().any(|c| c.role.carries_mailbox()),
            ChannelRole::Data => !conns.values().any(|c| c.role.carries_mailbox()),
            ChannelRole::Control => false,
        }
    }

    fn has_control_connection(&self, room_id: &str, device_id: &str) -> bool {
        let rooms = self.rooms.lock().unwrap();
        rooms
            .get(room_id)
            .and_then(|room| room.devices.get(device_id))
            .map(|conns| conns.values().any(|c| c.role.carries_control()))
            .unwrap_or(false)
    }

    fn leave(&self, room_id: &str, device_id: &str, conn_seq: u64) {
        let mut rooms = self.rooms.lock().unwrap();
        if let Some(room) = rooms.get_mut(room_id) {
            let removed = room
                .devices
                .get_mut(device_id)
                .map(|conns| conns.remove(&conn_seq).is_some())
                .unwrap_or(false);
            if removed {
                // Only forget the device when its LAST connection is gone;
                // other live transports must keep it marked online.
                let empty_device = room
                    .devices
                    .get(device_id)
                    .map(|conns| conns.is_empty())
                    .unwrap_or(false);
                if empty_device {
                    room.devices.remove(device_id);
                    if room.devices.is_empty() {
                        rooms.remove(room_id);
                    }
                }
            }
        }
    }

    /// Monotonic counter shared by all connections; a reconnect for the same
    /// device gets a fresh sequence so its cleanup cannot hurt newer conns.
    fn next_conn_seq() -> u64 {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(1);
        SEQ.fetch_add(1, Ordering::Relaxed)
    }

    fn device_ids_in_room(&self, room_id: &str) -> Vec<String> {
        let rooms = self.rooms.lock().unwrap();
        rooms
            .get(room_id)
            .map(|room| room.devices.keys().cloned().collect())
            .unwrap_or_default()
    }

    /// Send only to control-capable connections. Signaling, presence and
    /// ephemeral control messages must never be written to a data transport.
    fn send_to_control(&self, room_id: &str, device_id: &str, msg: RelayServerMsg) -> bool {
        let rooms = self.rooms.lock().unwrap();
        if let Some(room) = rooms.get(room_id) {
            if let Some(conns) = room.devices.get(device_id) {
                let mut delivered = false;
                for conn in conns.values().filter(|c| c.role.carries_control()) {
                    if conn.tx.send(msg.clone()).is_ok() {
                        delivered = true;
                    }
                }
                return delivered;
            }
        }
        false
    }

    fn broadcast_control(&self, room_id: &str, except: Option<&str>, msg: RelayServerMsg) {
        let rooms = self.rooms.lock().unwrap();
        if let Some(room) = rooms.get(room_id) {
            for (id, conns) in &room.devices {
                if except == Some(id.as_str()) {
                    continue;
                }
                for conn in conns.values().filter(|c| c.role.carries_control()) {
                    let _ = conn.tx.send(msg.clone());
                }
            }
        }
    }

    /// Mark-and-sweep GC for retired manifest generations and unreferenced
    /// E2EE object blobs. Only active E2EE accounts participate. Mailbox
    /// references are read from the mailbox database; unindexed legacy
    /// messages create a timestamp cutoff below which objects are retained.
    async fn run_e2ee_gc_with(
        &self,
        dry_run: bool,
        manifest_retention_secs: u64,
        object_grace_secs: u64,
    ) -> E2eeGcReport {
        let _guard = self.gc_lock.lock().await;
        let now = unix_now();
        let manifest_cutoff = now.saturating_sub(manifest_retention_secs);
        let object_cutoff = now.saturating_sub(object_grace_secs);
        let mut report = E2eeGcReport {
            dry_run,
            ..Default::default()
        };

        for user in self.db.list_users() {
            let Some(account) = self.e2ee.account(&user.id) else {
                continue;
            };
            if account.state != "active" {
                continue;
            }
            if self.e2ee.active_rotation(&user.id).is_some() {
                // A rotation session owns staged objects/manifests; leave the
                // whole account alone until it commits, aborts or expires.
                continue;
            }
            report.accounts_scanned += 1;
            let latest = self.e2ee.latest_manifest_id(&user.id);
            let manifests = self.e2ee.manifests(&user.id);
            let deletable: Vec<String> = manifests
                .iter()
                .filter(|manifest| Some(&manifest.manifest_id) != latest.as_ref())
                .filter(|manifest| {
                    manifest
                        .retired_at
                        .is_some_and(|retired_at| retired_at <= manifest_cutoff)
                })
                .map(|manifest| manifest.manifest_id.clone())
                .collect();
            report.manifests_selected += deletable.len();

            if !dry_run {
                for manifest_id in &deletable {
                    match self.e2ee.delete_manifest(&user.id, manifest_id) {
                        Ok(true) => report.manifests_deleted += 1,
                        Ok(false) => {}
                        Err(error) => {
                            warn!(user = %user.id, manifest = %manifest_id, %error, "E2EE manifest GC skipped");
                        }
                    }
                }
            }

            // For dry-run, project away the manifests that would be deleted.
            // For a real run, re-read the survivors so a concurrent latest
            // manifest change never makes us delete an object it references.
            let delete_set: HashSet<String> = deletable.into_iter().collect();
            let retained_manifests: Vec<e2ee::ManifestGcInfo> = if dry_run {
                manifests
                    .into_iter()
                    .filter(|manifest| !delete_set.contains(&manifest.manifest_id))
                    .collect()
            } else {
                self.e2ee.manifests(&user.id)
            };
            let mut live_objects: HashSet<String> =
                self.mailboxes.object_refs(&user.id).into_iter().collect();
            for manifest in retained_manifests {
                live_objects.extend(
                    self.e2ee
                        .manifest_object_ids(&user.id, &manifest.manifest_id),
                );
            }
            let legacy_cutoff = self
                .mailboxes
                .unindexed_object_ref_cutoff(&user.id)
                .unwrap_or(0);
            let candidates: Vec<e2ee::ObjectMeta> = self
                .e2ee
                .objects(&user.id)
                .into_iter()
                .filter(|object| object.created_at <= object_cutoff)
                .filter(|object| object.created_at > legacy_cutoff)
                .filter(|object| !live_objects.contains(&object.object_id))
                .collect();
            report.objects_selected += candidates.len();
            report.bytes_selected += candidates.iter().map(|object| object.size).sum::<u64>();
            if dry_run {
                continue;
            }
            for object in candidates {
                match self.object_remove_by_meta(&user.id, &object).await {
                    Ok(()) => {
                        if self
                            .e2ee
                            .delete_object_metadata(&user.id, &object.object_id)
                        {
                            report.objects_deleted += 1;
                            report.bytes_reclaimed += object.size;
                        }
                    }
                    Err(error) => {
                        warn!(user = %user.id, object = %object.object_id, %error, "E2EE object GC delete failed");
                    }
                }
            }
        }
        info!(
            dry_run = report.dry_run,
            accounts = report.accounts_scanned,
            manifests = report.manifests_deleted,
            objects = report.objects_deleted,
            bytes = report.bytes_reclaimed,
            "E2EE GC completed"
        );
        report
    }
}

// ── HTTP / WebSocket handlers ──────────────────────────────────────────────

/// Extract the device JWT from the request. Newer clients send it in the
/// `Authorization: Bearer <token>` header (never logged by proxies); the
/// legacy `?token=` query string is still accepted for older clients.
fn extract_token(headers: &axum::http::HeaderMap, query: &HashMap<String, String>) -> Option<String> {
    headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(|s| s.trim().to_string())
        .or_else(|| query.get("token").cloned())
}

async fn signaling_handler(
    ws: WebSocketUpgrade,
    Query(query): Query<HashMap<String, String>>,
    headers: axum::http::HeaderMap,
    State(state): State<Arc<AppState>>,
) -> impl IntoResponse {
    let Some(token) = extract_token(&headers, &query) else {
        warn!("websocket connection without token");
        return (StatusCode::UNAUTHORIZED, "missing token").into_response();
    };
    let claims = match decode_token(&token) {
        Ok(c) => c,
        Err(e) => {
            warn!(error = %e, "invalid token");
            return (StatusCode::UNAUTHORIZED, "invalid token").into_response();
        }
    };
    // Only registered, non-revoked devices may connect, even with a
    // still-valid JWT. `revoked_at` only exists on legacy rows (device
    // removal replaced revocation); unknown devices are rejected outright —
    // otherwise a removed device could keep syncing until its JWT expired.
    match state.db.get_device(&claims.device_id) {
        Some(d) if d.revoked_at.is_none() => {
            if let Err((status, message)) = client_version_gate(&state, d.client_version.as_deref()) {
                return (status, message).into_response();
            }
            state.db.touch_device(&claims.device_id);
        }
        Some(_) => {
            warn!(device_id = %claims.device_id, "connection rejected: device revoked");
            return (StatusCode::UNAUTHORIZED, "device revoked").into_response();
        }
        None => {
            warn!(device_id = %claims.device_id, "connection rejected: unknown device");
            return (StatusCode::UNAUTHORIZED, "unknown device").into_response();
        }
    }
    info!(device_id = %claims.device_id, room = %claims.sub, "websocket connected");
    ws.on_upgrade(move |socket| handle_socket(socket, state, claims))
}

async fn handle_socket(socket: WebSocket, state: Arc<AppState>, claims: Claims) {
    let (mut sender, mut receiver) = socket.split();
    let (tx, mut rx) = mpsc::unbounded_channel::<RelayServerMsg>();
    // Control frames (ServerHello / deposit ACK) must not sit behind a large
    // mailbox batch that is already queued for this device. Priority frames
    // are selected before normal frames between WebSocket writes.
    let (priority_tx, mut priority_rx) = mpsc::unbounded_channel::<RelayServerMsg>();

    let room_id = claims.sub;
    let device_id = claims.device_id;
    let mut joined_room: Option<String> = None;
    let mut joined_role: Option<ChannelRole> = None;
    let conn_seq = AppState::next_conn_seq();

    // Forward server -> client messages over the WebSocket.
    let forward_task = tokio::spawn(async move {
        loop {
            let msg = tokio::select! {
                biased;
                msg = priority_rx.recv() => msg,
                msg = rx.recv() => msg,
            };
            let Some(msg) = msg else {
                break;
            };
            let json = match serde_json::to_string(&msg) {
                Ok(j) => j,
                Err(e) => {
                    warn!(error = %e, "failed to serialize server msg");
                    continue;
                }
            };
            if sender.send(Message::Text(json)).await.is_err() {
                break;
            }
        }
    });

    // Heartbeat: send Ping periodically.
    let tx_heartbeat = tx.clone();
    let heartbeat_task = tokio::spawn(async move {
        let interval = heartbeat_interval();
        loop {
            tokio::time::sleep(interval).await;
            if tx_heartbeat.send(RelayServerMsg::Ping).is_err() {
                break;
            }
        }
    });

    // Read client messages.
    let result = loop {
        let timeout = tokio::time::timeout(heartbeat_timeout(), receiver.next());
        match timeout.await {
            Ok(Some(Ok(Message::Text(text)))) => {
                let client_msg = match serde_json::from_str::<RelayClientMsg>(&text) {
                    Ok(m) => m,
                    Err(e) => {
                        warn!(error = %e, text = %text, "failed to parse client msg");
                        let _ = tx.send(RelayServerMsg::Error {
                            payload: ErrorPayload {
                                code: "bad_request".to_string(),
                                message: format!("parse error: {}", e),
                            },
                        });
                        continue;
                    }
                };

                match client_msg {
                    RelayClientMsg::Join { payload } => {
                        let join_started = Instant::now();
                        // In PoC the token's subject authorizes exactly one room.
                        if payload.room_id != room_id {
                            let _ = tx.send(RelayServerMsg::Error {
                                payload: ErrorPayload {
                                    code: "forbidden".to_string(),
                                    message: "room_id does not match token".to_string(),
                                },
                            });
                            continue;
                        }

                        // PoC pairing: the guest may join under the identity
                        // assigned in the pairing payload. The account phase
                        // removes this override (each device has its own token).
                        let join_device_id =
                            payload.device_id.clone().unwrap_or_else(|| device_id.clone());
                        let Some(role) = ChannelRole::parse(payload.role.as_deref()) else {
                            let _ = tx.send(RelayServerMsg::Error {
                                payload: ErrorPayload {
                                    code: "bad_request".to_string(),
                                    message: "unknown join role".to_string(),
                                },
                            });
                            continue;
                        };
                        // Once an account is on E2EE, only devices with an
                        // approved wrapped root key may join the signaling
                        // room. This also blocks old clients on other devices
                        // that still hold the server-issued legacy sync key.
                        if let Some(account) = state.e2ee.account(&room_id) {
                            let approved = account.state == "active"
                                && join_device_id == device_id
                                && state
                                    .e2ee
                                    .device_wrap(&room_id, account.key_version, &join_device_id)
                                    .is_some();
                            if !approved {
                                let _ = tx.send(RelayServerMsg::Error {
                                    payload: ErrorPayload {
                                        code: "e2ee_device_not_approved".to_string(),
                                        message: "this device is not approved for the E2EE account".to_string(),
                                    },
                                });
                                continue;
                            }
                        } else if state.require_e2ee {
                            let _ = tx.send(RelayServerMsg::Error {
                                payload: ErrorPayload {
                                    code: "e2ee_required".to_string(),
                                    message: "this account must enable E2EE before syncing".to_string(),
                                },
                            });
                            continue;
                        }
                        info!(device_id = %join_device_id, room = %room_id, "join received");

                        // Leave previous room if any.
                        if let Some(prev) = joined_room.take() {
                            let previous_was_control =
                                joined_role.map(|r| r.carries_control()).unwrap_or(false);
                            state.mailboxes.remove_device(&prev, &device_id);
                            state.leave(&prev, &device_id, conn_seq);
                            if previous_was_control
                                && !state.has_control_connection(&prev, &device_id)
                            {
                                state.broadcast_control(
                                    &prev,
                                    Some(&device_id),
                                    RelayServerMsg::PeerOffline {
                                        payload: PeerPayload {
                                            device_id: device_id.clone(),
                                        },
                                    },
                                );
                            }
                            if previous_was_control {
                                let ids = state.device_ids_in_room(&prev);
                                state.broadcast_control(
                                    &prev,
                                    Some(&device_id),
                                    RelayServerMsg::Presence {
                                        payload: PresencePayload { device_ids: ids },
                                    },
                                );
                            }
                        }

                        // Deliver pending encrypted mailbox messages only on
                        // the device's first DATA connection. Control-only
                        // connections must never receive mailbox traffic, and
                        // a second data transport (e.g. a mailbox listener)
                        // must not receive the same pending page twice.
                        let is_first_mailbox_connection = state
                            .should_deliver_pending_mailbox(&room_id, &join_device_id, role);
                        let had_control_connection =
                            state.has_control_connection(&room_id, &join_device_id);

                        state.join(&room_id, &join_device_id, conn_seq, tx.clone(), role);
                        joined_room = Some(room_id.clone());
                        joined_role = Some(role);

                        // Capability handshake, sent before any mailbox work so
                        // a slow/locked mailbox DB cannot delay the client's
                        // protocol detection. Clients that predate this message
                        // ignore the unknown type.
                        let _ = priority_tx.send(RelayServerMsg::ServerHello {
                            payload: ServerHelloPayload {
                                protocol: RELAY_PROTOCOL_VERSION,
                            },
                        });
                        let hello_sent = join_started.elapsed();

                        // Ensure the device row before polling pending batches;
                        // this is the potentially slow DB section, now after
                        // the handshake.
                        state.mailboxes.ensure_device(&room_id, &join_device_id);
                        let ensure_done = join_started.elapsed();

                        if is_first_mailbox_connection {
                            let pending = state
                                .mailboxes
                                .poll(&room_id, &join_device_id, Some(100));
                            let had_pending = !pending.is_empty();
                            // Always answer, even with an empty batch: the
                            // empty batch is the client's "in sync with the
                            // cloud archive" signal.
                            send_mailbox_batches(&tx, pending);
                            if had_pending {
                                info!(device_id = %join_device_id, "delivered pending mailbox batch");
                            }
                        }

                        // Presence and control signaling are only for control
                        // connections. Data transports join silently so a
                        // mailbox connection can never receive control frames.
                        if role.carries_control() {
                            // Tell the new control connection who is here.
                            let present = state.device_ids_in_room(&room_id);
                            let others: Vec<String> = present
                                .iter()
                                .filter(|id| *id != &join_device_id)
                                .cloned()
                                .collect();
                            let _ = tx.send(RelayServerMsg::Presence {
                                payload: PresencePayload {
                                    device_ids: others.clone(),
                                },
                            });
                            for other_id in &others {
                                let _ = tx.send(RelayServerMsg::PeerOnline {
                                    payload: PeerPayload {
                                        device_id: other_id.clone(),
                                    },
                                });
                            }

                            // Notify others only when the device's first
                            // control connection comes online.
                            if !had_control_connection {
                                state.broadcast_control(
                                    &room_id,
                                    Some(&join_device_id),
                                    RelayServerMsg::PeerOnline {
                                        payload: PeerPayload {
                                            device_id: join_device_id.clone(),
                                        },
                                    },
                                );
                            }
                        }

                        info!(
                            device_id = %join_device_id,
                            room = %room_id,
                            join_ms = join_started.elapsed().as_millis() as u64,
                            hello_ms = hello_sent.as_millis() as u64,
                            ensure_ms = ensure_done.as_millis() as u64,
                            "joined room"
                        );
                    }
                    RelayClientMsg::Signal { payload } => {
                        if matches!(joined_role, Some(ChannelRole::Data)) {
                            let _ = tx.send(RelayServerMsg::Error {
                                payload: ErrorPayload {
                                    code: "not_control_channel".to_string(),
                                    message: "signal requires a control connection".to_string(),
                                },
                            });
                            continue;
                        }
                        let Some(room) = joined_room.as_ref() else {
                            let _ = tx.send(RelayServerMsg::Error {
                                payload: ErrorPayload {
                                    code: "not_joined".to_string(),
                                    message: "send join before signaling".to_string(),
                                },
                            });
                            continue;
                        };
                        let delivered = state.send_to_control(
                            room,
                            &payload.to_device_id,
                            RelayServerMsg::Signal {
                                payload: RelaySignalPayload {
                                    from_device_id: device_id.clone(),
                                    to_device_id: payload.to_device_id.clone(),
                                    data: payload.data,
                                },
                            },
                        );
                        if !delivered {
                            info!(
                                from = %device_id,
                                to = %payload.to_device_id,
                                "signal dropped: target offline"
                            );
                        }
                    }
                    RelayClientMsg::Relay { payload } => {
                        if matches!(joined_role, Some(ChannelRole::Data)) {
                            let _ = tx.send(RelayServerMsg::Error {
                                payload: ErrorPayload {
                                    code: "not_control_channel".to_string(),
                                    message: "relay control messages require a control connection".to_string(),
                                },
                            });
                            continue;
                        }
                        let Some(room) = joined_room.as_ref() else {
                            let _ = tx.send(RelayServerMsg::Error {
                                payload: ErrorPayload {
                                    code: "not_joined".to_string(),
                                    message: "send join before relay".to_string(),
                                },
                            });
                            continue;
                        };
                        let relay_payload = serde_json::json!({
                            "from_device_id": device_id.clone(),
                            "to_device_id": payload.to_device_id.clone(),
                            "ciphertext": payload.ciphertext,
                            "ttl_seconds": payload.ttl_seconds,
                        });
                        let delivered = state.send_to_control(
                            room,
                            &payload.to_device_id,
                            RelayServerMsg::Relay {
                                payload: relay_payload,
                            },
                        );
                        if !delivered {
                            info!(
                                from = %device_id,
                                to = %payload.to_device_id,
                                "relay dropped: target offline"
                            );
                        }
                    }
                    RelayClientMsg::MailboxDeposit { payload } => {
                        if matches!(joined_role, Some(ChannelRole::Control)) {
                            let _ = tx.send(RelayServerMsg::Error {
                                payload: ErrorPayload {
                                    code: "not_data_channel".to_string(),
                                    message: "mailbox operations require a data connection".to_string(),
                                },
                            });
                            continue;
                        }
                        let MailboxDepositPayload {
                            to_device_id,
                            ciphertext,
                            nonce,
                            ttl_seconds,
                            message_id,
                            dedup_key,
                            slot,
                            object_refs,
                        } = payload;
                        let ack_id = message_id.clone().unwrap_or_default();
                        let Some(room) = joined_room.as_ref() else {
                            let _ = priority_tx.send(RelayServerMsg::MailboxDepositAck {
                                payload: MailboxDepositAckPayload {
                                    id: ack_id,
                                    ok: false,
                                    error: Some("send join before mailbox deposit".to_string()),
                                },
                            });
                            continue;
                        };
                        if let Some(account) = state.e2ee.account(room) {
                            let blocked = if state.e2ee.active_rotation(room).is_some() {
                                Some("rotation in progress")
                            } else if state.e2ee.sealed_preflight(room).is_some() {
                                Some("rotation preflight is sealed")
                            } else if account.state == "active"
                                && state
                                    .e2ee
                                    .device_wrap(room, account.key_version, &device_id)
                                    .is_none()
                            {
                                Some("e2ee device is not approved for the active key")
                            } else {
                                None
                            };
                            if let Some(message) = blocked {
                                let _ = priority_tx.send(RelayServerMsg::MailboxDepositAck {
                                    payload: MailboxDepositAckPayload {
                                        id: ack_id,
                                        ok: false,
                                        error: Some(message.to_string()),
                                    },
                                });
                                continue;
                            }
                        }
                        let (quota_total, _) = state.effective_quota(room);
                        let e2ee_used = state.e2ee.object_used_bytes(room) as i64
                            + state.e2ee.manifest_used_bytes(room) as i64;
                        let quota_bytes = (quota_total - e2ee_used).max(0);
                        match state.mailboxes.deposit_with_object_refs(
                            room,
                            &device_id,
                            &to_device_id,
                            ciphertext,
                            nonce,
                            ttl_seconds,
                            message_id,
                            quota_bytes,
                            dedup_key,
                            slot,
                            object_refs,
                        ) {
                            Ok(id) => {
                                info!(
                                    from = %device_id,
                                    to = %to_device_id,
                                    message_id = %id,
                                    "mailbox deposit accepted (durable)"
                                );
                                let _ = priority_tx.send(RelayServerMsg::MailboxDepositAck {
                                    payload: MailboxDepositAckPayload {
                                        id,
                                        ok: true,
                                        error: None,
                                    },
                                });
                            }
                            Err(e) => {
                                if e == "quota_exceeded" {
                                    let usage_bytes = state.mailboxes.usage_bytes(room);
                                    warn!(
                                        from = %device_id,
                                        room = %room,
                                        usage_bytes,
                                        quota_bytes,
                                        "mailbox deposit rejected: quota exceeded"
                                    );
                                } else {
                                    warn!(from = %device_id, to = %to_device_id, error = %e, "mailbox deposit rejected");
                                }
                                let _ = priority_tx.send(RelayServerMsg::MailboxDepositAck {
                                    payload: MailboxDepositAckPayload {
                                        id: ack_id,
                                        ok: false,
                                        error: Some(e),
                                    },
                                });
                            }
                        }
                    }
                    RelayClientMsg::MailboxDepositStatus { payload } => {
                        if matches!(joined_role, Some(ChannelRole::Control)) {
                            let _ = tx.send(RelayServerMsg::Error {
                                payload: ErrorPayload {
                                    code: "not_data_channel".to_string(),
                                    message: "mailbox operations require a data connection".to_string(),
                                },
                            });
                            continue;
                        }
                        let Some(room) = joined_room.as_ref() else {
                            let _ = priority_tx.send(RelayServerMsg::MailboxDepositStatus {
                                payload: MailboxDepositStatusPayload {
                                    message_id: payload.message_id,
                                    stored: None,
                                    error: Some("send join before mailbox deposit status".to_string()),
                                },
                            });
                            continue;
                        };
                        let stored = state.mailboxes.contains_message(room, &payload.message_id);
                        let _ = priority_tx.send(RelayServerMsg::MailboxDepositStatus {
                            payload: MailboxDepositStatusPayload {
                                message_id: payload.message_id,
                                stored: Some(stored),
                                error: None,
                            },
                        });
                    }
                    RelayClientMsg::MailboxPoll { payload } => {
                        if matches!(joined_role, Some(ChannelRole::Control)) {
                            let _ = tx.send(RelayServerMsg::Error {
                                payload: ErrorPayload {
                                    code: "not_data_channel".to_string(),
                                    message: "mailbox operations require a data connection".to_string(),
                                },
                            });
                            continue;
                        }
                        let Some(room) = joined_room.as_ref() else {
                            let _ = tx.send(RelayServerMsg::Error {
                                payload: ErrorPayload {
                                    code: "not_joined".to_string(),
                                    message: "send join before mailbox poll".to_string(),
                                },
                            });
                            continue;
                        };
                        let pending = state.mailboxes.poll(room, &device_id, payload.max_count);
                        send_mailbox_batches(&tx, pending);
                    }
                    RelayClientMsg::MailboxAck { payload } => {
                        if matches!(joined_role, Some(ChannelRole::Control)) {
                            let _ = tx.send(RelayServerMsg::Error {
                                payload: ErrorPayload {
                                    code: "not_data_channel".to_string(),
                                    message: "mailbox operations require a data connection".to_string(),
                                },
                            });
                            continue;
                        }
                        let Some(room) = joined_room.as_ref() else {
                            continue;
                        };
                        state.mailboxes.ack(room, &device_id, &payload.message_ids);
                    }
                    RelayClientMsg::Pong => {
                        // Heartbeat reply; nothing to do — any received message
                        // already refreshes the receive timeout.
                    }
                }
            }
            Ok(Some(Ok(Message::Close(_)))) => {
                // The peer is closing the connection gracefully. Break out
                // immediately and clean up presence — continuing here would
                // leave the device marked online until the heartbeat timeout
                // (or forever if the peer's socket lingers).
                break;
            }
            Ok(Some(Ok(_))) => continue,
            Ok(Some(Err(e))) => {
                warn!(error = %e, "websocket error");
                break;
            }
            Ok(None) => break,
            Err(_) => {
                warn!(device_id = %device_id, "heartbeat timeout");
                break;
            }
        }
    };

    // Cleanup on disconnect. CRITICAL ORDERING: leave the room FIRST so the
    // DeviceConn's tx sender is dropped — `forward_task` awaits `rx.recv()`,
    // which only returns None once its sender is gone. Awaiting forward_task
    // before leave() deadlocks: the device stays in the room (marked online
    // forever, "left room" never logged) even though its socket is closed.
    if let Some(room) = joined_room {
        let was_control = joined_role.map(|r| r.carries_control()).unwrap_or(false);
        state.leave(&room, &device_id, conn_seq);
        if was_control && !state.has_control_connection(&room, &device_id) {
            state.broadcast_control(
                &room,
                None,
                RelayServerMsg::PeerOffline {
                    payload: PeerPayload {
                        device_id: device_id.clone(),
                    },
                },
            );
        }
        if was_control {
            let ids = state.device_ids_in_room(&room);
            state.broadcast_control(
                &room,
                None,
                RelayServerMsg::Presence {
                    payload: PresencePayload { device_ids: ids },
                },
            );
        }
        info!(device_id = %device_id, room = %room, "left room");
    }

    heartbeat_task.abort();
    let _ = forward_task.await;

    let _ = result;
}

// ── Remote channel lease API ───────────────────────────────────────────────
//
// Authoritative single-writer leases for remote IM pollers. The relay owns
// the CAS; clients never race on a CRDT row. The manifest is opaque to the
// relay (a hash of the remote tables/cursor) and lets a standby verify it has
// applied the owner's state before taking over.

#[derive(Deserialize)]
struct LeaseAcquireRequest {
    channel: String,
    #[serde(default)]
    cursor: Option<String>,
    #[serde(default)]
    manifest: Option<String>,
    #[serde(default)]
    ttl_seconds: Option<u64>,
}

#[derive(Deserialize)]
struct LeaseRenewRequest {
    channel: String,
    epoch: u64,
    #[serde(default)]
    cursor: Option<String>,
    #[serde(default)]
    manifest: Option<String>,
    #[serde(default)]
    ttl_seconds: Option<u64>,
}

#[derive(Deserialize)]
struct LeaseReleaseRequest {
    channel: String,
}

#[derive(Deserialize)]
struct LeaseQuery {
    channel: String,
}

#[derive(Serialize)]
struct LeaseResponse {
    granted: bool,
    lease: Option<db::RemoteLease>,
}

fn lease_ttl(req: Option<u64>) -> u64 {
    req.unwrap_or(90).clamp(30, 600)
}

fn device_name(state: &AppState, claims: &auth::Claims) -> String {
    state
        .db
        .get_device(&claims.device_id)
        .map(|d| d.name)
        .unwrap_or_default()
}

async fn api_remote_lease_acquire(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Json(req): Json<LeaseAcquireRequest>,
) -> Result<axum::Json<LeaseResponse>, (StatusCode, String)> {
    let claims = bearer_claims(&state, &headers)?;
    let lease = state.db.acquire_remote_lease(
        &claims.sub,
        &req.channel,
        &claims.device_id,
        &device_name(&state, &claims),
        req.cursor.as_deref().unwrap_or(""),
        req.manifest.as_deref().unwrap_or(""),
        lease_ttl(req.ttl_seconds),
    );
    Ok(axum::Json(LeaseResponse {
        granted: lease.is_some(),
        lease,
    }))
}

async fn api_remote_lease_renew(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Json(req): Json<LeaseRenewRequest>,
) -> Result<axum::Json<LeaseResponse>, (StatusCode, String)> {
    let claims = bearer_claims(&state, &headers)?;
    let lease = state.db.renew_remote_lease(
        &claims.sub,
        &req.channel,
        &claims.device_id,
        req.epoch,
        req.cursor.as_deref().unwrap_or(""),
        req.manifest.as_deref().unwrap_or(""),
        lease_ttl(req.ttl_seconds),
    );
    Ok(axum::Json(LeaseResponse {
        granted: lease.is_some(),
        lease,
    }))
}

async fn api_remote_lease_release(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Json(req): Json<LeaseReleaseRequest>,
) -> Result<axum::Json<serde_json::Value>, (StatusCode, String)> {
    let claims = bearer_claims(&state, &headers)?;
    state
        .db
        .release_remote_lease(&claims.sub, &req.channel, &claims.device_id);
    Ok(axum::Json(serde_json::json!({ "ok": true })))
}

async fn api_remote_lease_get(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Query(q): Query<LeaseQuery>,
) -> Result<axum::Json<LeaseResponse>, (StatusCode, String)> {
    let claims = bearer_claims(&state, &headers)?;
    let lease = state.db.get_remote_lease(&claims.sub, &q.channel);
    Ok(axum::Json(LeaseResponse {
        granted: lease
            .as_ref()
            .map(|l| l.owner_device_id == claims.device_id)
            .unwrap_or(false),
        lease,
    }))
}

// ── Application builder (also used by tests) ───────────────────────────────

fn app(state: Arc<AppState>) -> Router {
    use axum::routing::{patch, post, put};
    Router::new()
        .route("/v1/signaling", get(signaling_handler))
        .route("/healthz", get(|| async { "ok" }))
        .route("/api/register", post(api_register))
        .route("/api/auth/code", post(api_auth_code))
        .route("/api/login", post(api_login))
        .route("/api/refresh", post(api_refresh))
        .route("/api/devices", get(api_list_devices))
        .route("/api/devices/:id", patch(api_rename_device).delete(api_remove_device))
        .route("/api/e2ee/status", get(api_e2ee_status))
        .route("/api/e2ee/bootstrap", post(api_e2ee_bootstrap))
        .route("/api/e2ee/activate", post(api_e2ee_activate))
        .route("/api/e2ee/key-bundle", get(api_e2ee_key_bundle))
        .route(
            "/api/e2ee/recovery-wrap",
            get(api_e2ee_recovery_wrap).put(api_e2ee_replace_recovery_wrap),
        )
        .route("/api/e2ee/devices", get(api_e2ee_devices))
        .route("/api/e2ee/enroll/begin", post(api_e2ee_enroll_begin))
        .route("/api/e2ee/recover", post(api_e2ee_recover))
        .route("/api/e2ee/enroll/pending", get(api_e2ee_enroll_pending))
        .route("/api/e2ee/enroll/:id/status", get(api_e2ee_enroll_status))
        .route("/api/e2ee/enroll/:id/approve", post(api_e2ee_enroll_approve))
        .route("/api/e2ee/enroll/:id/reject", post(api_e2ee_enroll_reject))
        .route(
            "/api/e2ee/objects/:id",
            get(api_e2ee_object_get).put(api_e2ee_object_put),
        )
        .route("/api/e2ee/manifests", post(api_e2ee_manifest_save))
        .route("/api/e2ee/manifests/latest", get(api_e2ee_latest_manifest))
        .route("/api/e2ee/manifests/:id", get(api_e2ee_manifest_get))
        .route("/api/e2ee/roster", get(api_e2ee_roster_get).put(api_e2ee_roster_save))
        .route(
            "/api/e2ee/rotation/preflight",
            get(api_e2ee_preflight_active).post(api_e2ee_preflight_begin),
        )
        .route("/api/e2ee/rotation/preflight/:id", get(api_e2ee_preflight_get))
        .route(
            "/api/e2ee/rotation/preflight/:id/ready",
            post(api_e2ee_preflight_ready),
        )
        .route(
            "/api/e2ee/rotation/preflight/:id/abort",
            post(api_e2ee_preflight_abort),
        )
        .route("/api/e2ee/rotation/begin", post(api_e2ee_rotation_begin))
        .route("/api/e2ee/rotation/status", get(api_e2ee_rotation_status))
        .route("/api/e2ee/rotation/commit", post(api_e2ee_rotation_commit))
        .route("/api/e2ee/rotation/abort", post(api_e2ee_rotation_abort))
        .route("/api/remote/lease", get(api_remote_lease_get))
        .route("/api/remote/lease/acquire", post(api_remote_lease_acquire))
        .route("/api/remote/lease/renew", post(api_remote_lease_renew))
        .route("/api/remote/lease/release", post(api_remote_lease_release))
        .route("/api/plans", get(api_plans))
        .route("/api/storage", get(api_storage))
        .route(
            "/api/storage/orders",
            post(api_create_storage_order).get(api_list_my_storage_orders),
        )
        .route("/api/storage/orders/:id/status", get(api_storage_order_status))
        .route("/pay/:order_id", get(pay_page))
        .route("/api/pay/alipay/notify", post(api_alipay_notify))
        .route("/api/admin/users", get(api_admin_list_users))
        .route("/api/admin/e2ee/rollout", get(api_admin_e2ee_rollout))
        .route("/api/admin/e2ee/gc", post(api_admin_e2ee_gc))
        .route(
            "/api/admin/e2ee/objects/migrate",
            post(api_admin_e2ee_migrate_objects),
        )
        .route("/api/admin/users/:id/quota", put(api_admin_set_quota))
        .route("/api/admin/orders", get(api_admin_list_orders))
        .route("/api/admin/orders/:id/confirm", post(api_admin_confirm_order))
        .route("/api/admin/orders/:id/reject", post(api_admin_reject_order))
        // Manifests include an object-id reference for every 1 MiB encrypted
        // chunk. A full 200 GiB account therefore needs a request body in the
        // tens of MiB; 8 MiB would cap the catalog well below the sold quota.
        .layer(DefaultBodyLimit::max(64 * 1024 * 1024))
        .with_state(state)
}

// ── Account HTTP API ───────────────────────────────────────────────────────

#[derive(Deserialize)]
struct RegisterRequest {
    email: String,
    password: String,
    /// 邮箱验证码（配置了 SMTP 时必填）。见 /api/register/code。
    #[serde(default)]
    code: Option<String>,
}

#[derive(serde::Deserialize)]
struct AuthCodeRequest {
    email: String,
}

/// POST /api/auth/code — 向邮箱发送验证码。登录与注册共用一个入口：登录时
/// 持有效验证码而邮箱尚未注册，即隐式建号。响应不透露邮箱是否已注册。
/// 幂等间隔 60s（同邮箱），每邮箱每日 20 条上限。
async fn api_auth_code(
    State(state): State<Arc<AppState>>,
    axum::Json(req): axum::Json<AuthCodeRequest>,
) -> Result<axum::Json<serde_json::Value>, (StatusCode, String)> {
    let Some(mailer) = &state.mailer else {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            "邮件服务未配置，请使用密码登录".to_string(),
        ));
    };
    let email = verify::normalize_email(&req.email);
    if !verify::is_valid_email(&email) {
        return Err((StatusCode::BAD_REQUEST, "邮箱格式不正确".to_string()));
    }
    let code = state
        .codes
        .issue(&email)
        .map_err(|e| (StatusCode::TOO_MANY_REQUESTS, e))?;
    mailer
        .send_code(&email, &code)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("验证码发送失败: {e}")))?;
    info!(email = %email, "auth code sent");
    Ok(axum::Json(serde_json::json!({ "ok": true })))
}

#[derive(Serialize)]
struct RegisterResponse {
    user_id: String,
}

async fn api_register(
    State(state): State<Arc<AppState>>,
    axum::Json(req): axum::Json<RegisterRequest>,
) -> Result<axum::Json<RegisterResponse>, (StatusCode, String)> {
    let email = verify::normalize_email(&req.email);
    if !verify::is_valid_email(&email) {
        return Err((StatusCode::BAD_REQUEST, "邮箱格式不正确".to_string()));
    }
    // 配置了 SMTP 时注册必须持验证码（证明邮箱真实）；未配置时保持旧流程，
    // 自建 relay 无邮件服务不致锁死注册。
    if state.mailer.is_some() {
        let code = req.code.as_deref().unwrap_or("").trim();
        if code.is_empty() {
            return Err((StatusCode::BAD_REQUEST, "请先获取邮箱验证码".to_string()));
        }
        state
            .codes
            .verify(&email, code)
            .map_err(|e| (StatusCode::FORBIDDEN, e))?;
    }
    let user_id = state
        .auth
        .register(&state.db, &email, &req.password)
        .map_err(|e| (StatusCode::CONFLICT, e.to_string()))?;
    info!(user_id = %user_id, "account registered");
    Ok(axum::Json(RegisterResponse { user_id }))
}

#[derive(Deserialize)]
struct LoginRequest {
    email: String,
    /// Legacy password path (old clients, self-hosted relays without SMTP).
    #[serde(default)]
    password: Option<String>,
    /// Email verification code — the passwordless credential. A valid code
    /// for a never-seen mailbox registers the account implicitly.
    #[serde(default)]
    code: Option<String>,
    device_id: String,
    device_name: String,
    /// Set by upgraded clients: this client line has retired the legacy
    /// server-key sync path, so even before the global cutover flag the relay
    /// must present the account as requiring E2EE and withhold sync_key.
    #[serde(default)]
    client_requires_e2ee: bool,
    /// Client build version; used by the operator's minimum-version gate.
    #[serde(default)]
    client_version: Option<String>,
    /// Set when the user confirmed the ownership-transfer prompt: the device
    /// currently belongs to another account and moves to this one.
    #[serde(default)]
    transfer_device: bool,
}

#[derive(Serialize)]
struct LoginResponse {
    access_token: String,
    refresh_token: String,
    user_id: String,
    /// Account-level sync key (base64), same for every device of the account.
    /// Omitted once an account has an E2EE key bundle: the relay must not hand
    /// out an account-wide decryption key for such accounts.
    #[serde(skip_serializing_if = "String::is_empty")]
    sync_key: String,
    /// "none" for legacy accounts, "pending" after the first E2EE bootstrap,
    /// "active" after the new encrypted data is committed.
    e2ee_state: String,
}

async fn api_login(
    State(state): State<Arc<AppState>>,
    axum::Json(req): axum::Json<LoginRequest>,
) -> Result<axum::Json<LoginResponse>, (StatusCode, String)> {
    let email = verify::normalize_email(&req.email);
    if !verify::is_valid_email(&email) {
        return Err((StatusCode::BAD_REQUEST, "邮箱格式不正确".to_string()));
    }
    let code = req.code.as_deref().map(str::trim).filter(|c| !c.is_empty());
    client_version_gate(&state, req.client_version.as_deref())?;

    let user_id = if let Some(code) = code {
        // Verification-code path. The code proves mailbox ownership — for a
        // never-seen mailbox it doubles as the registration proof.
        state
            .codes
            .verify(&email, code)
            .map_err(|e| (StatusCode::UNAUTHORIZED, e))?;
        match state.db.get_user_by_email(&email) {
            Some(u) => u.id,
            None => state
                .auth
                .register(&state.db, &email, "")
                .map_err(|e| (StatusCode::CONFLICT, e.to_string()))?,
        }
    } else {
        // Legacy password path. 404 (not 401) when the mailbox is unknown so
        // clients can offer registration instead of "wrong password".
        let password = req.password.as_deref().unwrap_or("");
        let user = state.db.get_user_by_email(&email).ok_or((
            StatusCode::NOT_FOUND,
            "账号不存在，请使用验证码登录".to_string(),
        ))?;
        state
            .auth
            .login(&state.db, &email, password)
            .map_err(|e| (StatusCode::UNAUTHORIZED, e.to_string()))?;
        // 旧格式（迭代 SHA-256）哈希在登录成功时透明迁移到 argon2id。
        if auth::is_legacy_hash(&user.password_hash) {
            if let Ok(fresh) = auth::hash_password(password) {
                let _ = state.db.set_user_password_hash(&user.id, &fresh);
            }
        }
        user.id
    };

    let device_id = req.device_id.trim();
    // Device ownership: a device registered under another account blocks
    // login until the user confirms the transfer (the client prompts with
    // the masked owner email and retries with transfer_device = true).
    if let Some(owner) = state.db.device_owner_email(device_id) {
        if !owner.eq_ignore_ascii_case(&email) {
            if !req.transfer_device {
                return Err((
                    StatusCode::CONFLICT,
                    format!("device_conflict:{}", verify::mask_email(&owner)),
                ));
            }
            state
                .db
                .transfer_device(&user_id, device_id, req.device_name.trim())
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        }
    }
    state
        .db
        .register_device(&user_id, device_id, req.device_name.trim())
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    if let Some(version) = req.client_version.as_deref() {
        let _ = state.db.set_device_client_version(device_id, version);
    } else {
        // A login from a pre-version client clears any older version record,
        // so a later min-version rollout cannot accidentally treat it as a
        // current client.
        let _ = state.db.clear_device_client_version(device_id);
    }
    let token = state
        .auth
        .issue_device_token(&user_id, device_id)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let refresh_token = state.auth.issue_refresh_token();
    let _ = state
        .db
        .set_device_refresh_token(device_id, &refresh_token);
    let e2ee_account = state.e2ee.account(&user_id);
    let force_e2ee = state.require_e2ee || req.client_requires_e2ee;
    let sync_key = if e2ee_account.is_some() || force_e2ee {
        // E2EE accounts never receive the server-held legacy key. The key may
        // still exist during the migration window; it is never handed to a
        // client and is removed when the account is activated. In cutover
        // mode even accounts without an E2EE bundle get no legacy key.
        String::new()
    } else {
        state
            .auth
            .sync_key(&state.db, &user_id)
            .unwrap_or_default()
    };
    let e2ee_state = e2ee_account
        .map(|a| a.state)
        .unwrap_or_else(|| {
            if force_e2ee {
                "required".to_string()
            } else {
                "none".to_string()
            }
        });
    info!(user_id = %user_id, device_id = %device_id, e2ee_state = %e2ee_state, "device logged in");
    Ok(axum::Json(LoginResponse {
        access_token: token,
        refresh_token,
        user_id,
        sync_key,
        e2ee_state,
    }))
}

#[derive(Deserialize)]
struct RefreshRequest {
    refresh_token: String,
}

#[derive(Serialize)]
struct RefreshResponse {
    access_token: String,
    refresh_token: String,
    user_id: String,
}

async fn api_refresh(
    State(state): State<Arc<AppState>>,
    axum::Json(req): axum::Json<RefreshRequest>,
) -> Result<axum::Json<RefreshResponse>, (StatusCode, String)> {
    let device = state
        .auth
        .validate_refresh_token(&state.db, &req.refresh_token)
        .ok_or((StatusCode::UNAUTHORIZED, "invalid refresh token".to_string()))?;
    if device.revoked_at.is_some() {
        return Err((StatusCode::UNAUTHORIZED, "device revoked".to_string()));
    }
    let token = state
        .auth
        .issue_device_token(&device.user_id, &device.id)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    // Rotate the refresh token on every use.
    let new_refresh_token = state.auth.issue_refresh_token();
    let _ = state
        .db
        .set_device_refresh_token(&device.id, &new_refresh_token);
    Ok(axum::Json(RefreshResponse {
        access_token: token,
        refresh_token: new_refresh_token,
        user_id: device.user_id,
    }))
}

fn bearer_claims(
    state: &AppState,
    headers: &axum::http::HeaderMap,
) -> Result<auth::Claims, (StatusCode, String)> {
    let header = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .ok_or((StatusCode::UNAUTHORIZED, "missing authorization".to_string()))?;
    let token = header.strip_prefix("Bearer ").unwrap_or(header);
    let claims = state
        .auth
        .validate(token)
        .map_err(|e| (StatusCode::UNAUTHORIZED, format!("invalid token: {e}")))?;
    // Same device gate as the websocket connect path: with long-lived tokens
    // the device row is the only access control, so it must apply to every
    // authenticated endpoint, not just the socket.
    match state.db.get_device(&claims.device_id) {
        Some(d) if d.revoked_at.is_none() => {
            client_version_gate(state, d.client_version.as_deref())?;
            Ok(claims)
        }
        Some(_) => Err((StatusCode::UNAUTHORIZED, "device revoked".to_string())),
        None => Err((StatusCode::UNAUTHORIZED, "unknown device".to_string())),
    }
}

// ── E2EE key management API ────────────────────────────────────────────────

#[derive(Deserialize)]
struct E2eeReplaceRecoveryRequest {
    recovery_wrap: e2ee::RecoveryKeyWrap,
}

#[derive(Serialize)]
struct E2eeStatusResponse {
    state: String,
    key_version: Option<u32>,
    fingerprint: Option<String>,
    has_device_wrap: bool,
}

#[derive(Deserialize)]
struct E2eeBootstrapRequest {
    key_version: u32,
    fingerprint: String,
    device_public_key: String,
    recovery_wrap: e2ee::RecoveryKeyWrap,
    device_wrap: e2ee::DeviceKeyWrap,
}

#[derive(Deserialize)]
struct E2eeActivateRequest {
    manifest_id: String,
}

#[derive(Serialize)]
struct E2eeBootstrapResponse {
    state: String,
    key_version: u32,
    fingerprint: String,
}

#[derive(Serialize)]
struct E2eeKeyBundleResponse {
    account: e2ee::AccountE2ee,
    recovery_wrap: e2ee::RecoveryKeyWrap,
    device_wrap: Option<e2ee::DeviceKeyWrap>,
    device_public_key: Option<String>,
    devices: Vec<e2ee::DeviceInfo>,
}

#[derive(Serialize)]
struct E2eeEnrollRequestResponse {
    id: String,
    device_id: String,
    device_public_key: String,
    nonce: String,
    status: String,
    created_at: u64,
    expires_at: u64,
    approved_by_device_id: Option<String>,
    approved_at: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    wrap: Option<e2ee::DeviceKeyWrap>,
}

impl From<e2ee::EnrollRequest> for E2eeEnrollRequestResponse {
    fn from(r: e2ee::EnrollRequest) -> Self {
        Self {
            id: r.id,
            device_id: r.device_id,
            device_public_key: r.device_public_key,
            nonce: r.nonce,
            status: r.status,
            created_at: r.created_at,
            expires_at: r.expires_at,
            approved_by_device_id: r.approved_by_device_id,
            approved_at: r.approved_at,
            wrap: r.wrap,
        }
    }
}

#[derive(Deserialize)]
struct E2eeEnrollBeginRequest {
    device_public_key: String,
}

#[derive(Deserialize)]
struct E2eeRecoverRequest {
    device_public_key: String,
    device_wrap: e2ee::DeviceKeyWrap,
}

#[derive(Deserialize)]
struct E2eeEnrollApproveRequest {
    device_wrap: e2ee::DeviceKeyWrap,
}

fn trusted_e2ee_device(
    state: &AppState,
    claims: &auth::Claims,
) -> Result<(e2ee::AccountE2ee, ()), (StatusCode, String)> {
    let account = state
        .e2ee
        .account(&claims.sub)
        .ok_or((StatusCode::NOT_FOUND, "e2ee is not initialized".to_string()))?;
    if state
        .e2ee
        .device_wrap(&claims.sub, account.key_version, &claims.device_id)
        .is_none()
    {
        return Err((
            StatusCode::FORBIDDEN,
            "this device is not approved for e2ee".to_string(),
        ));
    }
    Ok((account, ()))
}

fn rotation_staging_for_device(
    state: &AppState,
    user_id: &str,
    account_key_version: u32,
    device_id: &str,
    rotation_id: &str,
    key_version: u32,
) -> Result<e2ee::RotationSession, (StatusCode, String)> {
    let rotation = state
        .e2ee
        .rotation(user_id, rotation_id)
        .ok_or((StatusCode::NOT_FOUND, "rotation not found".to_string()))?;
    if rotation.initiator_device_id != device_id {
        return Err((
            StatusCode::FORBIDDEN,
            "rotation belongs to another device".to_string(),
        ));
    }
    if rotation.status != "staging" || rotation.expires_at <= unix_now() {
        return Err((StatusCode::CONFLICT, "rotation is not in staging".to_string()));
    }
    if rotation.from_key_version != account_key_version
        || rotation.to_key_version != key_version
    {
        return Err((
            StatusCode::CONFLICT,
            "rotation key version does not match".to_string(),
        ));
    }
    Ok(rotation)
}

#[derive(Deserialize)]
struct KeyVersionQuery {
    key_version: u32,
    /// Present only while uploading objects into a rotation's staging version.
    #[serde(default)]
    rotation_id: Option<String>,
}

#[derive(Deserialize)]
struct E2eeManifestSaveRequest {
    manifest_id: String,
    key_version: u32,
    ciphertext: String,
    objects: Vec<String>,
    #[serde(default)]
    rotation_id: Option<String>,
    /// Required for active-account blob-catalog revisions. The server rejects
    /// the save if another device published in the meantime.
    #[serde(default)]
    base_manifest_id: Option<String>,
}

#[derive(Deserialize)]
struct E2eeRotationBeginRequest {
    #[serde(default)]
    mode: Option<String>,
    fingerprint: String,
    #[serde(default)]
    device_public_key: Option<String>,
    recovery_wrap: e2ee::RecoveryKeyWrap,
    #[serde(default)]
    device_wrap: Option<e2ee::DeviceKeyWrap>,
    /// Required for all_devices mode: one new copy of the new root wrapped
    /// for every currently approved device. Each entry must carry the target
    /// device's roster/pinned public key; non-initiators are checked against
    /// their stored server key here as an extra consistency check.
    #[serde(default)]
    wraps: Option<Vec<E2eeRotationTargetRequest>>,
    /// Required for all_devices mode once the client-side flush/ready barrier
    /// is in use: must identify a sealed preflight created by this device.
    #[serde(default)]
    preflight_id: Option<String>,
}

#[derive(Deserialize)]
struct E2eeRotationTargetRequest {
    device_id: String,
    device_public_key: String,
    device_wrap: e2ee::DeviceKeyWrap,
}

#[derive(Serialize)]
struct E2eeRotationResponse {
    rotation_id: String,
    from_key_version: u32,
    to_key_version: u32,
    mode: String,
    status: String,
    manifest_id: Option<String>,
    expires_at: u64,
}

impl From<e2ee::RotationSession> for E2eeRotationResponse {
    fn from(session: e2ee::RotationSession) -> Self {
        Self {
            rotation_id: session.id,
            from_key_version: session.from_key_version,
            to_key_version: session.to_key_version,
            mode: session.mode,
            status: session.status,
            manifest_id: session.manifest_id,
            expires_at: session.expires_at,
        }
    }
}

#[derive(Deserialize)]
struct E2eeRotationIdRequest {
    rotation_id: String,
}

#[derive(Deserialize)]
struct E2eeRotationCommitRequest {
    rotation_id: String,
    manifest_id: String,
}

#[derive(Deserialize)]
struct E2eeRosterSaveRequest {
    key_version: u32,
    ciphertext: String,
}

async fn api_e2ee_object_put(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    axum::extract::Path(id): axum::extract::Path<String>,
    Query(q): Query<KeyVersionQuery>,
    body: Bytes,
) -> Result<axum::Json<serde_json::Value>, (StatusCode, String)> {
    let claims = bearer_claims(&state, &headers)?;
    let (account, _) = trusted_e2ee_device(&state, &claims)?;
    if let Some(rotation_id) = q.rotation_id.as_deref() {
        rotation_staging_for_device(
            &state,
            &claims.sub,
            account.key_version,
            &claims.device_id,
            rotation_id,
            q.key_version,
        )?;
    } else {
        if state.e2ee.active_rotation(&claims.sub).is_some() {
            return Err((
                StatusCode::CONFLICT,
                "rotation in progress; stage objects with rotation_id".to_string(),
            ));
        }
        if state.e2ee.sealed_preflight(&claims.sub).is_some() {
            return Err((
                StatusCode::CONFLICT,
                "rotation preflight is sealed; retry after it finishes".to_string(),
            ));
        }
        if q.key_version != account.key_version {
            return Err((StatusCode::CONFLICT, "key version does not match active key".to_string()));
        }
    }
    if body.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "empty object".to_string()));
    }
    e2ee::validate_object_id(&id).map_err(|e| (StatusCode::BAD_REQUEST, e))?;

    if let Some(existing) = state.e2ee.object_meta(&claims.sub, &id) {
        if existing.key_version != q.key_version || existing.size != body.len() as u64 {
            return Err((StatusCode::CONFLICT, "object already exists with different metadata".to_string()));
        }
        if !state.object_exists_by_meta(&claims.sub, &existing).await {
            state
                .object_put_for_meta(&claims.sub, &existing, &body)
                .await
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
        }
        return Ok(axum::Json(serde_json::json!({
            "object_id": id,
            "size": existing.size,
            "created": false
        })));
    }

    let (quota, _) = state.effective_quota(&claims.sub);
    let used = account_used_bytes(&state, &claims.sub) + body.len() as i64;
    if used > quota {
        return Err((StatusCode::PAYLOAD_TOO_LARGE, "storage quota exceeded".to_string()));
    }

    state
        .objects
        .put(&claims.sub, &id, &body)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
    let digest = {
        use sha2::Digest as _;
        hex::encode(sha2::Sha256::digest(&body))
    };
    match state.e2ee.record_object(
        &claims.sub,
        &id,
        q.key_version,
        body.len() as u64,
        state.objects.backend_name(),
        &digest,
    ) {
        Ok(_) => {}
        Err(e) => {
            let _ = state.objects.remove(&claims.sub, &id).await;
            return Err((StatusCode::CONFLICT, e));
        }
    }
    Ok(axum::Json(serde_json::json!({
        "object_id": id,
        "size": body.len(),
        "created": true
    })))
}

async fn api_e2ee_object_get(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Result<(axum::http::HeaderMap, Bytes), (StatusCode, String)> {
    let claims = bearer_claims(&state, &headers)?;
    let _ = trusted_e2ee_device(&state, &claims)?;
    e2ee::validate_object_id(&id).map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    let meta = state
        .e2ee
        .object_meta(&claims.sub, &id)
        .ok_or((StatusCode::NOT_FOUND, "object not found".to_string()))?;
    let bytes = state
        .object_get_by_meta(&claims.sub, &meta)
        .await
        .map_err(|_| (StatusCode::NOT_FOUND, "object data not found".to_string()))?;
    if bytes.len() as u64 != meta.size {
        return Err((StatusCode::INTERNAL_SERVER_ERROR, "stored object is truncated".to_string()));
    }
    if !meta.ciphertext_sha256.is_empty() {
        use sha2::Digest as _;
        let digest = hex::encode(sha2::Sha256::digest(&bytes));
        if digest != meta.ciphertext_sha256 {
            return Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                "stored object digest does not match metadata".to_string(),
            ));
        }
    }
    let mut out = axum::http::HeaderMap::new();
    out.insert(
        axum::http::header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("application/octet-stream"),
    );
    out.insert(
        "x-siku-key-version",
        axum::http::HeaderValue::from_str(&meta.key_version.to_string())
            .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "bad header".to_string()))?,
    );
    out.insert(
        "x-siku-object-backend",
        axum::http::HeaderValue::from_str(&meta.backend)
            .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "bad header".to_string()))?,
    );
    Ok((out, Bytes::from(bytes)))
}

async fn api_e2ee_manifest_save(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Json(req): Json<E2eeManifestSaveRequest>,
) -> Result<axum::Json<e2ee::ManifestRecord>, (StatusCode, String)> {
    let claims = bearer_claims(&state, &headers)?;
    let (account, _) = trusted_e2ee_device(&state, &claims)?;
    let staged = if let Some(rotation_id) = req.rotation_id.as_deref() {
        rotation_staging_for_device(
            &state,
            &claims.sub,
            account.key_version,
            &claims.device_id,
            rotation_id,
            req.key_version,
        )?;
        true
    } else {
        if state.e2ee.active_rotation(&claims.sub).is_some() {
            return Err((
                StatusCode::CONFLICT,
                "rotation in progress; save manifest with rotation_id".to_string(),
            ));
        }
        if state.e2ee.sealed_preflight(&claims.sub).is_some() {
            return Err((
                StatusCode::CONFLICT,
                "rotation preflight is sealed; retry after it finishes".to_string(),
            ));
        }
        if req.key_version != account.key_version {
            return Err((StatusCode::CONFLICT, "key version does not match active key".to_string()));
        }
        false
    };
    use base64::Engine as _;
    let cipher_bytes = base64::engine::general_purpose::STANDARD
        .decode(req.ciphertext.as_bytes())
        .map_err(|_| (StatusCode::BAD_REQUEST, "invalid manifest ciphertext".to_string()))?;
    if cipher_bytes.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "empty manifest".to_string()));
    }
    let record = if staged {
        state
            .e2ee
            .save_staged_manifest(
                &claims.sub,
                &req.manifest_id,
                req.key_version,
                &req.ciphertext,
                cipher_bytes.len() as u64,
                &req.objects,
            )
    } else if account.state == "active" {
        let base = req.base_manifest_id.as_deref().ok_or((
            StatusCode::BAD_REQUEST,
            "base_manifest_id is required for active manifest updates".to_string(),
        ))?;
        state.e2ee.save_manifest_cas(
            &claims.sub,
            &req.manifest_id,
            req.key_version,
            &req.ciphertext,
            cipher_bytes.len() as u64,
            &req.objects,
            base,
        )
    } else {
        state.e2ee.save_manifest(
            &claims.sub,
            &req.manifest_id,
            req.key_version,
            &req.ciphertext,
            cipher_bytes.len() as u64,
            &req.objects,
        )
    }
    .map_err(|e| (StatusCode::CONFLICT, e))?;
    Ok(axum::Json(record))
}

async fn api_e2ee_preflight_begin(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
) -> Result<axum::Json<e2ee::RotationPreflightView>, (StatusCode, String)> {
    let claims = bearer_claims(&state, &headers)?;
    let (_account, _) = trusted_e2ee_device(&state, &claims)?;
    if state.r2_require_online {
        for device in state.e2ee.devices(&claims.sub) {
            if !device.has_wrap || device.revoked {
                continue;
            }
            if !state.has_control_connection(&claims.sub, &device.device_id) {
                return Err((
                    StatusCode::CONFLICT,
                    format!("device {} must be online for rotation preflight", device.device_id),
                ));
            }
        }
    }
    let view = state
        .e2ee
        .begin_preflight(&claims.sub, &claims.device_id, E2EE_PREFLIGHT_TTL_SECS)
        .map_err(|e| (StatusCode::CONFLICT, e))?;
    Ok(axum::Json(view))
}

async fn api_e2ee_preflight_active(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
) -> Result<axum::Json<Option<e2ee::RotationPreflightView>>, (StatusCode, String)> {
    let claims = bearer_claims(&state, &headers)?;
    let _ = trusted_e2ee_device(&state, &claims)?;
    Ok(axum::Json(
        state.e2ee.active_preflight_view(&claims.sub, &claims.device_id),
    ))
}

async fn api_e2ee_preflight_get(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Result<axum::Json<Option<e2ee::RotationPreflightView>>, (StatusCode, String)> {
    let claims = bearer_claims(&state, &headers)?;
    let _ = trusted_e2ee_device(&state, &claims)?;
    let view = state.e2ee.preflight_view(&claims.sub, &id, &claims.device_id);
    let visible = view.as_ref().is_some_and(|preflight| {
        preflight.is_target || preflight.initiator_device_id == claims.device_id
    });
    Ok(axum::Json(if visible { view } else { None }))
}

async fn api_e2ee_preflight_ready(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Result<axum::Json<e2ee::RotationPreflightView>, (StatusCode, String)> {
    let claims = bearer_claims(&state, &headers)?;
    let _ = trusted_e2ee_device(&state, &claims)?;
    let view = state
        .e2ee
        .mark_preflight_ready(&claims.sub, &id, &claims.device_id)
        .map_err(|e| (StatusCode::CONFLICT, e))?;
    Ok(axum::Json(view))
}

async fn api_e2ee_preflight_abort(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Result<axum::Json<serde_json::Value>, (StatusCode, String)> {
    let claims = bearer_claims(&state, &headers)?;
    let _ = trusted_e2ee_device(&state, &claims)?;
    state
        .e2ee
        .abort_preflight(&claims.sub, &id, &claims.device_id)
        .map_err(|e| (StatusCode::CONFLICT, e))?;
    Ok(axum::Json(serde_json::json!({ "ok": true })))
}

async fn api_e2ee_rotation_begin(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Json(req): Json<E2eeRotationBeginRequest>,
) -> Result<axum::Json<E2eeRotationResponse>, (StatusCode, String)> {
    let claims = bearer_claims(&state, &headers)?;
    let (account, _) = trusted_e2ee_device(&state, &claims)?;
    if account.state != "active" {
        return Err((
            StatusCode::CONFLICT,
            "only active E2EE accounts can rotate".to_string(),
        ));
    }
    let mode = req
        .mode
        .unwrap_or_else(|| "current_device_only".to_string());
    if mode == "all_devices" {
        let Some(preflight_id) = req.preflight_id.as_deref() else {
            return Err((
                StatusCode::CONFLICT,
                "all-devices rotation requires a sealed preflight".to_string(),
            ));
        };
        let preflight = state
            .e2ee
            .preflight_view(&claims.sub, preflight_id, &claims.device_id)
            .ok_or((
                StatusCode::CONFLICT,
                "rotation preflight not found".to_string(),
            ))?;
        if preflight.status != "sealed" || preflight.initiator_device_id != claims.device_id {
            return Err((
                StatusCode::CONFLICT,
                "rotation preflight is not sealed by this device".to_string(),
            ));
        }
    }
    let mut targets: Vec<e2ee::RotationTarget> = req
        .wraps
        .unwrap_or_default()
        .into_iter()
        .map(|target| e2ee::RotationTarget {
            device_id: target.device_id,
            public_key: target.device_public_key,
            device_wrap: target.device_wrap,
        })
        .collect();
    if targets.is_empty() {
        if mode != "current_device_only" {
            return Err((
                StatusCode::BAD_REQUEST,
                "all-devices rotation requires target wraps".to_string(),
            ));
        }
        let device_public_key = req
            .device_public_key
            .ok_or((StatusCode::BAD_REQUEST, "missing device public key".to_string()))?;
        let device_wrap = req
            .device_wrap
            .ok_or((StatusCode::BAD_REQUEST, "missing device wrap".to_string()))?;
        targets.push(e2ee::RotationTarget {
            device_id: claims.device_id.clone(),
            public_key: device_public_key,
            device_wrap,
        });
    }
    if mode == "all_devices" && state.r2_require_online {
        for target in &targets {
            if !state.has_control_connection(&claims.sub, &target.device_id) {
                return Err((
                    StatusCode::CONFLICT,
                    format!("device {} must be online for all-devices rotation", target.device_id),
                ));
            }
        }
    }
    let session = state
        .e2ee
        .begin_rotation(
            &claims.sub,
            &claims.device_id,
            &mode,
            &req.fingerprint,
            &req.recovery_wrap,
            &targets,
            E2EE_ROTATION_TTL_SECS,
        )
        .map_err(|e| (StatusCode::CONFLICT, e))?;
    info!(
        user_id = %claims.sub,
        rotation_id = %session.id,
        from = session.from_key_version,
        to = session.to_key_version,
        "e2ee rotation staged"
    );
    Ok(axum::Json(session.into()))
}

async fn api_e2ee_rotation_status(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
) -> Result<axum::Json<Option<E2eeRotationResponse>>, (StatusCode, String)> {
    let claims = bearer_claims(&state, &headers)?;
    let _account = state
        .e2ee
        .account(&claims.sub)
        .ok_or((StatusCode::NOT_FOUND, "e2ee is not initialized".to_string()))?;
    let active = state
        .e2ee
        .active_rotation(&claims.sub)
        .filter(|rotation| rotation.initiator_device_id == claims.device_id)
        .map(E2eeRotationResponse::from);
    Ok(axum::Json(active))
}

async fn api_e2ee_rotation_commit(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Json(req): Json<E2eeRotationCommitRequest>,
) -> Result<axum::Json<E2eeBootstrapResponse>, (StatusCode, String)> {
    let claims = bearer_claims(&state, &headers)?;
    let _ = trusted_e2ee_device(&state, &claims)?;
    let account = state
        .e2ee
        .commit_rotation(&claims.sub, &req.rotation_id, &claims.device_id, &req.manifest_id)
        .map_err(|e| (StatusCode::CONFLICT, e))?;
    let purged = state.mailboxes.purge_room(&claims.sub).unwrap_or(0);
    info!(
        user_id = %claims.sub,
        rotation_id = %req.rotation_id,
        key_version = account.key_version,
        purged_messages = purged,
        "e2ee rotation committed"
    );
    Ok(axum::Json(E2eeBootstrapResponse {
        state: account.state,
        key_version: account.key_version,
        fingerprint: account.fingerprint,
    }))
}

async fn api_e2ee_rotation_abort(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Json(req): Json<E2eeRotationIdRequest>,
) -> Result<axum::Json<serde_json::Value>, (StatusCode, String)> {
    let claims = bearer_claims(&state, &headers)?;
    let _ = trusted_e2ee_device(&state, &claims)?;
    state
        .e2ee
        .abort_rotation(&claims.sub, &req.rotation_id, &claims.device_id)
        .map_err(|e| (StatusCode::CONFLICT, e))?;
    Ok(axum::Json(serde_json::json!({ "ok": true })))
}

async fn api_e2ee_roster_get(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
) -> Result<axum::Json<Option<e2ee::StoredRoster>>, (StatusCode, String)> {
    let claims = bearer_claims(&state, &headers)?;
    let _ = trusted_e2ee_device(&state, &claims)?;
    Ok(axum::Json(state.e2ee.roster(&claims.sub)))
}

async fn api_e2ee_roster_save(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Json(req): Json<E2eeRosterSaveRequest>,
) -> Result<axum::Json<e2ee::StoredRoster>, (StatusCode, String)> {
    let claims = bearer_claims(&state, &headers)?;
    let (account, _) = trusted_e2ee_device(&state, &claims)?;
    if req.key_version != account.key_version {
        return Err((
            StatusCode::CONFLICT,
            "roster key version does not match active key".to_string(),
        ));
    }
    let roster = state
        .e2ee
        .save_roster(&claims.sub, req.key_version, &req.ciphertext)
        .map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    Ok(axum::Json(roster))
}

async fn api_e2ee_latest_manifest(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
) -> Result<axum::Json<e2ee::ManifestRecord>, (StatusCode, String)> {
    let claims = bearer_claims(&state, &headers)?;
    let _ = trusted_e2ee_device(&state, &claims)?;
    let record = state
        .e2ee
        .latest_manifest(&claims.sub)
        .ok_or((StatusCode::NOT_FOUND, "manifest not found".to_string()))?;
    Ok(axum::Json(record))
}

async fn api_e2ee_manifest_get(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Result<axum::Json<e2ee::ManifestRecord>, (StatusCode, String)> {
    let claims = bearer_claims(&state, &headers)?;
    let _ = trusted_e2ee_device(&state, &claims)?;
    e2ee::validate_object_id(&id).map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    let record = state
        .e2ee
        .manifest(&claims.sub, &id)
        .ok_or((StatusCode::NOT_FOUND, "manifest not found".to_string()))?;
    Ok(axum::Json(record))
}

async fn api_e2ee_activate(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Json(req): Json<E2eeActivateRequest>,
) -> Result<axum::Json<serde_json::Value>, (StatusCode, String)> {
    let claims = bearer_claims(&state, &headers)?;
    let (account, _) = trusted_e2ee_device(&state, &claims)?;
    if account.state != "pending" {
        return Err((StatusCode::CONFLICT, "e2ee account is not pending".to_string()));
    }
    e2ee::validate_object_id(&req.manifest_id)
        .map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    let manifest = state
        .e2ee
        .manifest(&claims.sub, &req.manifest_id)
        .ok_or((StatusCode::NOT_FOUND, "E2EE manifest not found".to_string()))?;
    if manifest.key_version != account.key_version {
        return Err((StatusCode::CONFLICT, "manifest key version does not match".to_string()));
    }

    // From here on the legacy relay key must never be used again. Clear the
    // server-held key, purge the legacy mailbox, then mark the account active.
    // The new encrypted objects/manifest have already been verified above.
    state
        .db
        .clear_user_sync_key(&claims.sub)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let purged = state
        .mailboxes
        .purge_room(&claims.sub)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
    state
        .e2ee
        .activate(&claims.sub)
        .map_err(|e| (StatusCode::CONFLICT, e))?;
    info!(
        user_id = %claims.sub,
        purged_mailbox_messages = purged,
        "e2ee account activated; legacy relay key and mailbox purged"
    );
    Ok(axum::Json(serde_json::json!({
        "state": "active",
        "purged_mailbox_messages": purged
    })))
}

async fn api_e2ee_recover(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Json(req): Json<E2eeRecoverRequest>,
) -> Result<axum::Json<serde_json::Value>, (StatusCode, String)> {
    let claims = bearer_claims(&state, &headers)?;
    state
        .e2ee
        .recover_device(
            &claims.sub,
            &claims.device_id,
            &req.device_public_key,
            &req.device_wrap,
        )
        .map_err(|e| (StatusCode::CONFLICT, e))?;
    info!(user_id = %claims.sub, device_id = %claims.device_id, "e2ee device installed via recovery");
    Ok(axum::Json(serde_json::json!({ "ok": true })))
}

async fn api_e2ee_status(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
) -> Result<axum::Json<E2eeStatusResponse>, (StatusCode, String)> {
    let claims = bearer_claims(&state, &headers)?;
    let account = state.e2ee.account(&claims.sub);
    let has_device_wrap = account.as_ref().is_some_and(|a| {
        state
            .e2ee
            .device_wrap(&claims.sub, a.key_version, &claims.device_id)
            .is_some()
    });
    Ok(axum::Json(E2eeStatusResponse {
        state: account
            .as_ref()
            .map(|a| a.state.clone())
            .unwrap_or_else(|| {
                if state.require_e2ee {
                    "required".to_string()
                } else {
                    "none".to_string()
                }
            }),
        key_version: account.as_ref().map(|a| a.key_version),
        fingerprint: account.as_ref().map(|a| a.fingerprint.clone()),
        has_device_wrap,
    }))
}

async fn api_e2ee_bootstrap(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Json(req): Json<E2eeBootstrapRequest>,
) -> Result<axum::Json<E2eeBootstrapResponse>, (StatusCode, String)> {
    let claims = bearer_claims(&state, &headers)?;
    let account = state
        .e2ee
        .bootstrap(
            &claims.sub,
            &claims.device_id,
            &req.device_public_key,
            req.key_version,
            &req.fingerprint,
            &req.recovery_wrap,
            &req.device_wrap,
        )
        .map_err(|e| {
            let status = if e.contains("already initialized") {
                StatusCode::CONFLICT
            } else {
                StatusCode::BAD_REQUEST
            };
            (status, e)
        })?;
    // The server-held legacy key is no longer usable once a client-generated
    // root key is installed. Remove it immediately (the mailbox ciphertext is
    // purged on activation, after the new encrypted snapshot is confirmed).
    let _ = state.db.clear_user_sync_key(&claims.sub);
    info!(
        user_id = %claims.sub,
        device_id = %claims.device_id,
        key_version = account.key_version,
        "e2ee bootstrap stored"
    );
    Ok(axum::Json(E2eeBootstrapResponse {
        state: account.state,
        key_version: account.key_version,
        fingerprint: account.fingerprint,
    }))
}

async fn api_e2ee_key_bundle(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
) -> Result<axum::Json<E2eeKeyBundleResponse>, (StatusCode, String)> {
    let claims = bearer_claims(&state, &headers)?;
    let account = state
        .e2ee
        .account(&claims.sub)
        .ok_or((StatusCode::NOT_FOUND, "e2ee is not initialized".to_string()))?;
    let recovery_wrap = state
        .e2ee
        .recovery_wrap(&claims.sub, account.key_version)
        .ok_or((StatusCode::INTERNAL_SERVER_ERROR, "recovery wrap missing".to_string()))?
        .wrap;
    let device_wrap = state
        .e2ee
        .device_wrap(&claims.sub, account.key_version, &claims.device_id)
        .map(|w| w.wrap);
    let device_public_key = state
        .e2ee
        .device_public_key(&claims.sub, &claims.device_id);
    let devices = state.e2ee.devices(&claims.sub);
    Ok(axum::Json(E2eeKeyBundleResponse {
        account,
        recovery_wrap,
        device_wrap,
        device_public_key,
        devices,
    }))
}

async fn api_e2ee_recovery_wrap(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
) -> Result<axum::Json<e2ee::RecoveryKeyWrap>, (StatusCode, String)> {
    let claims = bearer_claims(&state, &headers)?;
    let account = state
        .e2ee
        .account(&claims.sub)
        .ok_or((StatusCode::NOT_FOUND, "e2ee is not initialized".to_string()))?;
    let wrap = state
        .e2ee
        .recovery_wrap(&claims.sub, account.key_version)
        .ok_or((StatusCode::NOT_FOUND, "recovery wrap not found".to_string()))?
        .wrap;
    Ok(axum::Json(wrap))
}

async fn api_e2ee_replace_recovery_wrap(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Json(req): Json<E2eeReplaceRecoveryRequest>,
) -> Result<axum::Json<serde_json::Value>, (StatusCode, String)> {
    let claims = bearer_claims(&state, &headers)?;
    let (account, _) = trusted_e2ee_device(&state, &claims)?;
    state
        .e2ee
        .replace_recovery_wrap(&claims.sub, account.key_version, &req.recovery_wrap)
        .map_err(|e| (StatusCode::CONFLICT, e))?;
    info!(user_id = %claims.sub, "e2ee recovery wrap rotated");
    Ok(axum::Json(serde_json::json!({ "ok": true })))
}

async fn api_e2ee_devices(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
) -> Result<axum::Json<Vec<serde_json::Value>>, (StatusCode, String)> {
    let claims = bearer_claims(&state, &headers)?;
    let _ = trusted_e2ee_device(&state, &claims)?;
    let devices = state
        .e2ee
        .devices(&claims.sub)
        .into_iter()
        .map(|d| {
            serde_json::json!({
                "device_id": d.device_id,
                "public_key": d.public_key,
                "has_wrap": d.has_wrap,
                "revoked": d.revoked,
            })
        })
        .collect();
    Ok(axum::Json(devices))
}

async fn api_e2ee_enroll_begin(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Json(req): Json<E2eeEnrollBeginRequest>,
) -> Result<axum::Json<E2eeEnrollRequestResponse>, (StatusCode, String)> {
    let claims = bearer_claims(&state, &headers)?;
    let account = state
        .e2ee
        .account(&claims.sub)
        .ok_or((StatusCode::NOT_FOUND, "e2ee is not initialized".to_string()))?;
    let req = state
        .e2ee
        .begin_enroll(
            &claims.sub,
            &claims.device_id,
            &req.device_public_key,
            &account,
            10 * 60,
        )
        .map_err(|e| (StatusCode::CONFLICT, e))?;
    Ok(axum::Json(req.into()))
}

async fn api_e2ee_enroll_pending(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
) -> Result<axum::Json<Vec<E2eeEnrollRequestResponse>>, (StatusCode, String)> {
    let claims = bearer_claims(&state, &headers)?;
    let _ = trusted_e2ee_device(&state, &claims)?;
    let reqs = state
        .e2ee
        .pending_enrollments(&claims.sub)
        .into_iter()
        .map(Into::into)
        .collect();
    Ok(axum::Json(reqs))
}

async fn api_e2ee_enroll_status(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Result<axum::Json<E2eeEnrollRequestResponse>, (StatusCode, String)> {
    let claims = bearer_claims(&state, &headers)?;
    let req = state
        .e2ee
        .enroll_status(&claims.sub, &id)
        .ok_or((StatusCode::NOT_FOUND, "enrollment request not found".to_string()))?;
    Ok(axum::Json(req.into()))
}

async fn api_e2ee_enroll_approve(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    axum::extract::Path(id): axum::extract::Path<String>,
    Json(req): Json<E2eeEnrollApproveRequest>,
) -> Result<axum::Json<serde_json::Value>, (StatusCode, String)> {
    let claims = bearer_claims(&state, &headers)?;
    let _ = trusted_e2ee_device(&state, &claims)?;
    state
        .e2ee
        .approve_enroll(&claims.sub, &id, &claims.device_id, &req.device_wrap)
        .map_err(|e| (StatusCode::CONFLICT, e))?;
    Ok(axum::Json(serde_json::json!({ "ok": true, "status": "approved" })))
}

async fn api_e2ee_enroll_reject(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Result<axum::Json<serde_json::Value>, (StatusCode, String)> {
    let claims = bearer_claims(&state, &headers)?;
    let _ = trusted_e2ee_device(&state, &claims)?;
    state
        .e2ee
        .reject_enroll(&claims.sub, &id)
        .map_err(|e| (StatusCode::CONFLICT, e))?;
    Ok(axum::Json(serde_json::json!({ "ok": true, "status": "rejected" })))
}

#[derive(Serialize)]
struct DeviceRow {
    device_id: String,
    name: String,
    online: bool,
    last_seen_at: Option<String>,
    /// E2EE enrollment state when the account has one. `Some(false)` means
    /// the device can log in but does not hold a device key (cannot decrypt).
    e2ee_has_wrap: Option<bool>,
    e2ee_revoked: Option<bool>,
}

async fn api_list_devices(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
) -> Result<axum::Json<Vec<DeviceRow>>, (StatusCode, String)> {
    let claims = bearer_claims(&state, &headers)?;
    let e2ee_devices: HashMap<String, e2ee::DeviceInfo> = state
        .e2ee
        .devices(&claims.sub)
        .into_iter()
        .map(|device| (device.device_id.clone(), device))
        .collect();
    let devices = state.db.list_devices(&claims.sub);
    Ok(axum::Json(
        devices
            .into_iter()
            .map(|d| {
                let online = state.is_online(&d.id);
                let e2ee = e2ee_devices.get(&d.id);
                DeviceRow {
                    device_id: d.id,
                    name: d.name,
                    online,
                    last_seen_at: d.last_seen_at,
                    e2ee_has_wrap: Some(e2ee.is_some_and(|device| device.has_wrap)),
                    e2ee_revoked: Some(e2ee.is_some_and(|device| device.revoked)),
                }
            })
            .collect(),
    ))
}

async fn api_rename_device(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    axum::extract::Path(id): axum::extract::Path<String>,
    axum::Json(req): axum::Json<serde_json::Value>,
) -> Result<StatusCode, (StatusCode, String)> {
    let claims = bearer_claims(&state, &headers)?;
    let name = req
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    state.db.rename_device(&claims.sub, &id, &name);
    Ok(StatusCode::OK)
}

async fn api_remove_device(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Result<StatusCode, (StatusCode, String)> {
    let claims = bearer_claims(&state, &headers)?;
    let ok = state.db.delete_device(&claims.sub, &id);
    if !ok {
        return Err((StatusCode::NOT_FOUND, "device not found".to_string()));
    }
    // E2EE authorization is independent of the auth-device row: also drop any
    // wrapped root-key copy and pending enrollment for the removed device.
    let _ = state.e2ee.revoke_device(&claims.sub, &id);
    info!(device_id = %id, "device removed");
    Ok(StatusCode::OK)
}

// ── Storage quota / subscription HTTP API ──────────────────────────────────

/// Admin endpoints stay hidden (404) unless RELAY_ADMIN_TOKEN is configured;
/// with a token set, a missing or wrong bearer gets 401.
fn require_admin(
    state: &AppState,
    headers: &axum::http::HeaderMap,
) -> Result<(), (StatusCode, String)> {
    let Some(expected) = &state.admin_token else {
        return Err((StatusCode::NOT_FOUND, "not found".to_string()));
    };
    let token = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    match token {
        Some(t) if t == expected => Ok(()),
        _ => Err((StatusCode::UNAUTHORIZED, "invalid admin token".to_string())),
    }
}

async fn api_plans(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
) -> Result<axum::Json<Vec<Plan>>, (StatusCode, String)> {
    bearer_claims(&state, &headers)?;
    Ok(axum::Json(PLANS.to_vec()))
}

#[derive(Serialize)]
struct StorageResponse {
    used_bytes: i64,
    quota_bytes: i64,
    plan_id: String,
    expires_at: Option<String>,
}

async fn api_storage(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
) -> Result<axum::Json<StorageResponse>, (StatusCode, String)> {
    let claims = bearer_claims(&state, &headers)?;
    let (quota_bytes, expires_at) = state.effective_quota(&claims.sub);
    Ok(axum::Json(StorageResponse {
        used_bytes: account_used_bytes(&state, &claims.sub),
        quota_bytes,
        plan_id: plan_id_for_quota(quota_bytes).to_string(),
        expires_at,
    }))
}

#[derive(Deserialize)]
struct CreateOrderRequest {
    plan_id: String,
    /// "month" (30 days) or "year" (365 days).
    period: String,
    /// 支付渠道：仅识别 "alipay"；缺省/其他值 = 线下转账。
    #[serde(default)]
    channel: Option<String>,
}

#[derive(Serialize)]
struct CreateOrderResponse {
    order_id: String,
    plan_id: String,
    quota_bytes: i64,
    duration_days: u32,
    amount_cny: f64,
    status: db::OrderStatus,
    /// Out-of-band payment instructions (RELAY_PAYMENT_INFO) for the client
    /// to display alongside the order id.
    payment_info: String,
    /// 在线支付页 URL（支付宝已配置且 channel=alipay 时），客户端跳浏览器打开。
    pay_url: Option<String>,
}

fn order_response(order: &db::Order, state: &AppState) -> CreateOrderResponse {
    CreateOrderResponse {
        order_id: order.id.clone(),
        plan_id: order.plan_id.clone(),
        quota_bytes: order.quota_bytes,
        duration_days: order.duration_days,
        amount_cny: order.amount_cny,
        status: order.status,
        payment_info: state.payment_info.clone(),
        pay_url: state.order_pay_url(order),
    }
}

async fn api_create_storage_order(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    axum::Json(req): axum::Json<CreateOrderRequest>,
) -> Result<axum::Json<CreateOrderResponse>, (StatusCode, String)> {
    let claims = bearer_claims(&state, &headers)?;
    let plan = find_plan(&req.plan_id)
        .filter(|p| p.quota_bytes > state.default_quota)
        .ok_or((StatusCode::BAD_REQUEST, "unknown plan".to_string()))?;
    let (duration_days, amount_cny) = match req.period.as_str() {
        "month" => (30, plan.monthly_cny),
        "year" => (365, plan.yearly_cny),
        _ => {
            return Err((
                StatusCode::BAD_REQUEST,
                "period must be \"month\" or \"year\"".to_string(),
            ))
        }
    };
    // 支付渠道归一化：只识别 "alipay"；relay 未配置支付宝时即使有渠道请求
    // 也不下发 pay_url（order_pay_url 自然为 None），前端回退到线下转账说明。
    let channel = req.channel.as_deref().filter(|c| *c == "alipay");
    // Idempotent only for the SAME plan+period: a repeated submission returns
    // the existing pending order instead of piling up duplicates. A pending
    // order for a DIFFERENT plan/period is the user changing their mind —
    // cancel the stale one and create the new selection.
    if let Some(existing) = state.db.pending_order_for_user(&claims.sub) {
        if existing.plan_id == plan.id && existing.duration_days == duration_days {
            if let Some(c) = channel {
                let _ = state.db.set_order_channel(&existing.id, c);
            }
            let existing = state.db.get_order(&existing.id).unwrap_or(existing);
            return Ok(axum::Json(order_response(&existing, &state)));
        }
        let _ = state.db.update_order_status(
            &existing.id,
            db::OrderStatus::Cancelled,
            None,
            Some("superseded by a new order".to_string()),
        );
        info!(user_id = %claims.sub, order_id = %existing.id, "stale pending order cancelled (plan changed)");
    }
    let order = db::Order {
        id: uuid::Uuid::new_v4().to_string(),
        user_id: claims.sub.clone(),
        plan_id: plan.id.to_string(),
        quota_bytes: plan.quota_bytes,
        duration_days,
        amount_cny,
        status: db::OrderStatus::Pending,
        created_at: now_iso(),
        paid_at: None,
        admin_note: None,
        channel: channel.map(|c| c.to_string()),
        trade_no: None,
    };
    state
        .db
        .create_order(order.clone())
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    info!(user_id = %claims.sub, order_id = %order.id, plan = %plan.id, "storage order created");
    Ok(axum::Json(order_response(&order, &state)))
}

/// 用户侧订单列表的响应行（GET /api/storage/orders）。与 db::Order 分离：
/// payment_info 来自运行时配置（RELAY_PAYMENT_INFO），不入库存储，且只在
/// 订单仍为 pending 时下发——历史订单不再携带收款信息。
#[derive(Serialize)]
struct OrderRow {
    id: String,
    user_id: String,
    plan_id: String,
    quota_bytes: i64,
    duration_days: u32,
    amount_cny: f64,
    status: db::OrderStatus,
    created_at: String,
    paid_at: Option<String>,
    admin_note: Option<String>,
    payment_info: String,
    /// 在线支付页 URL：pending 且选了支付宝渠道时下发，客户端可再次跳浏览器。
    pay_url: Option<String>,
}

async fn api_list_my_storage_orders(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
) -> Result<axum::Json<Vec<OrderRow>>, (StatusCode, String)> {
    let claims = bearer_claims(&state, &headers)?;
    let orders = state
        .db
        .list_orders(None)
        .into_iter()
        .filter(|o| o.user_id == claims.sub)
        .map(|o| OrderRow {
            payment_info: if o.status == db::OrderStatus::Pending {
                state.payment_info.clone()
            } else {
                String::new()
            },
            pay_url: state.order_pay_url(&o),
            id: o.id,
            user_id: o.user_id,
            plan_id: o.plan_id,
            quota_bytes: o.quota_bytes,
            duration_days: o.duration_days,
            amount_cny: o.amount_cny,
            status: o.status,
            created_at: o.created_at,
            paid_at: o.paid_at,
            admin_note: o.admin_note,
        })
        .collect();
    Ok(axum::Json(orders))
}

/// 订单状态查询：带有效 bearer 且是本人才返回完整订单行；无鉴权时凭订单 id
///（UUID 能力 URL）只返回 {"status": "..."}，供支付页轮询。
async fn api_storage_order_status(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Result<axum::Json<serde_json::Value>, (StatusCode, String)> {
    let order = state
        .db
        .get_order(&id)
        .ok_or((StatusCode::NOT_FOUND, "order not found".to_string()))?;
    let authed_owner = bearer_claims(&state, &headers)
        .ok()
        .filter(|c| c.sub == order.user_id)
        .is_some();
    if authed_owner {
        let row = OrderRow {
            payment_info: if order.status == db::OrderStatus::Pending {
                state.payment_info.clone()
            } else {
                String::new()
            },
            pay_url: state.order_pay_url(&order),
            id: order.id,
            user_id: order.user_id,
            plan_id: order.plan_id,
            quota_bytes: order.quota_bytes,
            duration_days: order.duration_days,
            amount_cny: order.amount_cny,
            status: order.status,
            created_at: order.created_at,
            paid_at: order.paid_at,
            admin_note: order.admin_note,
        };
        return Ok(axum::Json(serde_json::to_value(row).unwrap()));
    }
    Ok(axum::Json(serde_json::json!({ "status": order.status })))
}

#[derive(Serialize)]
struct AdminUserRow {
    user_id: String,
    email: String,
    quota_bytes: i64,
    used_bytes: i64,
    expires_at: Option<String>,
    device_count: usize,
}

async fn api_admin_list_users(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
) -> Result<axum::Json<Vec<AdminUserRow>>, (StatusCode, String)> {
    require_admin(&state, &headers)?;
    let users = state
        .db
        .list_users()
        .into_iter()
        .map(|u| {
            let (quota_bytes, expires_at) = state.effective_quota(&u.id);
            AdminUserRow {
                used_bytes: account_used_bytes(&state, &u.id),
                device_count: state.db.list_devices(&u.id).len(),
                user_id: u.id,
                email: u.email,
                quota_bytes,
                expires_at,
            }
        })
        .collect();
    Ok(axum::Json(users))
}

/// Cutover preflight: the operator can confirm that no legacy-account data
/// would be destroyed by enabling `RELAY_REQUIRE_E2EE`, and see which
/// accounts still need to bootstrap or activate E2EE.
#[derive(Serialize)]
struct AdminE2eeRollout {
    require_e2ee: bool,
    accounts_total: usize,
    e2ee_active: usize,
    e2ee_pending: usize,
    legacy_accounts: usize,
    legacy_sync_keys: usize,
    unapproved_e2ee_devices: usize,
    min_client_version: Option<String>,
    stale_client_devices: usize,
    ready_for_cutover: bool,
    legacy: Vec<AdminLegacyAccount>,
    unapproved_e2ee: Vec<AdminUnapprovedDevice>,
    stale_clients: Vec<AdminStaleClient>,
}

#[derive(Serialize)]
struct AdminStaleClient {
    user_id: String,
    email: String,
    device_id: String,
    device_name: String,
    client_version: Option<String>,
}

#[derive(Serialize)]
struct AdminUnapprovedDevice {
    user_id: String,
    email: String,
    device_id: String,
    device_name: String,
    e2ee_state: String,
}

#[derive(Serialize)]
struct AdminLegacyAccount {
    user_id: String,
    email: String,
    has_legacy_sync_key: bool,
    mailbox_bytes: i64,
    account_used_bytes: i64,
    device_count: usize,
}

async fn api_admin_e2ee_gc(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Json(req): Json<E2eeGcRequest>,
) -> Result<axum::Json<E2eeGcReport>, (StatusCode, String)> {
    require_admin(&state, &headers)?;
    Ok(axum::Json(
        state
            .run_e2ee_gc_with(
                req.dry_run,
                gc_manifest_retention_secs(),
                gc_object_grace_secs(),
            )
            .await,
    ))
}

async fn api_admin_e2ee_migrate_objects(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Json(req): Json<E2eeObjectMigrationRequest>,
) -> Result<axum::Json<E2eeObjectMigrationReport>, (StatusCode, String)> {
    require_admin(&state, &headers)?;
    let limit = req.limit.clamp(1, 100_000);
    state
        .run_object_migration(req.dry_run, limit)
        .await
        .map(axum::Json)
        .map_err(|e| (StatusCode::CONFLICT, e))
}

async fn api_admin_e2ee_rollout(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
) -> Result<axum::Json<AdminE2eeRollout>, (StatusCode, String)> {
    require_admin(&state, &headers)?;
    let mut active = 0usize;
    let mut pending = 0usize;
    let mut legacy_sync_keys = 0usize;
    let mut legacy = Vec::new();
    let mut unapproved_e2ee = Vec::new();
    for user in state.db.list_users() {
        match state.e2ee.account(&user.id) {
            Some(account) => {
                if account.state == "active" {
                    active += 1;
                } else {
                    pending += 1;
                }
                for device in state.db.list_devices(&user.id) {
                    if state
                        .e2ee
                        .device_wrap(&user.id, account.key_version, &device.id)
                        .is_none()
                    {
                        unapproved_e2ee.push(AdminUnapprovedDevice {
                            user_id: user.id.clone(),
                            email: user.email.clone(),
                            device_id: device.id,
                            device_name: device.name,
                            e2ee_state: account.state.clone(),
                        });
                    }
                }
            }
            None => {
                if !user.sync_key.is_empty() {
                    legacy_sync_keys += 1;
                }
                legacy.push(AdminLegacyAccount {
                    user_id: user.id.clone(),
                    email: user.email,
                    has_legacy_sync_key: !user.sync_key.is_empty(),
                    mailbox_bytes: state.mailboxes.usage_bytes(&user.id),
                    account_used_bytes: account_used_bytes(&state, &user.id),
                    device_count: state.db.list_devices(&user.id).len(),
                });
            }
        }
    }
    let mut stale_clients = Vec::new();
    if let Some(minimum) = &state.min_client_version {
        for user in state.db.list_users() {
            for device in state.db.list_devices(&user.id) {
                let current = device
                    .client_version
                    .as_deref()
                    .map(|v| version_at_least(v, minimum))
                    .unwrap_or(false);
                if !current {
                    stale_clients.push(AdminStaleClient {
                        user_id: user.id.clone(),
                        email: user.email.clone(),
                        device_id: device.id,
                        device_name: device.name,
                        client_version: device.client_version,
                    });
                }
            }
        }
    }
    let accounts_total = active + pending + legacy.len();
    let unapproved_e2ee_devices = unapproved_e2ee.len();
    let stale_client_devices = stale_clients.len();
    let ready_for_cutover = legacy.is_empty()
        && pending == 0
        && legacy_sync_keys == 0
        && unapproved_e2ee.is_empty()
        && stale_clients.is_empty();
    Ok(axum::Json(AdminE2eeRollout {
        require_e2ee: state.require_e2ee,
        accounts_total,
        e2ee_active: active,
        e2ee_pending: pending,
        legacy_accounts: legacy.len(),
        legacy_sync_keys,
        unapproved_e2ee_devices,
        min_client_version: state.min_client_version.clone(),
        stale_client_devices,
        ready_for_cutover,
        legacy,
        unapproved_e2ee,
        stale_clients,
    }))
}

#[derive(Deserialize)]
struct SetQuotaRequest {
    quota_bytes: i64,
    /// RFC3339; omitted = permanent (gifts, test accounts).
    #[serde(default)]
    expires_at: Option<String>,
}

async fn api_admin_set_quota(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    axum::extract::Path(id): axum::extract::Path<String>,
    axum::Json(req): axum::Json<SetQuotaRequest>,
) -> Result<StatusCode, (StatusCode, String)> {
    require_admin(&state, &headers)?;
    state
        .db
        .set_user_quota(&id, Some(req.quota_bytes), req.expires_at.clone())
        .map_err(|e| (StatusCode::NOT_FOUND, e.to_string()))?;
    info!(user_id = %id, quota_bytes = req.quota_bytes, expires_at = ?req.expires_at, "admin set user quota");
    Ok(StatusCode::OK)
}

#[derive(Deserialize)]
struct AdminOrdersQuery {
    status: Option<String>,
}

async fn api_admin_list_orders(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Query(query): Query<AdminOrdersQuery>,
) -> Result<axum::Json<Vec<db::Order>>, (StatusCode, String)> {
    require_admin(&state, &headers)?;
    let status = match query.status.as_deref() {
        None => None,
        Some("pending") => Some(db::OrderStatus::Pending),
        Some("paid") => Some(db::OrderStatus::Paid),
        Some("rejected") => Some(db::OrderStatus::Rejected),
        Some("cancelled") => Some(db::OrderStatus::Cancelled),
        Some(_) => return Err((StatusCode::BAD_REQUEST, "unknown status".to_string())),
    };
    Ok(axum::Json(state.db.list_orders(status)))
}

/// 订单履约：激活配额并置为已支付。当前订阅未过期则新周期叠加到到期日
///（续期），否则从现在开始。管理员确认与支付宝回调共用。
///
/// 整个「检查未支付 → 叠加配额 → 置为已支付」在 db 层同一把锁内完成：
/// 并发的重复回调/管理员确认里只有第一个真正履约，其余得到 AlreadyPaid，
/// 配额绝不会重复叠加。
fn activate_order(
    state: &AppState,
    order_id: &str,
    trade_no: Option<String>,
    note: Option<String>,
) -> Result<db::Activation, (StatusCode, String)> {
    state
        .db
        .activate_order(order_id, trade_no, note)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
}

/// Confirm payment: activate the order's quota. When the user's current
/// subscription is still live the new period stacks onto its expiry
/// (renewal), otherwise it starts from now.
async fn api_admin_confirm_order(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Result<axum::Json<db::Order>, (StatusCode, String)> {
    require_admin(&state, &headers)?;
    let order = state
        .db
        .get_order(&id)
        .ok_or((StatusCode::NOT_FOUND, "order not found".to_string()))?;
    if order.status != db::OrderStatus::Pending {
        return Err((StatusCode::CONFLICT, "order is not pending".to_string()));
    }
    // 线下转账只应履约 pending 订单；与支付回调并发时由 db 层原子履约兜底，
    // 已被回调抢先支付的订单在这里得到 AlreadyPaid，按冲突处理。
    match activate_order(&state, &id, None, None)? {
        db::Activation::Fulfilled(order) => {
            info!(order_id = %id, user_id = %order.user_id, quota_bytes = order.quota_bytes, "storage order confirmed");
            Ok(axum::Json(order))
        }
        db::Activation::AlreadyPaid(_) => {
            Err((StatusCode::CONFLICT, "order is not pending".to_string()))
        }
    }
}

#[derive(Deserialize)]
struct RejectOrderRequest {
    #[serde(default)]
    note: Option<String>,
}

async fn api_admin_reject_order(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    axum::extract::Path(id): axum::extract::Path<String>,
    body: Option<axum::Json<RejectOrderRequest>>,
) -> Result<axum::Json<db::Order>, (StatusCode, String)> {
    require_admin(&state, &headers)?;
    let order = state
        .db
        .get_order(&id)
        .ok_or((StatusCode::NOT_FOUND, "order not found".to_string()))?;
    if order.status != db::OrderStatus::Pending {
        return Err((StatusCode::CONFLICT, "order is not pending".to_string()));
    }
    let note = body.and_then(|b| b.0.note);
    let order = state
        .db
        .update_order_status(&id, db::OrderStatus::Rejected, None, note)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    info!(order_id = %id, user_id = %order.user_id, "storage order rejected");
    Ok(axum::Json(order))
}

// ── 支付宝在线支付（收银台页 + 异步通知）────────────────────────────────────

/// 在线支付订单的支付窗口（分钟），与支付宝 timeout_express 一致。
const ORDER_PAY_TIMEOUT_MINUTES: i64 = 30;

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

/// 账号打码展示：u***@x.com。
fn mask_email(email: &str) -> String {
    match email.split_once('@') {
        Some((local, domain)) => match local.chars().next() {
            Some(first) => format!("{first}***@{domain}"),
            None => format!("***@{domain}"),
        },
        None => "***".to_string(),
    }
}

fn pay_page_html(title: &str, body: &str, extra_head: &str) -> String {
    format!(
        r#"<!DOCTYPE html>
<html lang="zh-CN">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>{title} - 思库云端存储</title>
{extra_head}
<style>
body {{ margin: 0; min-height: 100vh; display: flex; align-items: center; justify-content: center;
  background: #f5f6f8; font-family: -apple-system, "PingFang SC", "Microsoft YaHei", sans-serif; color: #1f2329; }}
.card {{ background: #fff; border-radius: 12px; padding: 32px; max-width: 420px; width: calc(100% - 48px);
  box-shadow: 0 4px 24px rgba(0,0,0,.08); text-align: center; }}
h1 {{ font-size: 18px; margin: 0 0 16px; }}
.meta {{ font-size: 13px; color: #646a73; line-height: 1.8; }}
.meta .amount {{ color: #1f2329; font-size: 20px; font-weight: 600; }}
.hint {{ font-size: 12px; color: #8f959e; margin-top: 16px; line-height: 1.7; }}
a.btn {{ display: inline-block; margin-top: 16px; padding: 10px 24px; background: #1677ff; color: #fff;
  border-radius: 8px; text-decoration: none; font-size: 14px; }}
</style>
</head>
<body><div class="card">{body}</div></body>
</html>"#
    )
}

/// 支付页轮询脚本：每 3s 查一次订单状态，变为 paid 就显示成功。
fn pay_page_poll_script(order_id: &str) -> String {
    format!(
        r#"<script>
setInterval(function () {{
  fetch("/api/storage/orders/{order_id}/status").then(function (r) {{ return r.json(); }}).then(function (d) {{
    if (d.status === "paid") {{
      document.querySelector(".card").innerHTML =
        '<h1>支付成功</h1><div class="meta">扩容已生效，可回到思库查看。</div>';
    }}
  }}).catch(function () {{}});
}}, 3000);
</script>"#
    )
}

/// GET /pay/:order_id — 公开的订单支付页（订单 id 是 UUID 能力 URL）。
/// pending 且支付宝已配置 → 自动提交表单跳收银台；pending 超 30 分钟 → 惰性
/// 置为 Cancelled；其余状态展示对应提示页。
async fn pay_page(
    State(state): State<Arc<AppState>>,
    axum::extract::Path(order_id): axum::extract::Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> axum::response::Response {
    let Some(order) = state.db.get_order(&order_id) else {
        return (
            StatusCode::NOT_FOUND,
            axum::response::Html(pay_page_html(
                "订单不存在",
                "<h1>订单不存在</h1><div class=\"meta\">请检查链接是否完整。</div>",
                "",
            )),
        )
            .into_response();
    };
    let email = state
        .db
        .get_user(&order.user_id)
        .map(|u| mask_email(&u.email))
        .unwrap_or_else(|| "***".to_string());
    let meta = format!(
        "<div class=\"meta\">账号：{}<br>套餐：思库云端存储扩容-{}<br><span class=\"amount\">¥{:.2}</span></div>",
        html_escape(&email),
        html_escape(&order.plan_id),
        order.amount_cny,
    );

    // 惰性超时关闭：pending 超过支付窗口即取消（notify 仍可履约，见回调）。
    if order.status == db::OrderStatus::Pending {
        let expired = chrono::DateTime::parse_from_rfc3339(&order.created_at)
            .map(|t| t + chrono::Duration::minutes(ORDER_PAY_TIMEOUT_MINUTES) < chrono::Utc::now())
            .unwrap_or(false);
        if expired {
            let _ = state.db.update_order_status(
                &order.id,
                db::OrderStatus::Cancelled,
                None,
                Some("支付超时自动关闭".to_string()),
            );
            info!(order_id = %order.id, "pending order auto-cancelled on pay page visit (timeout)");
            let body = format!(
                "<h1>订单已关闭</h1>{meta}<div class=\"hint\">订单已超时关闭，请回到思库重新下单。</div>"
            );
            return axum::response::Html(pay_page_html("订单已关闭", &body, "")).into_response();
        }
    }

    match order.status {
        db::OrderStatus::Pending => {
            let (Some(cfg), Some(base)) = (&state.alipay, &state.alipay_public_base) else {
                // 未配置在线支付：引导回线下转账流程。
                let body = format!(
                    "<h1>待支付</h1>{meta}<div class=\"hint\">该订单需线下转账支付，请回到思库查看付款方式，转账时备注订单号。</div>{}",
                    pay_page_poll_script(&order.id),
                );
                return axum::response::Html(pay_page_html("待支付", &body, "")).into_response();
            };
            // 支付完成后支付宝会把浏览器重定向回 return_url（本页）并带上
            // out_trade_no 等查询参数；此刻异步 notify 可能还没到（订单仍是
            // pending）。绝不能再次跳收银台，渲染确认页轮询等回调履约。
            if query.contains_key("out_trade_no") {
                let body = format!(
                    "<h1>支付结果确认中…</h1>{meta}<div class=\"hint\">正在等待支付结果，通常只需几秒钟。</div>{}",
                    pay_page_poll_script(&order.id),
                );
                return axum::response::Html(pay_page_html("支付确认中", &body, ""))
                    .into_response();
            }
            // GET 重定向拼接（支付宝官方推荐）：所有参数进 URL 查询串，字符集
            // 无歧义。POST 表单提交时支付宝对 body 的字符集处理与签名所用
            // UTF-8 不一致，中文 subject 会触发 invalid-signature。
            let url = html_escape(&pay::page_pay_url(
                &order.id,
                &order.plan_id,
                order.amount_cny,
                cfg,
                base,
            ));
            let body = format!(
                "<h1>正在跳转到支付宝收银台…</h1>{meta}\
                 <a id=\"go\" class=\"btn\" href=\"{url}\">如果没有自动跳转，点击这里支付</a>\
                 <div class=\"hint\">请在 30 分钟内完成支付，超时订单将自动关闭。</div>\
                 <script>document.getElementById(\"go\").click();</script>"
            );
            axum::response::Html(pay_page_html("去支付", &body, "")).into_response()
        }
        db::OrderStatus::Paid => {
            let body = format!("<h1>支付成功</h1>{meta}<div class=\"hint\">扩容已生效，可回到思库查看。</div>");
            axum::response::Html(pay_page_html("支付成功", &body, "")).into_response()
        }
        db::OrderStatus::Cancelled | db::OrderStatus::Rejected => {
            let body = format!("<h1>订单已关闭</h1>{meta}<div class=\"hint\">如有疑问请回到思库重新下单或联系管理员。</div>");
            axum::response::Html(pay_page_html("订单已关闭", &body, "")).into_response()
        }
    }
}

/// POST /api/pay/alipay/notify — 支付宝异步通知（form-urlencoded）。
/// 任何校验失败都返回非 200 + "fail"（支付宝会按策略重发）；处理成功必须
/// 返回字面量 "success"。
async fn api_alipay_notify(
    State(state): State<Arc<AppState>>,
    axum::Form(params): axum::Form<HashMap<String, String>>,
) -> (StatusCode, &'static str) {
    let fail = (StatusCode::BAD_REQUEST, "fail");
    let Some(cfg) = &state.alipay else {
        warn!("alipay notify received but alipay is not configured");
        return fail;
    };
    let sorted: std::collections::BTreeMap<String, String> = params.iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let sign = params.get("sign").cloned().unwrap_or_default();
    if params.get("sign_type").map(|s| s.as_str()) != Some("RSA2")
        || !pay::rsa2_verify(&sorted, &sign, &cfg.alipay_public_key)
    {
        warn!("alipay notify signature verification failed");
        return fail;
    }
    if params.get("app_id").map(|s| s.as_str()) != Some(cfg.app_id.as_str()) {
        warn!("alipay notify app_id mismatch");
        return fail;
    }
    // 只处理终态；WAIT_BUYER_PAY 等中间态直接确认收到，不再处理业务。
    let trade_status = params.get("trade_status").map(|s| s.as_str()).unwrap_or("");
    if trade_status != "TRADE_SUCCESS" && trade_status != "TRADE_FINISHED" {
        return (StatusCode::OK, "success");
    }
    let Some(out_trade_no) = params.get("out_trade_no") else {
        return fail;
    };
    let Some(order) = state.db.get_order(out_trade_no) else {
        warn!(out_trade_no = %out_trade_no, "alipay notify for unknown order");
        return fail;
    };
    // 金额按分比对，避免 "60" / "60.00" 这类格式差异造成误判。
    let expected_cents = (order.amount_cny * 100.0).round() as i64;
    let got_cents = params
        .get("total_amount")
        .and_then(|s| s.parse::<f64>().ok())
        .map(|v| (v * 100.0).round() as i64);
    if got_cents != Some(expected_cents) {
        warn!(order_id = %order.id, expected_cents, "alipay notify amount mismatch");
        return fail;
    }
    let trade_no = params.get("trade_no").cloned();
    // 已取消/被拒绝的订单收到回调也必须履约：用户真金白银付了款，绝不允许
    // 收钱不给货；记 admin_note 便于事后审计。履约是原子的：并发/重复回调
    // 只有第一个生效，其余走 AlreadyPaid 幂等确认，配额不会重复叠加。
    let note = match order.status {
        db::OrderStatus::Cancelled => Some("逾期支付自动履约".to_string()),
        db::OrderStatus::Rejected => Some("已拒绝订单收到支付回调，自动履约".to_string()),
        _ => None,
    };
    match activate_order(&state, out_trade_no, trade_no.clone(), note) {
        Ok(db::Activation::Fulfilled(order)) => {
            info!(order_id = %order.id, user_id = %order.user_id, trade_no = ?trade_no, "storage order paid via alipay notify");
            (StatusCode::OK, "success")
        }
        Ok(db::Activation::AlreadyPaid(_)) => (StatusCode::OK, "success"),
        Err((_, e)) => {
            warn!(order_id = %order.id, error = %e, "alipay notify fulfillment failed");
            fail
        }
    }
}



// ── Offline object migration ──────────────────────────────────────────────

/// One-time offline migration: copy every metadata-known E2EE object from the
/// local objects directory into the configured S3/MinIO bucket and verify each
/// copy byte-for-byte. The relay should be stopped while this runs; a failure
/// leaves the local files in place so the migration can be retried.
async fn migrate_objects_to_s3() -> anyhow::Result<()> {
    let db_path = std::env::var("RELAY_DB_PATH")
        .ok()
        .filter(|value| !value.is_empty() && value != ":memory:")
        .ok_or_else(|| anyhow::anyhow!("RELAY_DB_PATH must point to the persistent account db"))?;
    let e2ee_db_path = std::env::var("RELAY_E2EE_DB_PATH")
        .unwrap_or_else(|_| db_path.clone());
    let objects_dir = std::env::var("RELAY_OBJECTS_DIR")
        .unwrap_or_else(|_| format!("{db_path}.objects"));
    let db = db::Db::new(std::path::Path::new(&db_path))?;
    let e2ee = e2ee::E2eeStore::open(std::path::Path::new(&e2ee_db_path))?;
    let local = object_store::LocalObjectStore::open(&objects_dir)?;
    let s3 = object_store::S3ObjectStore::open_from_env()?;
    let mut object_count = 0usize;
    let mut byte_count = 0u64;
    for user in db.list_users() {
        if e2ee.account(&user.id).is_none() {
            continue;
        }
        for object in e2ee.objects(&user.id) {
            if object.backend == "s3" {
                continue;
            }
            let payload = local
                .get(&user.id, &object.object_id)
                .await
                .map_err(|e| anyhow::anyhow!("read local object {}: {e}", object.object_id))?;
            if payload.len() as u64 != object.size {
                anyhow::bail!("local object {} size does not match metadata", object.object_id);
            }
            s3.put(&user.id, &object.object_id, &payload)
                .await
                .map_err(|e| anyhow::anyhow!("copy object {}: {e}", object.object_id))?;
            let verified = s3
                .get(&user.id, &object.object_id)
                .await
                .map_err(|e| anyhow::anyhow!("verify object {}: {e}", object.object_id))?;
            if verified != payload {
                anyhow::bail!("copied object {} does not match local bytes", object.object_id);
            }
            let digest = {
                use sha2::Digest as _;
                hex::encode(sha2::Sha256::digest(&payload))
            };
            e2ee.mark_object_stored(
                &user.id,
                &object.object_id,
                "s3",
                &digest,
                payload.len() as u64,
            )
            .map_err(|e| anyhow::anyhow!("update object {} metadata: {e}", object.object_id))?;
            object_count += 1;
            byte_count += payload.len() as u64;
        }
    }
    println!(
        "E2EE object migration complete: {object_count} objects, {byte_count} bytes verified in {objects_dir} -> S3"
    );
    Ok(())
}

// ── Metadata SQLite consolidation ───────────────────────────────────────────

fn quote_sqlite_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('\"', "\"\""))
}

fn sqlite_table_columns(
    conn: &rusqlite::Connection,
    schema: &str,
    table: &str,
) -> anyhow::Result<Vec<String>> {
    let mut stmt = conn.prepare("SELECT name FROM pragma_table_info(?1, ?2)")?;
    let columns = stmt
        .query_map(rusqlite::params![table, schema], |row| row.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(columns)
}

fn sqlite_table_exists(
    conn: &rusqlite::Connection,
    schema: &str,
    table: &str,
) -> anyhow::Result<bool> {
    let sql = format!("SELECT 1 FROM {schema}.sqlite_master WHERE type = 'table' AND name = ?1");
    let exists: Option<i64> = conn
        .query_row(&sql, rusqlite::params![table], |row| row.get(0))
        .optional()?;
    Ok(exists.is_some())
}

fn copy_sqlite_tables(
    source_path: &std::path::Path,
    target_path: &std::path::Path,
) -> anyhow::Result<Vec<(String, usize, usize)>> {
    let mut conn = rusqlite::Connection::open(target_path)?;
    conn.busy_timeout(std::time::Duration::from_secs(10))?;
    let escaped = source_path.to_string_lossy().replace('\'', "''");
    conn.execute_batch(&format!("ATTACH DATABASE '{escaped}' AS legacy_src"))?;
    let mut stmt = conn.prepare(
        "SELECT name FROM legacy_src.sqlite_master
         WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
    )?;
    let tables = stmt
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    drop(stmt);
    let mut report = Vec::new();
    let tx = conn.transaction()?;
    for table in tables {
        if !sqlite_table_exists(&tx, "main", &table)? {
            anyhow::bail!("target metadata database has no table {table}");
        }
        let source_columns = sqlite_table_columns(&tx, "legacy_src", &table)?;
        let target_columns = sqlite_table_columns(&tx, "main", &table)?;
        let target_set: std::collections::HashSet<&str> =
            target_columns.iter().map(String::as_str).collect();
        let common: Vec<String> = source_columns
            .into_iter()
            .filter(|column| target_set.contains(column.as_str()))
            .collect();
        if common.is_empty() {
            anyhow::bail!("table {table} has no common columns to migrate");
        }
        let quoted_table = quote_sqlite_ident(&table);
        let columns = common
            .iter()
            .map(|column| quote_sqlite_ident(column))
            .collect::<Vec<_>>()
            .join(", ");
        let source_count: i64;
        let target_count: i64;
        source_count = tx.query_row(
            &format!("SELECT COUNT(*) FROM legacy_src.{quoted_table}"),
            [],
            |row| row.get(0),
        )?;
        tx.execute(
            &format!(
                "INSERT INTO main.{quoted_table} ({columns})
                 SELECT {columns} FROM legacy_src.{quoted_table}"
            ),
            [],
        )?;
        target_count = tx.query_row(
            &format!("SELECT COUNT(*) FROM main.{quoted_table}"),
            [],
            |row| row.get(0),
        )?;
        if source_count != target_count {
            anyhow::bail!(
                "table {table} row count mismatch after migration: source={source_count}, target={target_count}"
            );
        }
        report.push((table, source_count as usize, target_count as usize));
    }
    tx.commit()?;
    conn.execute_batch("DETACH DATABASE legacy_src")?;
    Ok(report)
}

fn migrate_metadata_to_sqlite() -> anyhow::Result<()> {
    let target = std::env::var("RELAY_DB_PATH")
        .ok()
        .filter(|value| !value.is_empty() && value != ":memory:")
        .ok_or_else(|| anyhow::anyhow!("RELAY_DB_PATH must point to the new SQLite metadata db"))?;
    let target_path = std::path::PathBuf::from(&target);
    if target_path.exists() {
        anyhow::bail!("target metadata db already exists: {target}");
    }
    let legacy_json = std::env::var("RELAY_LEGACY_DB_PATH")
        .ok()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| anyhow::anyhow!("RELAY_LEGACY_DB_PATH is required"))?;
    let legacy_mailbox = std::env::var("RELAY_LEGACY_MAILBOX_DB_PATH")
        .ok()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| anyhow::anyhow!("RELAY_LEGACY_MAILBOX_DB_PATH is required"))?;
    let legacy_e2ee = std::env::var("RELAY_LEGACY_E2EE_DB_PATH")
        .ok()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| anyhow::anyhow!("RELAY_LEGACY_E2EE_DB_PATH is required"))?;
    for (name, path) in [
        ("RELAY_LEGACY_DB_PATH", &legacy_json),
        ("RELAY_LEGACY_MAILBOX_DB_PATH", &legacy_mailbox),
        ("RELAY_LEGACY_E2EE_DB_PATH", &legacy_e2ee),
    ] {
        if !std::path::Path::new(path).is_file() {
            anyhow::bail!("{name} does not exist: {path}");
        }
    }

    let db = db::Db::new(std::path::Path::new(&target))?;
    db.import_legacy_json(std::path::Path::new(&legacy_json))?;
    {
        let _mailbox_schema = mailbox::Mailbox::open(std::path::Path::new(&target))?;
        let _e2ee_schema = e2ee::E2eeStore::open(std::path::Path::new(&target))?;
    }
    drop(db);

    let mailbox_report = copy_sqlite_tables(
        std::path::Path::new(&legacy_mailbox),
        std::path::Path::new(&target),
    )?;
    let e2ee_report = copy_sqlite_tables(
        std::path::Path::new(&legacy_e2ee),
        std::path::Path::new(&target),
    )?;

    let conn = rusqlite::Connection::open(&target)?;
    let integrity: String = conn.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
    if integrity != "ok" {
        anyhow::bail!("new metadata database integrity check failed: {integrity}");
    }

    println!("metadata database migrated: {target}");
    for (table, source, target) in mailbox_report.into_iter().chain(e2ee_report) {
        println!("  {table}: {source} -> {target}");
    }
    let users: i64 = conn.query_row("SELECT COUNT(*) FROM account_users", [], |row| row.get(0))?;
    let devices: i64 =
        conn.query_row("SELECT COUNT(*) FROM account_devices", [], |row| row.get(0))?;
    let orders: i64 =
        conn.query_row("SELECT COUNT(*) FROM account_orders", [], |row| row.get(0))?;
    let e2ee_accounts: i64 =
        conn.query_row("SELECT COUNT(*) FROM e2ee_accounts", [], |row| row.get(0))?;
    let e2ee_objects: i64 =
        conn.query_row("SELECT COUNT(*) FROM e2ee_objects", [], |row| row.get(0))?;
    println!(
        "metadata counts: users={users} devices={devices} orders={orders} e2ee_accounts={e2ee_accounts} e2ee_objects={e2ee_objects}"
    );
    Ok(())
}

// ── Entry point ────────────────────────────────────────────────────────────

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    if std::env::args().skip(1).any(|arg| arg == "--migrate-objects-to-s3") {
        if let Err(error) = migrate_objects_to_s3().await {
            eprintln!("E2EE object migration failed: {error}");
            std::process::exit(1);
        }
        return;
    }

    if std::env::args().skip(1).any(|arg| arg == "--migrate-metadata-to-sqlite") {
        if let Err(error) = migrate_metadata_to_sqlite() {
            eprintln!("metadata migration failed: {error}");
            std::process::exit(1);
        }
        return;
    }

    let state = Arc::new(AppState::new());
    let addr = listen_addr();
    let listener = tokio::net::TcpListener::bind(&addr).await.unwrap();
    info!(addr = %addr, "siku-sync-relay listening");
    axum::serve(listener, app(state)).await.unwrap();
}

// ── Integration tests ──────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    /// Most legacy tests exercise the pre-cutover protocol. Keep the existing
    /// test suite on the explicit opt-out path; cutover behavior is tested
    /// directly by setting `require_e2ee` / `cutover_confirmed` on the state.
    fn test_state() -> AppState {
        std::env::set_var("RELAY_REQUIRE_E2EE", "0");
        std::env::set_var("RELAY_E2EE_R2_REQUIRE_ONLINE", "0");
        AppState::new()
    }

    fn mailbox_msg(id: &str, ciphertext_len: usize) -> MailboxMessage {
        MailboxMessage {
            id: id.to_string(),
            from_device_id: "dev".to_string(),
            ciphertext: "x".repeat(ciphertext_len),
            nonce: "n".to_string(),
            account_level: false,
        }
    }

    /// Mixed-size messages are grouped so each frame's cumulative
    /// ciphertext+nonce stays within the budget, preserving order.
    #[test]
    fn mailbox_batch_chunking_groups_by_byte_budget() {
        // Sizes (ciphertext+nonce): 41, 41, 41, 11 — budget 90.
        let msgs = vec![
            mailbox_msg("a", 40),
            mailbox_msg("b", 40),
            mailbox_msg("c", 40),
            mailbox_msg("d", 10),
        ];
        let batches = chunk_mailbox_messages(msgs, 90);
        assert_eq!(batches.len(), 2);
        assert_eq!(batches[0].iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["a", "b"]);
        assert_eq!(batches[1].iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["c", "d"]);
    }

    /// A message larger than the budget still gets delivered: it occupies its
    /// own frame and does not merge with neighbours.
    #[test]
    fn mailbox_batch_chunking_oversized_message_gets_own_frame() {
        let msgs = vec![
            mailbox_msg("small-1", 10),
            mailbox_msg("huge", 1024),
            mailbox_msg("small-2", 10),
        ];
        let batches = chunk_mailbox_messages(msgs, 90);
        assert_eq!(batches.len(), 3);
        assert_eq!(batches[0][0].id, "small-1");
        assert_eq!(batches[1].len(), 1);
        assert_eq!(batches[1][0].id, "huge");
        assert_eq!(batches[2][0].id, "small-2");
    }

    #[test]
    fn mailbox_batch_chunking_empty_input() {
        assert!(chunk_mailbox_messages(Vec::new(), 90).is_empty());
    }

    fn make_token(sub: &str, device_id: &str) -> String {
        use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};
        let exp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as usize
            + 3600;
        let claims = Claims {
            sub: sub.to_string(),
            device_id: device_id.to_string(),
            exp,
        };
        encode(
            &Header::new(Algorithm::HS256),
            &claims,
            &EncodingKey::from_secret(jwt_secret().as_bytes()),
        )
        .unwrap()
    }

    /// The signaling handler rejects unknown devices (401), so WebSocket
    /// integration tests must register the user + devices in the account db
    /// first — mirroring a real login flow.
    fn seed_account(state: &AppState) {
        state
            .db
            .create_user("user-1", "test@example.com", "hash", "sync-key")
            .unwrap();
        state.db.register_device("user-1", "device-a", "A").unwrap();
        state.db.register_device("user-1", "device-b", "B").unwrap();
    }

    fn seed_active_e2ee(state: &AppState) {
        use base64::Engine as _;
        let b64 = |n: usize| base64::engine::general_purpose::STANDARD.encode(vec![7u8; n]);
        let recovery_wrap = e2ee::RecoveryKeyWrap {
            version: 1,
            salt: b64(16),
            nonce: b64(12),
            ciphertext: b64(48),
        };
        let device_wrap = e2ee::DeviceKeyWrap {
            version: 1,
            ephemeral_public: b64(32),
            nonce: b64(12),
            ciphertext: b64(48),
        };
        state
            .e2ee
            .bootstrap(
                "user-1",
                "device-a",
                &b64(32),
                1,
                "gc-test-fingerprint",
                &recovery_wrap,
                &device_wrap,
            )
            .unwrap();
        state.e2ee.activate("user-1").unwrap();
    }

    async fn http_bytes(
        state: Arc<AppState>,
        method: &str,
        uri: &str,
        token: &str,
        body: Vec<u8>,
    ) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt as _;
        let req = Request::builder()
            .method(method)
            .uri(uri)
            .header("Authorization", format!("Bearer {token}"))
            .header("Content-Type", "application/octet-stream")
            .body(Body::from(body))
            .unwrap();
        let resp = app(state).oneshot(req).await.unwrap();
        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec();
        (status, headers, bytes)
    }

    #[test]
    fn e2ee_cutover_purges_legacy_sync_key() {
        let mut state = test_state();
        state.require_e2ee = true;
        seed_account(&state);
        assert!(!state.db.get_user("user-1").unwrap().sync_key.is_empty());
        state.purge_legacy_for_cutover();
        assert!(state.db.get_user("user-1").unwrap().sync_key.is_empty());
    }

    #[test]
    fn client_version_comparison() {
        assert!(version_at_least("2.3.0", "2.3.0"));
        assert!(version_at_least("2.3.1", "2.3.0"));
        assert!(version_at_least("2.10.0", "2.9.9"));
        assert!(version_at_least("v2.3.0-beta", "2.3.0"));
        assert!(!version_at_least("2.2.9", "2.3.0"));
        assert!(!version_at_least("2.3", "2.3.1"));
        assert!(!version_at_least("garbage", "2.3.0"));
    }

    #[tokio::test]
    async fn minimum_client_version_gates_login_and_authenticated_api() {
        std::env::set_var("JWT_SECRET", "test-secret");
        let mut state = test_state();
        state.require_e2ee = false;
        state.min_client_version = Some("2.3.0".to_string());
        state.admin_token = Some("test-admin-token".to_string());
        let state = Arc::new(state);
        seed_account(&state);
        state
            .db
            .set_user_password_hash("user-1", &auth::hash_password("hunter2").unwrap())
            .unwrap();

        for version in [None, Some("2.2.0")] {
            let mut body = serde_json::json!({
                "email": "test@example.com",
                "password": "hunter2",
                "device_id": "device-a",
                "device_name": "A",
            });
            if let Some(version) = version {
                body["client_version"] = serde_json::Value::String(version.to_string());
            }
            let (status, _) = http_json(state.clone(), "POST", "/api/login", None, Some(body)).await;
            assert_eq!(status, StatusCode::UPGRADE_REQUIRED);
        }

        let (status, _) = http_json(
            state.clone(),
            "POST",
            "/api/login",
            None,
            Some(serde_json::json!({
                "email": "test@example.com",
                "password": "hunter2",
                "device_id": "device-a",
                "device_name": "A",
                "client_version": "2.3.0",
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            state.db.get_device("device-a").unwrap().client_version.as_deref(),
            Some("2.3.0")
        );

        let token = auth::issue_test_token(&state.auth, "user-1", "device-a").unwrap();
        let (status, _) = http_json(state.clone(), "GET", "/api/devices", Some(&token), None).await;
        assert_eq!(status, StatusCode::OK);

        // Existing tokens from pre-version devices are blocked until the
        // device logs in with an allowed client.
        state.db.clear_device_client_version("device-a").unwrap();
        let (status, _) = http_json(state.clone(), "GET", "/api/devices", Some(&token), None).await;
        assert_eq!(status, StatusCode::UPGRADE_REQUIRED);

        state
            .db
            .set_device_client_version("device-b", "2.3.0")
            .unwrap();
        let (status, report) = http_json(
            state.clone(),
            "GET",
            "/api/admin/e2ee/rollout",
            Some("test-admin-token"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(report["min_client_version"], "2.3.0");
        assert_eq!(report["stale_client_devices"], 1);
        assert_eq!(report["stale_clients"][0]["device_id"], "device-a");
        assert_eq!(report["ready_for_cutover"], false);
    }

    #[tokio::test]
    async fn upgraded_client_capability_requires_e2ee_without_global_flag() {
        std::env::set_var("JWT_SECRET", "test-secret");
        let mut state = test_state();
        state.require_e2ee = false;
        let state = Arc::new(state);
        let hash = auth::hash_password("pw-123456").unwrap();
        state
            .db
            .create_user("user-cap", "cap@example.com", &hash, "legacy-sync-key")
            .unwrap();
        state.db.register_device("user-cap", "device-a", "A").unwrap();

        let (status, login) = http_json(
            state.clone(),
            "POST",
            "/api/login",
            None,
            Some(serde_json::json!({
                "email": "cap@example.com",
                "password": "pw-123456",
                "device_id": "device-a",
                "device_name": "A",
                "client_requires_e2ee": true,
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(login["e2ee_state"], "required");
        assert!(login.get("sync_key").is_none());

        // Older clients that do not advertise the capability continue to work
        // until the relay's explicit global cutover flag is enabled.
        let (status, old_login) = http_json(
            state.clone(),
            "POST",
            "/api/login",
            None,
            Some(serde_json::json!({
                "email": "cap@example.com",
                "password": "pw-123456",
                "device_id": "device-a",
                "device_name": "A",
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(old_login["e2ee_state"], "none");
        assert!(
            old_login["sync_key"].as_str().is_some_and(|k| !k.is_empty()),
            "legacy client must still receive sync_key while the global cutover flag is off"
        );
    }

    #[test]
    fn legacy_cutover_clears_keys_but_waits_for_confirmation_to_purge_mailbox() {
        let mut state = test_state();
        state.require_e2ee = true;
        state.cutover_confirmed = false;
        seed_account(&state);
        state
            .mailboxes
            .deposit(
                "user-1",
                "device-a",
                mailbox::ACCOUNT_LEVEL_TARGET,
                "aaaaa".into(),
                "n".into(),
                None,
                None,
                1 << 30,
                None,
                None,
            )
            .unwrap();
        let mailbox_usage = state.mailboxes.usage_bytes("user-1");
        assert!(mailbox_usage > 0);
        assert!(!state.db.get_user("user-1").unwrap().sync_key.is_empty());

        state.maybe_purge_legacy_for_cutover();
        assert!(
            state.db.get_user("user-1").unwrap().sync_key.is_empty(),
            "plaintext sync_key must be removed as soon as E2EE is enforced"
        );
        assert_eq!(
            state.mailboxes.usage_bytes("user-1"),
            mailbox_usage,
            "mailbox ciphertext must survive until the explicit confirmation"
        );

        state.cutover_confirmed = true;
        state.maybe_purge_legacy_for_cutover();
        assert_eq!(state.mailboxes.usage_bytes("user-1"), 0);
    }

    #[tokio::test]
    async fn e2ee_required_flag_hides_legacy_key_and_requires_setup() {
        std::env::set_var("JWT_SECRET", "test-secret");
        let mut state = test_state();
        state.require_e2ee = true;
        let state = Arc::new(state);
        let hash = auth::hash_password("pw-123456").unwrap();
        state
            .db
            .create_user("user-required", "required@example.com", &hash, "legacy-sync-key")
            .unwrap();
        state
            .db
            .register_device("user-required", "device-a", "A")
            .unwrap();
        let token = auth::issue_test_token(&state.auth, "user-required", "device-a").unwrap();
        let (status, json) = http_json(
            state.clone(), "GET", "/api/e2ee/status", Some(&token), None,
        ).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json["state"], "required");

        let (status, login) = http_json(
            state.clone(), "POST", "/api/login", None,
            Some(serde_json::json!({
                "email": "required@example.com",
                "password": "pw-123456",
                "device_id": "device-a",
                "device_name": "A",
            })),
        ).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(login["e2ee_state"], "required");
        assert!(login.get("sync_key").is_none());
    }

    #[tokio::test]
    async fn e2ee_login_omits_legacy_sync_key_after_activation() {
        use base64::Engine as _;
        std::env::set_var("JWT_SECRET", "test-secret");
        let state = Arc::new(test_state());
        let hash = auth::hash_password("pw-123456").unwrap();
        state
            .db
            .create_user("user-e2ee", "e2ee@example.com", &hash, "legacy-sync-key")
            .unwrap();
        state.db.register_device("user-e2ee", "device-a", "A").unwrap();
        let token = auth::issue_test_token(&state.auth, "user-e2ee", "device-a").unwrap();
        let b64 = |n: usize| base64::engine::general_purpose::STANDARD.encode(vec![5u8; n]);
        let (status, _) = http_json(
            state.clone(), "POST", "/api/e2ee/bootstrap", Some(&token),
            Some(serde_json::json!({
                "key_version": 1,
                "fingerprint": "deadbeef",
                "device_public_key": b64(32),
                "recovery_wrap": {"version": 1, "salt": b64(16), "nonce": b64(12), "ciphertext": b64(48)},
                "device_wrap": {"version": 1, "ephemeral_public": b64(32), "nonce": b64(12), "ciphertext": b64(48)},
            })),
        ).await;
        assert_eq!(status, StatusCode::OK);

        let object_id = "12".repeat(32);
        let (status, _, _) = http_bytes(
            state.clone(), "PUT", &format!("/api/e2ee/objects/{object_id}?key_version=1"),
            &token, b"encrypted".to_vec(),
        ).await;
        assert_eq!(status, StatusCode::OK);
        let manifest_id = "34".repeat(32);
        let (status, _) = http_json(
            state.clone(), "POST", "/api/e2ee/manifests", Some(&token),
            Some(serde_json::json!({
                "manifest_id": manifest_id,
                "key_version": 1,
                "ciphertext": b64(20),
                "objects": [object_id],
            })),
        ).await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = http_json(
            state.clone(), "POST", "/api/e2ee/activate", Some(&token),
            Some(serde_json::json!({ "manifest_id": manifest_id })),
        ).await;
        assert_eq!(status, StatusCode::OK);

        let (status, login) = http_json(
            state.clone(), "POST", "/api/login", None,
            Some(serde_json::json!({
                "email": "e2ee@example.com",
                "password": "pw-123456",
                "device_id": "device-a",
                "device_name": "A",
            })),
        ).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(login["e2ee_state"], "active");
        assert!(login.get("sync_key").is_none());
    }

    #[tokio::test]
    async fn e2ee_object_and_manifest_api() {
        use base64::Engine as _;
        std::env::set_var("JWT_SECRET", "test-secret");
        let state = Arc::new(test_state());
        seed_account(&state);
        let token_a = auth::issue_test_token(&state.auth, "user-1", "device-a").unwrap();
        let token_b = auth::issue_test_token(&state.auth, "user-1", "device-b").unwrap();
        let b64 = |n: usize| base64::engine::general_purpose::STANDARD.encode(vec![5u8; n]);
        let body = serde_json::json!({
            "key_version": 1,
            "fingerprint": "deadbeef",
            "device_public_key": b64(32),
            "recovery_wrap": {"version": 1, "salt": b64(16), "nonce": b64(12), "ciphertext": b64(48)},
            "device_wrap": {"version": 1, "ephemeral_public": b64(32), "nonce": b64(12), "ciphertext": b64(48)},
        });
        let (status, _) = http_json(
            state.clone(), "POST", "/api/e2ee/bootstrap", Some(&token_a), Some(body),
        ).await;
        assert_eq!(status, StatusCode::OK);

        let object_id = "ab".repeat(32);
        let payload = b"opaque-encrypted-object".to_vec();
        let uri = format!("/api/e2ee/objects/{object_id}?key_version=1");
        let (status, _, _) = http_bytes(
            state.clone(), "PUT", &uri, &token_a, payload.clone(),
        ).await;
        assert_eq!(status, StatusCode::OK);
        let (status, headers, got) = http_bytes(
            state.clone(), "GET", &uri, &token_a, Vec::new(),
        ).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(got, payload);
        assert_eq!(headers["x-siku-key-version"], "1");
        assert!(!headers["x-siku-object-backend"].is_empty());

        // The unapproved second device cannot read user objects.
        let (status, _, _) = http_bytes(
            state.clone(), "GET", &uri, &token_b, Vec::new(),
        ).await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        let manifest_id = "cd".repeat(32);
        let cipher = b64(20);
        let (status, manifest) = http_json(
            state.clone(), "POST", "/api/e2ee/manifests", Some(&token_a),
            Some(serde_json::json!({
                "manifest_id": manifest_id,
                "key_version": 1,
                "ciphertext": cipher,
                "objects": [object_id],
            })),
        ).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(manifest["objects"].as_array().unwrap().len(), 1);
        let (status, got_manifest) = http_json(
            state.clone(), "GET", &format!("/api/e2ee/manifests/{manifest_id}"),
            Some(&token_a), None,
        ).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(got_manifest["ciphertext"], cipher);
        let (status, latest) = http_json(
            state.clone(), "GET", "/api/e2ee/manifests/latest",
            Some(&token_a), None,
        ).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(latest["manifest_id"], manifest_id);

        let (status, activated) = http_json(
            state.clone(), "POST", "/api/e2ee/activate", Some(&token_a),
            Some(serde_json::json!({ "manifest_id": manifest_id })),
        ).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(activated["state"], "active");
        assert_eq!(state.e2ee.account("user-1").unwrap().state, "active");
        assert!(state.db.get_user("user-1").unwrap().sync_key.is_empty());
    }

    #[tokio::test]
    async fn two_peers_see_each_other() {
        use futures::{SinkExt, StreamExt};
        use tokio_tungstenite::connect_async;
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        use tokio_tungstenite::tungstenite::Message;

        std::env::set_var("JWT_SECRET", "test-secret");
        let state = Arc::new(test_state());
        seed_account(&state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            axum::serve(listener, app(state)).await.unwrap();
        });

        // Give the server a moment to start.
        tokio::time::sleep(Duration::from_millis(100)).await;

        let token_a = make_token("user-1", "device-a");
        let token_b = make_token("user-1", "device-b");

        // Newer clients send the token in the Authorization header (never in
        // the URL query string, which proxies log).
        async fn connect_with_header(
            port: u16,
            token: &str,
        ) -> (
            tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
            axum::http::Response<Option<Vec<u8>>>,
        ) {
            let mut request = format!("ws://127.0.0.1:{port}/v1/signaling")
                .into_client_request()
                .unwrap();
            request.headers_mut().insert(
                axum::http::header::AUTHORIZATION,
                axum::http::HeaderValue::from_str(&format!("Bearer {token}")).unwrap(),
            );
            connect_async(request).await.unwrap()
        }
        let (mut a, _) = connect_with_header(port, &token_a).await;
        let (mut b, _) = connect_with_header(port, &token_b).await;

        // Both join the same room.
        a.send(Message::Text(
            r#"{"type":"join","payload":{"room_id":"user-1"}}"#.into(),
        ))
        .await
        .unwrap();
        b.send(Message::Text(
            r#"{"type":"join","payload":{"room_id":"user-1"}}"#.into(),
        ))
        .await
        .unwrap();

        // Collect messages until each side sees the other's PeerOnline.
        let timeout = Duration::from_secs(5);
        let a_seen = tokio::time::timeout(timeout, async {
            while let Some(Ok(Message::Text(text))) = a.next().await {
                if text.contains("peer_online") && text.contains("device-b") {
                    return true;
                }
            }
            false
        })
        .await
        .unwrap();
        let b_seen = tokio::time::timeout(timeout, async {
            while let Some(Ok(Message::Text(text))) = b.next().await {
                if text.contains("peer_online") && text.contains("device-a") {
                    return true;
                }
            }
            false
        })
        .await
        .unwrap();

        assert!(a_seen, "device-a should see device-b online");
        assert!(b_seen, "device-b should see device-a online");
    }

    /// Regression: a graceful WebSocket close (client sends a Close frame but
    /// its socket lingers) must mark the device offline immediately. The old
    /// handler did `continue` on Close, waiting for the socket to die — a
    /// client that closes the WS cleanly without dropping the TCP socket (or
    /// whose FIN is delayed) stayed "online" until the heartbeat timeout.
    #[tokio::test]
    async fn graceful_close_marks_device_offline() {
        use futures::{SinkExt, StreamExt};
        use tokio_tungstenite::{connect_async, tungstenite::Message};

        std::env::set_var("JWT_SECRET", "test-secret");
        let state = Arc::new(test_state());
        seed_account(&state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server_state = state.clone();
        tokio::spawn(async move {
            axum::serve(listener, app(server_state)).await.unwrap();
        });
        tokio::time::sleep(Duration::from_millis(100)).await;

        let token_a = make_token("user-1", "device-a");
        let token_b = make_token("user-1", "device-b");

        let (mut a, _) = connect_async(format!("ws://127.0.0.1:{}/v1/signaling?token={}", port, token_a))
            .await
            .unwrap();
        let (mut b, _) = connect_async(format!("ws://127.0.0.1:{}/v1/signaling?token={}", port, token_b))
            .await
            .unwrap();
        a.send(Message::Text(
            r#"{"type":"join","payload":{"room_id":"user-1"}}"#.into(),
        ))
        .await
        .unwrap();
        b.send(Message::Text(
            r#"{"type":"join","payload":{"room_id":"user-1"}}"#.into(),
        ))
        .await
        .unwrap();

        // Let the server register both devices.
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(state.is_online("device-a"), "A should be online after join");

        // B should observe A's PeerOnline.
        let b_saw_online = tokio::time::timeout(Duration::from_secs(2), async {
            while let Some(Ok(Message::Text(text))) = b.next().await {
                if text.contains("peer_online") && text.contains("device-a") {
                    return true;
                }
            }
            false
        })
        .await
        .unwrap_or(false);
        assert!(b_saw_online, "B should see A online");

        // A closes the WebSocket gracefully (Close frame, socket stays open).
        a.close(None).await.unwrap();
        drop(a); // socket lingers only until drop; Close frame already sent

        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            !state.is_online("device-a"),
            "A must be offline right after its Close frame, not after the heartbeat timeout"
        );

        // B must receive PeerOffline promptly.
        let b_saw_offline = tokio::time::timeout(Duration::from_secs(2), async {
            while let Some(Ok(Message::Text(text))) = b.next().await {
                if text.contains("peer_offline") && text.contains("device-a") {
                    return true;
                }
            }
            false
        })
        .await
        .unwrap_or(false);
        assert!(b_saw_offline, "B should see A go offline");
    }

    /// Regression: a device holds several live connections (auto-sync
    /// discovery, per-session signaling, mailbox transport). Closing one of
    /// them must NOT mark the device offline while others are still up — the
    /// previous single-connection room map made every session teardown drop
    /// the whole device from presence, so peers saw an online device as
    /// offline.
    #[test]
    fn device_stays_online_until_last_connection_leaves() {
        std::env::set_var("JWT_SECRET", "test-secret");
        let state = Arc::new(test_state());
        let (tx1, _rx1) = mpsc::unbounded_channel::<RelayServerMsg>();
        let (tx2, _rx2) = mpsc::unbounded_channel::<RelayServerMsg>();
        let (tx3, _rx3) = mpsc::unbounded_channel::<RelayServerMsg>();

        state.join("user-1", "device-a", 1, tx1, ChannelRole::Legacy);
        assert!(state.is_online("device-a"));
        // A second transport joins the same device.
        state.join("user-1", "device-a", 2, tx2, ChannelRole::Legacy);
        state.join("user-1", "device-a", 3, tx3, ChannelRole::Legacy);
        assert!(state.is_online("device-a"));

        // One connection closes — the device stays online.
        state.leave("user-1", "device-a", 1);
        assert!(state.is_online("device-a"));
        state.leave("user-1", "device-a", 2);
        assert!(state.is_online("device-a"));

        // The LAST connection closes — now the device is offline.
        state.leave("user-1", "device-a", 3);
        assert!(!state.is_online("device-a"));
        assert!(state.device_ids_in_room("user-1").is_empty());
    }

    /// MailboxDeposit over the wire is acked with ok=true and echoes the
    /// client's message_id once the message is durably stored.
    #[tokio::test]
    async fn mailbox_deposit_ack_ok_over_websocket() {
        use futures::{SinkExt, StreamExt};
        use tokio_tungstenite::connect_async;
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        use tokio_tungstenite::tungstenite::Message;

        std::env::set_var("JWT_SECRET", "test-secret");
        let state = Arc::new(test_state());
        seed_account(&state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            axum::serve(listener, app(state)).await.unwrap();
        });
        tokio::time::sleep(Duration::from_millis(100)).await;

        async fn connect(
            port: u16,
            token: &str,
        ) -> tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>
        {
            let mut request = format!("ws://127.0.0.1:{port}/v1/signaling")
                .into_client_request()
                .unwrap();
            request.headers_mut().insert(
                axum::http::header::AUTHORIZATION,
                axum::http::HeaderValue::from_str(&format!("Bearer {token}")).unwrap(),
            );
            let (ws, _) = connect_async(request).await.unwrap();
            ws
        }

        let token_a = make_token("user-1", "device-a");
        let token_b = make_token("user-1", "device-b");
        let mut a = connect(port, &token_a).await;
        let mut b = connect(port, &token_b).await;

        // Both join the room — a per-device deposit requires the target to be
        // registered (joined).
        a.send(Message::Text(
            r#"{"type":"join","payload":{"room_id":"user-1"}}"#.into(),
        ))
        .await
        .unwrap();
        b.send(Message::Text(
            r#"{"type":"join","payload":{"room_id":"user-1"}}"#.into(),
        ))
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;

        a.send(Message::Text(
            r#"{"type":"mailbox_deposit","payload":{"to_device_id":"device-b","ciphertext":"cipher-1","nonce":"nonce-1","message_id":"m-1"}}"#.into(),
        ))
        .await
        .unwrap();

        let ack = tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(Ok(Message::Text(text))) = a.next().await {
                if text.contains("mailbox_deposit_ack") {
                    return text;
                }
            }
            String::new()
        })
        .await
        .unwrap();
        assert!(ack.contains(r#""ok":true"#), "deposit should be acked ok, got: {ack}");
        assert!(ack.contains(r#""id":"m-1""#), "ack must echo the client message_id, got: {ack}");
    }

    /// Control and data WebSockets are isolated by join role: the control
    /// connection never receives mailbox batches, and the first data
    /// connection receives the pending page.
    #[tokio::test]
    async fn control_and_data_roles_are_isolated() {
        use futures::{SinkExt, StreamExt};
        use tokio_tungstenite::connect_async;
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        use tokio_tungstenite::tungstenite::Message;

        std::env::set_var("JWT_SECRET", "test-secret");
        let state = Arc::new(test_state());
        seed_account(&state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let serve_state = state.clone();
        tokio::spawn(async move {
            axum::serve(listener, app(serve_state)).await.unwrap();
        });
        tokio::time::sleep(Duration::from_millis(100)).await;

        async fn connect(
            port: u16,
            token: &str,
        ) -> tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>
        {
            let mut request = format!("ws://127.0.0.1:{port}/v1/signaling")
                .into_client_request()
                .unwrap();
            request.headers_mut().insert(
                axum::http::header::AUTHORIZATION,
                axum::http::HeaderValue::from_str(&format!("Bearer {token}")).unwrap(),
            );
            let (ws, _) = connect_async(request).await.unwrap();
            ws
        }

        let token_b = make_token("user-1", "device-b");
        let mut control = connect(port, &token_b).await;
        control
            .send(Message::Text(
                r#"{"type":"join","payload":{"room_id":"user-1","role":"control"}}"#.into(),
            ))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;

        // Drain the control handshake/presence frames; none may be mailbox data.
        let mut control_frames = String::new();
        while let Ok(Some(Ok(Message::Text(text)))) =
            tokio::time::timeout(Duration::from_millis(200), control.next()).await
        {
            control_frames.push_str(&text);
        }
        assert!(
            !control_frames.contains("mailbox_batch"),
            "control connection must not receive mailbox data: {control_frames}"
        );

        // Deposit while the control connection is already live.
        state.mailboxes.ensure_device("user-1", "device-b");
        state
            .mailboxes
            .deposit(
                "user-1",
                "device-a",
                "device-b",
                "cipher-control".to_string(),
                "nonce-control".to_string(),
                None,
                None,
                1_000_000,
                None,
                None,
            )
            .unwrap();

        let mut data = connect(port, &token_b).await;
        data.send(Message::Text(
            r#"{"type":"join","payload":{"room_id":"user-1","role":"data"}}"#.into(),
        ))
        .await
        .unwrap();
        let mut data_frames = String::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline && !data_frames.contains("mailbox_batch") {
            if let Ok(Some(Ok(Message::Text(text)))) =
                tokio::time::timeout(Duration::from_millis(250), data.next()).await
            {
                data_frames.push_str(&text);
            }
        }
        assert!(
            data_frames.contains("mailbox_batch") && data_frames.contains("cipher-control"),
            "data connection should receive the pending mailbox page: {data_frames}"
        );
        assert!(
            !data_frames.contains("presence") && !data_frames.contains("peer_online"),
            "data connection must not receive presence/control frames: {data_frames}"
        );

        // Cross-plane operations are rejected.
        control
            .send(Message::Text(
                r#"{"type":"mailbox_poll","payload":{"max_count":10}}"#.into(),
            ))
            .await
            .unwrap();
        let reply = tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(Ok(Message::Text(text))) = control.next().await {
                if text.contains("not_data_channel") {
                    return text;
                }
            }
            String::new()
        })
        .await
        .unwrap();
        assert!(reply.contains("not_data_channel"), "got: {reply}");

        data.send(Message::Text(
            r#"{"type":"signal","payload":{"to_device_id":"device-a","data":{"type":"offer","sdp":"x"}}}"#.into(),
        ))
        .await
        .unwrap();
        let reply = tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(Ok(Message::Text(text))) = data.next().await {
                if text.contains("not_control_channel") {
                    return text;
                }
            }
            String::new()
        })
        .await
        .unwrap();
        assert!(reply.contains("not_control_channel"), "got: {reply}");
    }

    /// A deposit-status request reports the durable mailbox row by message id;
    /// this is the outbox recovery path when the ACK itself is lost/delayed.
    #[tokio::test]
    async fn mailbox_deposit_status_over_websocket() {
        use futures::{SinkExt, StreamExt};
        use tokio_tungstenite::connect_async;
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        use tokio_tungstenite::tungstenite::Message;

        std::env::set_var("JWT_SECRET", "test-secret");
        let state = Arc::new(test_state());
        seed_account(&state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            axum::serve(listener, app(state)).await.unwrap();
        });
        tokio::time::sleep(Duration::from_millis(100)).await;

        let token = make_token("user-1", "device-a");
        let mut request = format!("ws://127.0.0.1:{port}/v1/signaling")
            .into_client_request()
            .unwrap();
        request.headers_mut().insert(
            axum::http::header::AUTHORIZATION,
            axum::http::HeaderValue::from_str(&format!("Bearer {token}")).unwrap(),
        );
        let (mut ws, _) = connect_async(request).await.unwrap();
        ws.send(Message::Text(
            r#"{"type":"join","payload":{"room_id":"user-1"}}"#.into(),
        ))
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;

        async fn read_kind(
            ws: &mut tokio_tungstenite::WebSocketStream<
                tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
            >,
            kind: &str,
        ) -> String {
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                if text.contains(kind) {
                    return text;
                }
            }
            String::new()
        }

        // Not deposited yet: explicit false.
        ws.send(Message::Text(
            r#"{"type":"mailbox_deposit_status","payload":{"message_id":"m-status"}}"#.into(),
        ))
        .await
        .unwrap();
        let not_yet = read_kind(&mut ws, "mailbox_deposit_status").await;
        assert!(not_yet.contains(r#""stored":false"#), "got: {not_yet}");

        // Deposit, then the same id is reported stored.
        ws.send(Message::Text(
            r#"{"type":"mailbox_deposit","payload":{"to_device_id":"","ciphertext":"c","nonce":"n","message_id":"m-status"}}"#.into(),
        ))
        .await
        .unwrap();
        let ack = read_kind(&mut ws, "mailbox_deposit_ack").await;
        assert!(ack.contains(r#""ok":true"#), "got: {ack}");

        ws.send(Message::Text(
            r#"{"type":"mailbox_deposit_status","payload":{"message_id":"m-status"}}"#.into(),
        ))
        .await
        .unwrap();
        let stored = read_kind(&mut ws, "mailbox_deposit_status").await;
        assert!(stored.contains(r#""stored":true"#), "got: {stored}");
    }

    /// MailboxDeposit is rejected (ok=false) when the sender never joined the
    /// room, and when the target device is not in the room.
    #[tokio::test]
    async fn mailbox_deposit_ack_rejected_over_websocket() {
        use futures::{SinkExt, StreamExt};
        use tokio_tungstenite::connect_async;
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        use tokio_tungstenite::tungstenite::Message;

        std::env::set_var("JWT_SECRET", "test-secret");
        let state = Arc::new(test_state());
        seed_account(&state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            axum::serve(listener, app(state)).await.unwrap();
        });
        tokio::time::sleep(Duration::from_millis(100)).await;

        async fn connect(
            port: u16,
            token: &str,
        ) -> tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>
        {
            let mut request = format!("ws://127.0.0.1:{port}/v1/signaling")
                .into_client_request()
                .unwrap();
            request.headers_mut().insert(
                axum::http::header::AUTHORIZATION,
                axum::http::HeaderValue::from_str(&format!("Bearer {token}")).unwrap(),
            );
            let (ws, _) = connect_async(request).await.unwrap();
            ws
        }

        let token_a = make_token("user-1", "device-a");
        let mut a = connect(port, &token_a).await;

        // 1) Deposit before joining → rejected.
        a.send(Message::Text(
            r#"{"type":"mailbox_deposit","payload":{"to_device_id":"device-b","ciphertext":"c","nonce":"n","message_id":"m-not-joined"}}"#.into(),
        ))
        .await
        .unwrap();
        let ack = tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(Ok(Message::Text(text))) = a.next().await {
                if text.contains("mailbox_deposit_ack") {
                    return text;
                }
            }
            String::new()
        })
        .await
        .unwrap();
        assert!(ack.contains(r#""ok":false"#), "deposit before join must be rejected, got: {ack}");
        assert!(ack.contains(r#""id":"m-not-joined""#), "got: {ack}");

        // 2) Joined, but the target device is not in the room → rejected.
        a.send(Message::Text(
            r#"{"type":"join","payload":{"room_id":"user-1"}}"#.into(),
        ))
        .await
        .unwrap();
        a.send(Message::Text(
            r#"{"type":"mailbox_deposit","payload":{"to_device_id":"ghost-device","ciphertext":"c","nonce":"n","message_id":"m-ghost"}}"#.into(),
        ))
        .await
        .unwrap();
        let ack = tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(Ok(Message::Text(text))) = a.next().await {
                if text.contains("mailbox_deposit_ack") && text.contains("m-ghost") {
                    return text;
                }
            }
            String::new()
        })
        .await
        .unwrap();
        assert!(ack.contains(r#""ok":false"#), "deposit to unknown device must be rejected, got: {ack}");
        assert!(ack.contains("not in room"), "got: {ack}");
    }

    /// A successful Join is answered by a `ServerHello` capability handshake
    /// carrying the relay's protocol version (>= 2 = mailbox deposit acks).
    #[tokio::test]
    async fn join_receives_server_hello() {
        use futures::{SinkExt, StreamExt};
        use tokio_tungstenite::connect_async;
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        use tokio_tungstenite::tungstenite::Message;

        std::env::set_var("JWT_SECRET", "test-secret");
        let state = Arc::new(test_state());
        seed_account(&state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            axum::serve(listener, app(state)).await.unwrap();
        });
        tokio::time::sleep(Duration::from_millis(100)).await;

        let token_a = make_token("user-1", "device-a");
        let mut request = format!("ws://127.0.0.1:{port}/v1/signaling")
            .into_client_request()
            .unwrap();
        request.headers_mut().insert(
            axum::http::header::AUTHORIZATION,
            axum::http::HeaderValue::from_str(&format!("Bearer {token_a}")).unwrap(),
        );
        let (mut a, _) = connect_async(request).await.unwrap();

        a.send(Message::Text(
            r#"{"type":"join","payload":{"room_id":"user-1"}}"#.into(),
        ))
        .await
        .unwrap();

        let hello = tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(Ok(Message::Text(text))) = a.next().await {
                if text.contains("server_hello") {
                    return text;
                }
            }
            String::new()
        })
        .await
        .unwrap();
        let protocol: u32 = hello
            .split(r#""protocol":"#)
            .nth(1)
            .and_then(|rest| rest.trim_start_matches('"').split(|c: char| !c.is_ascii_digit()).next())
            .and_then(|n| n.parse().ok())
            .unwrap_or(0);
        assert!(
            protocol >= 2,
            "join must be answered by server_hello with protocol >= 2, got: {hello}"
        );
    }

    /// An empty mailbox must still be answered: the Join-time catch-up and an
    /// explicit MailboxPoll both send a `MailboxBatch` with `messages: []`, so
    /// the client can tell "no new messages" apart from "no answer yet".
    #[tokio::test]
    async fn empty_mailbox_poll_returns_empty_batch() {
        use futures::{SinkExt, StreamExt};
        use tokio_tungstenite::connect_async;
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        use tokio_tungstenite::tungstenite::Message;

        std::env::set_var("JWT_SECRET", "test-secret");
        let state = Arc::new(test_state());
        seed_account(&state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            axum::serve(listener, app(state)).await.unwrap();
        });
        tokio::time::sleep(Duration::from_millis(100)).await;

        let token_a = make_token("user-1", "device-a");
        let mut request = format!("ws://127.0.0.1:{port}/v1/signaling")
            .into_client_request()
            .unwrap();
        request.headers_mut().insert(
            axum::http::header::AUTHORIZATION,
            axum::http::HeaderValue::from_str(&format!("Bearer {token_a}")).unwrap(),
        );
        let (mut a, _) = connect_async(request).await.unwrap();

        a.send(Message::Text(
            r#"{"type":"join","payload":{"room_id":"user-1"}}"#.into(),
        ))
        .await
        .unwrap();

        // First connection with an empty mailbox: the Join-time catch-up is an
        // empty batch, not silence.
        let join_batch = tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(Ok(Message::Text(text))) = a.next().await {
                if text.contains("mailbox_batch") {
                    return text;
                }
            }
            String::new()
        })
        .await
        .unwrap();
        assert!(
            join_batch.contains(r#""messages":[]"#),
            "join with an empty mailbox must deliver an empty batch, got: {join_batch}"
        );

        // An explicit poll of the still-empty mailbox is answered too.
        a.send(Message::Text(
            r#"{"type":"mailbox_poll","payload":{"max_count":100}}"#.into(),
        ))
        .await
        .unwrap();
        let poll_batch = tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(Ok(Message::Text(text))) = a.next().await {
                if text.contains("mailbox_batch") {
                    return text;
                }
            }
            String::new()
        })
        .await
        .unwrap();
        assert!(
            poll_batch.contains(r#""messages":[]"#),
            "empty mailbox poll must return an empty batch, got: {poll_batch}"
        );
    }

    // ── Storage quota / order API ──────────────────────────────────────────

    /// Minimal HTTP client over the in-process router (no TCP listener).
    async fn http_json(
        state: Arc<AppState>,
        method: &str,
        uri: &str,
        token: Option<&str>,
        body: Option<serde_json::Value>,
    ) -> (StatusCode, serde_json::Value) {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt as _;
        let mut builder = Request::builder().method(method).uri(uri);
        if let Some(t) = token {
            builder = builder.header("Authorization", format!("Bearer {t}"));
        }
        let req = match body {
            Some(b) => builder
                .header("Content-Type", "application/json")
                .body(Body::from(serde_json::to_vec(&b).unwrap()))
                .unwrap(),
            None => builder.body(Body::empty()).unwrap(),
        };
        let resp = app(state).oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json = if bytes.is_empty() {
            serde_json::Value::Null
        } else {
            // Error responses are plain text (StatusCode, String); keep them
            // as a string so status assertions can still run.
            serde_json::from_slice(&bytes)
                .unwrap_or_else(|_| serde_json::Value::String(String::from_utf8_lossy(&bytes).into_owned()))
        };
        (status, json)
    }

    #[tokio::test]
    async fn storage_endpoint_reports_usage_and_default_quota() {
        std::env::set_var("JWT_SECRET", "test-secret");
        let state = Arc::new(test_state());
        seed_account(&state);
        let token = state.auth.issue_device_token("user-1", "device-a").unwrap();

        // 5 (ciphertext) + 1 (nonce) bytes in the account archive.
        state
            .mailboxes
            .deposit(
                "user-1",
                "device-a",
                mailbox::ACCOUNT_LEVEL_TARGET,
                "aaaaa".into(),
                "n".into(),
                None,
                None,
                1 << 30,
                None,
                None,
            )
            .unwrap();

        let (status, json) = http_json(state.clone(), "GET", "/api/storage", Some(&token), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json["used_bytes"], 6);
        assert_eq!(json["quota_bytes"], 1i64 << 30);
        assert_eq!(json["plan_id"], "free");
        assert!(json["expires_at"].is_null());

        // The plan table is served to logged-in users.
        let (status, json) = http_json(state.clone(), "GET", "/api/plans", Some(&token), None).await;
        assert_eq!(status, StatusCode::OK);
        let plans = json.as_array().unwrap();
        assert_eq!(plans.len(), 4);
        assert!(plans
            .iter()
            .any(|p| p["id"] == "plus" && p["quota_bytes"] == 10i64 << 30));

        // Unauthenticated requests are rejected.
        let (status, _) = http_json(state.clone(), "GET", "/api/storage", None, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn bearer_endpoints_reject_removed_devices_and_tokens_are_long_lived() {
        std::env::set_var("JWT_SECRET", "test-secret");
        let state = Arc::new(test_state());
        seed_account(&state);
        let token = state.auth.issue_device_token("user-1", "device-a").unwrap();

        // Zotero-style: the token itself is effectively permanent (~100y)…
        let claims = decode_token(&token).unwrap();
        assert!(
            claims.exp as i64 - chrono::Utc::now().timestamp() > 10 * 365 * 24 * 3600,
            "device token should be long-lived; revocation, not expiry, is the control"
        );
        // …and a registered device's token works on HTTP APIs.
        let (status, _) = http_json(state.clone(), "GET", "/api/devices", Some(&token), None).await;
        assert_eq!(status, StatusCode::OK);

        // Once the device is removed, the still-valid token must stop working
        // everywhere, not just on the websocket connect path.
        assert!(state.db.delete_device("user-1", "device-a"));
        let (status, _) = http_json(state.clone(), "GET", "/api/devices", Some(&token), None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, _) = http_json(state.clone(), "GET", "/api/storage", Some(&token), None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn storage_order_creation_is_idempotent() {
        std::env::set_var("JWT_SECRET", "test-secret");
        let mut state = test_state();
        state.payment_info = "pay to alipay 158xxxx, note order id".to_string();
        let state = Arc::new(state);
        seed_account(&state);
        let token = state.auth.issue_device_token("user-1", "device-a").unwrap();

        let body = serde_json::json!({"plan_id": "plus", "period": "month"});
        let (status, first) =
            http_json(state.clone(), "POST", "/api/storage/orders", Some(&token), Some(body.clone())).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(first["amount_cny"], 6.0);
        assert_eq!(first["status"], "pending");
        assert_eq!(first["duration_days"], 30);
        assert_eq!(first["payment_info"], "pay to alipay 158xxxx, note order id");

        // A second application returns the same pending order, not a new one.
        let (status, second) =
            http_json(state.clone(), "POST", "/api/storage/orders", Some(&token), Some(body)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(second["order_id"], first["order_id"]);

        // The user sees exactly one order; a pending order carries the
        // payment instructions so the client can re-show them at any time.
        let (status, orders) =
            http_json(state.clone(), "GET", "/api/storage/orders", Some(&token), None).await;
        assert_eq!(status, StatusCode::OK);
        let orders = orders.as_array().unwrap();
        assert_eq!(orders.len(), 1);
        assert_eq!(orders[0]["id"], first["order_id"]);
        assert_eq!(orders[0]["payment_info"], "pay to alipay 158xxxx, note order id");

        // Applying for a DIFFERENT plan/period cancels the stale pending
        // order and returns a fresh one reflecting the new selection.
        let (status, third) = http_json(
            state.clone(),
            "POST",
            "/api/storage/orders",
            Some(&token),
            Some(serde_json::json!({"plan_id": "pro", "period": "year"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_ne!(third["order_id"], first["order_id"]);
        assert_eq!(third["plan_id"], "pro");
        assert_eq!(third["amount_cny"], 150.0);
        let (_, orders) =
            http_json(state.clone(), "GET", "/api/storage/orders", Some(&token), None).await;
        let orders = orders.as_array().unwrap();
        assert_eq!(orders.len(), 2);
        let old = orders.iter().find(|o| o["id"] == first["order_id"]).unwrap();
        assert_eq!(old["status"], "cancelled");
        // Non-pending orders never expose the payment instructions.
        assert_eq!(old["payment_info"], "");
        let current = orders.iter().find(|o| o["id"] == third["order_id"]).unwrap();
        assert_eq!(current["payment_info"], "pay to alipay 158xxxx, note order id");

        // Unknown plan / bad period are rejected.
        let (status, _) = http_json(
            state.clone(),
            "POST",
            "/api/storage/orders",
            Some(&token),
            Some(serde_json::json!({"plan_id": "nope", "period": "month"})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _) = http_json(
            state.clone(),
            "POST",
            "/api/storage/orders",
            Some(&token),
            Some(serde_json::json!({"plan_id": "pro", "period": "decade"})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn admin_confirm_activates_quota_stacks_renewals_and_expiry_falls_back() {
        std::env::set_var("JWT_SECRET", "test-secret");
        let mut state = test_state();
        state.admin_token = Some("test-admin-token".to_string());
        state.payment_info = "pay to alipay 158xxxx, note order id".to_string();
        let state = Arc::new(state);
        seed_account(&state);
        let token = state.auth.issue_device_token("user-1", "device-a").unwrap();
        let order_body = serde_json::json!({"plan_id": "plus", "period": "month"});

        let (status, order) =
            http_json(state.clone(), "POST", "/api/storage/orders", Some(&token), Some(order_body.clone())).await;
        assert_eq!(status, StatusCode::OK);
        let order_id = order["order_id"].as_str().unwrap().to_string();

        // The admin sees the pending order.
        let (status, orders) = http_json(
            state.clone(),
            "GET",
            "/api/admin/orders?status=pending",
            Some("test-admin-token"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(orders.as_array().unwrap().len(), 1);

        // Confirm activates the quota with an expiry ~30 days out.
        let (status, confirmed) = http_json(
            state.clone(),
            "POST",
            &format!("/api/admin/orders/{order_id}/confirm"),
            Some("test-admin-token"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(confirmed["status"], "paid");
        let (status, storage) = http_json(state.clone(), "GET", "/api/storage", Some(&token), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(storage["quota_bytes"], 10i64 << 30);
        assert_eq!(storage["plan_id"], "plus");
        let expiry = chrono::DateTime::parse_from_rfc3339(storage["expires_at"].as_str().unwrap()).unwrap();
        let days = (expiry.timestamp() - chrono::Utc::now().timestamp()) / 86400;
        assert!((29..=30).contains(&days), "expiry should be ~30 days out, got {days}");

        // Once paid, the order no longer exposes payment instructions.
        let (status, orders) =
            http_json(state.clone(), "GET", "/api/storage/orders", Some(&token), None).await;
        assert_eq!(status, StatusCode::OK);
        let orders = orders.as_array().unwrap();
        let paid = orders.iter().find(|o| o["id"] == order_id).unwrap();
        assert_eq!(paid["status"], "paid");
        assert_eq!(paid["payment_info"], "");

        // Re-confirming a paid order is a conflict.
        let (status, _) = http_json(
            state.clone(),
            "POST",
            &format!("/api/admin/orders/{order_id}/confirm"),
            Some("test-admin-token"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);

        // Renewing while the subscription is live stacks onto the old expiry.
        let (_, order2) =
            http_json(state.clone(), "POST", "/api/storage/orders", Some(&token), Some(order_body)).await;
        let order2_id = order2["order_id"].as_str().unwrap().to_string();
        assert_ne!(order2_id, order_id);
        let (status, _) = http_json(
            state.clone(),
            "POST",
            &format!("/api/admin/orders/{order2_id}/confirm"),
            Some("test-admin-token"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (_, storage2) = http_json(state.clone(), "GET", "/api/storage", Some(&token), None).await;
        let expiry2 =
            chrono::DateTime::parse_from_rfc3339(storage2["expires_at"].as_str().unwrap()).unwrap();
        let stacked = (expiry2.timestamp() - expiry.timestamp()) / 86400;
        assert!((29..=30).contains(&stacked), "renewal must stack ~30 days, got {stacked}");

        // Once the subscription lapses the effective quota falls back to the
        // default (existing data is kept; only new writes are rejected).
        state
            .db
            .set_user_quota("user-1", Some(10i64 << 30), Some("2020-01-01T00:00:00Z".to_string()))
            .unwrap();
        let (status, storage3) = http_json(state.clone(), "GET", "/api/storage", Some(&token), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(storage3["quota_bytes"], 1i64 << 30);
        assert_eq!(storage3["plan_id"], "free");
    }

    #[tokio::test]
    async fn admin_endpoints_require_configured_token() {
        std::env::set_var("JWT_SECRET", "test-secret");
        // No RELAY_ADMIN_TOKEN configured → admin routes are hidden (404).
        let state = Arc::new(test_state());
        let (status, _) = http_json(state.clone(), "GET", "/api/admin/users", Some("anything"), None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Configured: missing or wrong bearer → 401; correct → 200.
        let mut state = test_state();
        state.admin_token = Some("test-admin-token".to_string());
        let state = Arc::new(state);
        let (status, _) = http_json(state.clone(), "GET", "/api/admin/users", None, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, _) = http_json(state.clone(), "GET", "/api/admin/users", Some("wrong"), None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, users) =
            http_json(state.clone(), "GET", "/api/admin/users", Some("test-admin-token"), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(users.as_array().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn admin_e2ee_rollout_reports_migration_readiness() {
        use base64::Engine as _;
        std::env::set_var("JWT_SECRET", "test-secret");
        let mut state = test_state();
        state.admin_token = Some("test-admin-token".to_string());
        let state = Arc::new(state);
        let b64 = |n: usize| base64::engine::general_purpose::STANDARD.encode(vec![7u8; n]);
        let recovery = e2ee::RecoveryKeyWrap {
            version: 1,
            salt: b64(16),
            nonce: b64(12),
            ciphertext: b64(48),
        };
        let device_wrap = e2ee::DeviceKeyWrap {
            version: 1,
            ephemeral_public: b64(32),
            nonce: b64(12),
            ciphertext: b64(48),
        };
        for (id, email, active) in [
            ("legacy-user", "legacy@example.com", None),
            ("active-user", "active@example.com", Some(true)),
            ("pending-user", "pending@example.com", Some(false)),
        ] {
            state.db.create_user(id, email, "hash", "legacy-sync-key").unwrap();
            let device_id = format!("{id}-device");
            state.db.register_device(id, &device_id, "A").unwrap();
            if let Some(active) = active {
                state.db.clear_user_sync_key(id).unwrap();
                state
                    .e2ee
                    .bootstrap(
                        id,
                        &device_id,
                        &b64(32),
                        1,
                        "fp",
                        &recovery,
                        &device_wrap,
                    )
                    .unwrap();
                if active {
                    state.e2ee.activate(id).unwrap();
                }
            }
        }
        // An unapproved device on an E2EE account is visible to the operator.
        state
            .db
            .register_device("active-user", "active-user-old-device", "Old")
            .unwrap();
        let (status, report) = http_json(
            state.clone(),
            "GET",
            "/api/admin/e2ee/rollout",
            Some("test-admin-token"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(report["accounts_total"], 3);
        assert_eq!(report["e2ee_active"], 1);
        assert_eq!(report["e2ee_pending"], 1);
        assert_eq!(report["legacy_accounts"], 1);
        assert_eq!(report["legacy_sync_keys"], 1);
        assert_eq!(report["unapproved_e2ee_devices"], 1);
        assert_eq!(report["ready_for_cutover"], false);
        let legacy = report["legacy"].as_array().unwrap();
        assert_eq!(legacy.len(), 1);
        assert_eq!(legacy[0]["user_id"], "legacy-user");
        assert_eq!(legacy[0]["has_legacy_sync_key"], true);

        // Once every legacy account bootstraps and all pending accounts
        // activate, cutover readiness flips to true.
        state.db.clear_user_sync_key("legacy-user").unwrap();
        state
            .e2ee
            .bootstrap(
                "legacy-user",
                "legacy-user-device",
                &b64(32),
                1,
                "fp",
                &recovery,
                &device_wrap,
            )
            .unwrap();
        state.e2ee.activate("legacy-user").unwrap();
        state.e2ee.activate("pending-user").unwrap();
        assert!(
            state
                .db
                .delete_device("active-user", "active-user-old-device"),
            "the stale device must be removable by the operator"
        );
        let (status, report) = http_json(
            state.clone(),
            "GET",
            "/api/admin/e2ee/rollout",
            Some("test-admin-token"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(report["e2ee_active"], 3);
        assert_eq!(report["e2ee_pending"], 0);
        assert_eq!(report["legacy_accounts"], 0);
        assert_eq!(report["unapproved_e2ee_devices"], 0);
        assert_eq!(report["ready_for_cutover"], true);
    }

    // ── 支付宝在线支付 ─────────────────────────────────────────────────────

    /// POST form-urlencoded via the in-process router; returns status + body text.
    async fn http_form(
        state: Arc<AppState>,
        uri: &str,
        params: &std::collections::BTreeMap<String, String>,
    ) -> (StatusCode, String) {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt as _;
        let body = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(params.iter())
            .finish();
        let req = Request::builder()
            .method("POST")
            .uri(uri)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(Body::from(body))
            .unwrap();
        let resp = app(state).oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    /// GET 纯文本/HTML via the in-process router.
    async fn http_get_text(state: Arc<AppState>, uri: &str) -> (StatusCode, String) {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt as _;
        let req = Request::builder().method("GET").uri(uri).body(Body::empty()).unwrap();
        let resp = app(state).oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    /// 测试用配置：商户密钥对（下单签名）与"支付宝"密钥对（回调验签）分开生成，
    /// 贴近真实双方各持一把私钥的模型。返回 (relay 侧配置, 模拟支付宝持有的私钥)。
    fn test_pay() -> (pay::AlipayConfig, rsa::RsaPrivateKey) {
        let mut rng = rand::thread_rng();
        let merchant_priv = rsa::RsaPrivateKey::new(&mut rng, 2048).unwrap();
        let alipay_priv = rsa::RsaPrivateKey::new(&mut rng, 2048).unwrap();
        let cfg = pay::AlipayConfig {
            app_id: "test-app-id".to_string(),
            private_key: merchant_priv,
            alipay_public_key: rsa::RsaPublicKey::from(&alipay_priv),
            gateway: "https://openapi.alipay.com/gateway.do".to_string(),
        };
        (cfg, alipay_priv)
    }

    fn alipay_state(cfg: pay::AlipayConfig) -> Arc<AppState> {
        let mut state = test_state();
        state.alipay = Some(cfg);
        state.alipay_public_base = Some("https://relay.example.com".to_string());
        Arc::new(state)
    }

    /// 构造并签名一份 notify 表单（用模拟支付宝的私钥签）。
    fn signed_notify(
        alipay_private_key: &rsa::RsaPrivateKey,
        out_trade_no: &str,
        total_amount: &str,
        app_id: &str,
    ) -> std::collections::BTreeMap<String, String> {
        let mut params = std::collections::BTreeMap::new();
        params.insert("app_id".to_string(), app_id.to_string());
        params.insert("out_trade_no".to_string(), out_trade_no.to_string());
        params.insert("total_amount".to_string(), total_amount.to_string());
        params.insert("trade_no".to_string(), "2026102000123456".to_string());
        params.insert("trade_status".to_string(), "TRADE_SUCCESS".to_string());
        params.insert("sign_type".to_string(), "RSA2".to_string());
        params.insert("gmt_payment".to_string(), "2026-10-20 12:00:00".to_string());
        let sign = pay::rsa2_sign(&params, alipay_private_key);
        params.insert("sign".to_string(), sign);
        params
    }

    #[test]
    fn rsa2_sign_verify_roundtrip() {
        let mut rng = rand::thread_rng();
        let priv_key = rsa::RsaPrivateKey::new(&mut rng, 2048).unwrap();
        let pub_key = rsa::RsaPublicKey::from(&priv_key);
        let mut params = std::collections::BTreeMap::new();
        params.insert("b".to_string(), "2".to_string());
        params.insert("a".to_string(), "值一".to_string());
        params.insert("empty".to_string(), String::new());
        params.insert("sign".to_string(), "should-be-excluded".to_string());
        let sign = pay::rsa2_sign(&params, &priv_key);
        assert!(pay::rsa2_verify(&params, &sign, &pub_key));
        // 篡改任一参数后验签必须失败。
        let mut tampered = params.clone();
        tampered.insert("a".to_string(), "值二".to_string());
        assert!(!pay::rsa2_verify(&tampered, &sign, &pub_key));
        // 换一把公钥验签也必须失败。
        let other = rsa::RsaPrivateKey::new(&mut rng, 2048).unwrap();
        assert!(!pay::rsa2_verify(&params, &sign, &rsa::RsaPublicKey::from(&other)));
    }

    #[test]
    fn private_key_accepts_pem_and_bare_base64_pkcs8_and_pkcs1() {
        use rsa::pkcs1::EncodeRsaPrivateKey;
        use rsa::pkcs8::EncodePrivateKey;
        use rsa::pkcs8::LineEnding;
        let mut rng = rand::thread_rng();
        let key = rsa::RsaPrivateKey::new(&mut rng, 2048).unwrap();
        let pkcs8_pem = key.to_pkcs8_pem(LineEnding::LF).unwrap();
        assert!(pay::parse_private_key(&pkcs8_pem).is_ok());
        let pkcs1_pem = key.to_pkcs1_pem(LineEnding::LF).unwrap();
        assert!(pay::parse_private_key(&pkcs1_pem).is_ok());
        // 去头尾的裸 base64（支付宝密钥工具复制的常见形态）。
        let bare: String = pkcs8_pem
            .lines()
            .filter(|l| !l.contains("BEGIN") && !l.contains("END"))
            .collect();
        assert!(pay::parse_private_key(&bare).is_ok());
        let bare_pkcs1: String = pkcs1_pem
            .lines()
            .filter(|l| !l.contains("BEGIN") && !l.contains("END"))
            .collect();
        assert!(pay::parse_private_key(&bare_pkcs1).is_ok());
        assert!(pay::parse_private_key("not-a-key").is_err());
    }

    #[tokio::test]
    async fn remote_lease_http_requires_auth_and_hands_off_cursor() {
        std::env::set_var("JWT_SECRET", "test-secret");
        let state = Arc::new(test_state());
        seed_account(&state);
        let token_a = state.auth.issue_device_token("user-1", "device-a").unwrap();
        let token_b = state.auth.issue_device_token("user-1", "device-b").unwrap();

        let (status, _) = http_json(
            state.clone(),
            "GET",
            "/api/remote/lease?channel=weixin",
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        let (status, body) = http_json(
            state.clone(),
            "POST",
            "/api/remote/lease/acquire",
            Some(&token_a),
            Some(serde_json::json!({"channel":"weixin","cursor":"cursor-a"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["granted"], true);
        assert_eq!(body["lease"]["cursor"], "cursor-a");
        let epoch_a = body["lease"]["epoch"].as_u64().unwrap();

        let (status, body) = http_json(
            state.clone(),
            "POST",
            "/api/remote/lease/acquire",
            Some(&token_b),
            Some(serde_json::json!({"channel":"weixin","cursor":"stale-b"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["granted"], false);

        let (status, _) = http_json(
            state.clone(),
            "POST",
            "/api/remote/lease/release",
            Some(&token_a),
            Some(serde_json::json!({"channel":"weixin"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        let (status, body) = http_json(
            state.clone(),
            "POST",
            "/api/remote/lease/acquire",
            Some(&token_b),
            Some(serde_json::json!({"channel":"weixin","cursor":"stale-b"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["granted"], true);
        assert_eq!(body["lease"]["cursor"], "cursor-a");
        let epoch_b = body["lease"]["epoch"].as_u64().unwrap();
        assert!(epoch_b > epoch_a);

        let (status, body) = http_json(
            state.clone(),
            "POST",
            "/api/remote/lease/renew",
            Some(&token_b),
            Some(serde_json::json!({"channel":"weixin","epoch":epoch_b,"cursor":"cursor-b"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["granted"], true);
        assert_eq!(body["lease"]["cursor"], "cursor-b");
    }

    #[tokio::test]
    async fn alipay_notify_happy_path_and_repeat_is_idempotent() {
        std::env::set_var("JWT_SECRET", "test-secret");
        let (cfg, alipay_priv) = test_pay();
        let state = alipay_state(cfg);
        seed_account(&state);
        let token = state.auth.issue_device_token("user-1", "device-a").unwrap();

        // 下单（channel=alipay）→ 响应带 pay_url。
        let (status, order) = http_json(
            state.clone(),
            "POST",
            "/api/storage/orders",
            Some(&token),
            Some(serde_json::json!({"plan_id": "plus", "period": "month", "channel": "alipay"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let order_id = order["order_id"].as_str().unwrap().to_string();
        assert_eq!(
            order["pay_url"].as_str().unwrap(),
            format!("https://relay.example.com/pay/{order_id}")
        );

        // 模拟支付宝回调 → success，配额激活。
        let params = signed_notify(&alipay_priv, &order_id, "6.00", "test-app-id");
        let (status, body) = http_form(state.clone(), "/api/pay/alipay/notify", &params).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, "success");
        let paid = state.db.get_order(&order_id).unwrap();
        assert_eq!(paid.status, db::OrderStatus::Paid);
        assert_eq!(paid.trade_no.as_deref(), Some("2026102000123456"));
        let (quota, expires_at) = state.db.get_user_quota("user-1").unwrap();
        assert_eq!(quota, Some(10i64 << 30));
        let first_expiry = expires_at.unwrap();

        // 重复回调幂等：仍 success，配额不重复叠加（到期时间不变）。
        let (status, body) = http_form(state.clone(), "/api/pay/alipay/notify", &params).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, "success");
        let (_, expires_at2) = state.db.get_user_quota("user-1").unwrap();
        assert_eq!(expires_at2, Some(first_expiry));
    }

    #[tokio::test]
    async fn alipay_notify_rejects_tampered_requests() {
        std::env::set_var("JWT_SECRET", "test-secret");
        let (cfg, alipay_priv) = test_pay();
        let merchant_priv = cfg.private_key.clone();
        let state = alipay_state(cfg);
        seed_account(&state);
        let token = state.auth.issue_device_token("user-1", "device-a").unwrap();
        let (_, order) = http_json(
            state.clone(),
            "POST",
            "/api/storage/orders",
            Some(&token),
            Some(serde_json::json!({"plan_id": "plus", "period": "month", "channel": "alipay"})),
        )
        .await;
        let order_id = order["order_id"].as_str().unwrap().to_string();

        // 1) 错签名（用商户私钥而非"支付宝"私钥签）→ fail。
        let mut params = std::collections::BTreeMap::new();
        params.insert("app_id".to_string(), "test-app-id".to_string());
        params.insert("out_trade_no".to_string(), order_id.clone());
        params.insert("total_amount".to_string(), "6.00".to_string());
        params.insert("trade_status".to_string(), "TRADE_SUCCESS".to_string());
        params.insert("sign_type".to_string(), "RSA2".to_string());
        let bad_sign = pay::rsa2_sign(&params, &merchant_priv);
        params.insert("sign".to_string(), bad_sign);
        let (status, body) = http_form(state.clone(), "/api/pay/alipay/notify", &params).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body, "fail");

        // 2) 签名正确但金额不对 → fail，订单保持 pending。
        let params = signed_notify(&alipay_priv, &order_id, "5.99", "test-app-id");
        let (status, body) = http_form(state.clone(), "/api/pay/alipay/notify", &params).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body, "fail");
        assert_eq!(state.db.get_order(&order_id).unwrap().status, db::OrderStatus::Pending);

        // 3) 签名正确但 app_id 不匹配 → fail。
        let params = signed_notify(&alipay_priv, &order_id, "6.00", "another-app");
        let (status, body) = http_form(state.clone(), "/api/pay/alipay/notify", &params).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body, "fail");
        assert_eq!(state.db.get_order(&order_id).unwrap().status, db::OrderStatus::Pending);

        // 4) 未知订单号 → fail。
        let params = signed_notify(&alipay_priv, "no-such-order", "6.00", "test-app-id");
        let (status, body) = http_form(state.clone(), "/api/pay/alipay/notify", &params).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body, "fail");
    }

    /// 资金安全：已取消的订单收到回调也必须履约（用户已付款），置回 Paid 并
    /// 记 admin_note。
    #[tokio::test]
    async fn alipay_notify_fulfills_cancelled_order() {
        std::env::set_var("JWT_SECRET", "test-secret");
        let (cfg, alipay_priv) = test_pay();
        let state = alipay_state(cfg);
        seed_account(&state);
        let token = state.auth.issue_device_token("user-1", "device-a").unwrap();
        let (_, order) = http_json(
            state.clone(),
            "POST",
            "/api/storage/orders",
            Some(&token),
            Some(serde_json::json!({"plan_id": "pro", "period": "year", "channel": "alipay"})),
        )
        .await;
        let order_id = order["order_id"].as_str().unwrap().to_string();
        state
            .db
            .update_order_status(
                &order_id,
                db::OrderStatus::Cancelled,
                None,
                Some("支付超时自动关闭".to_string()),
            )
            .unwrap();

        let params = signed_notify(&alipay_priv, &order_id, "150.00", "test-app-id");
        let (status, body) = http_form(state.clone(), "/api/pay/alipay/notify", &params).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, "success");
        let order = state.db.get_order(&order_id).unwrap();
        assert_eq!(order.status, db::OrderStatus::Paid);
        assert_eq!(order.admin_note.as_deref(), Some("逾期支付自动履约"));
        let (quota, _) = state.db.get_user_quota("user-1").unwrap();
        assert_eq!(quota, Some(50i64 << 30));
    }

    /// 支付页三种状态渲染 + 未知订单 404 + 无鉴权状态轮询。
    #[tokio::test]
    async fn pay_page_renders_each_order_state() {
        std::env::set_var("JWT_SECRET", "test-secret");
        let (cfg, _alipay_priv) = test_pay();
        let state = alipay_state(cfg);
        seed_account(&state);
        let token = state.auth.issue_device_token("user-1", "device-a").unwrap();
        let (_, order) = http_json(
            state.clone(),
            "POST",
            "/api/storage/orders",
            Some(&token),
            Some(serde_json::json!({"plan_id": "plus", "period": "month", "channel": "alipay"})),
        )
        .await;
        let order_id = order["order_id"].as_str().unwrap().to_string();

        // pending：自动 GET 跳收银台链接；账号打码。
        let (status, html) = http_get_text(state.clone(), &format!("/pay/{order_id}")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(html.contains(r#"id="go" class="btn" href="https://openapi.alipay.com/gateway.do?app_id="#));
        assert!(html.contains("alipay.trade.page.pay"));
        assert!(html.contains("FAST_INSTANT_TRADE_PAY"));
        assert!(html.contains("t***@example.com"));
        assert!(!html.contains("test@example.com"));

        // 从支付宝 return_url 回来（带 out_trade_no 查询参数）时订单可能还是
        // pending：必须渲染确认页轮询，而不是再次跳收银台。
        let (status, html) =
            http_get_text(state.clone(), &format!("/pay/{order_id}?out_trade_no={order_id}&trade_no=t1")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(html.contains("支付结果确认中"));
        assert!(html.contains(&format!("/api/storage/orders/{order_id}/status")));

        // 无鉴权的状态接口只返回 status；本人带 token 返回完整订单行。
        let (status, json) = http_json(
            state.clone(),
            "GET",
            &format!("/api/storage/orders/{order_id}/status"),
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json, serde_json::json!({"status": "pending"}));
        let (status, json) = http_json(
            state.clone(),
            "GET",
            &format!("/api/storage/orders/{order_id}/status"),
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json["id"], order_id);
        assert!(json["pay_url"].is_string());

        // paid：成功页。
        state
            .db
            .activate_order(&order_id, None, None)
            .unwrap();
        let (status, html) = http_get_text(state.clone(), &format!("/pay/{order_id}")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(html.contains("支付成功"));

        // cancelled：已关闭页。
        state
            .db
            .update_order_status(&order_id, db::OrderStatus::Cancelled, None, None)
            .unwrap();
        let (status, html) = http_get_text(state.clone(), &format!("/pay/{order_id}")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(html.contains("订单已关闭"));

        // 未知订单 → 404。
        let (status, _) = http_get_text(state.clone(), "/pay/no-such-order").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    /// pending 超过 30 分钟的订单访问支付页时惰性置为 Cancelled 并提示重新下单。
    #[tokio::test]
    async fn pay_page_lazily_cancels_expired_pending_order() {
        std::env::set_var("JWT_SECRET", "test-secret");
        let (cfg, _alipay_priv) = test_pay();
        let state = alipay_state(cfg);
        seed_account(&state);
        let old = (chrono::Utc::now() - chrono::Duration::minutes(31))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let order = db::Order {
            id: uuid::Uuid::new_v4().to_string(),
            user_id: "user-1".to_string(),
            plan_id: "plus".to_string(),
            quota_bytes: 10i64 << 30,
            duration_days: 30,
            amount_cny: 6.0,
            status: db::OrderStatus::Pending,
            created_at: old,
            paid_at: None,
            admin_note: None,
            channel: Some("alipay".to_string()),
            trade_no: None,
        };
        let order_id = order.id.clone();
        state.db.create_order(order).unwrap();

        let (status, html) = http_get_text(state.clone(), &format!("/pay/{order_id}")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(html.contains("订单已超时关闭"));
        assert_eq!(
            state.db.get_order(&order_id).unwrap().status,
            db::OrderStatus::Cancelled
        );
    }

    /// 未配置支付宝时：下单不返回 pay_url，行为与纯线下流程一致。
    #[tokio::test]
    async fn create_order_without_alipay_config_has_no_pay_url() {
        std::env::set_var("JWT_SECRET", "test-secret");
        let state = Arc::new(test_state());
        seed_account(&state);
        let token = state.auth.issue_device_token("user-1", "device-a").unwrap();
        let (status, order) = http_json(
            state.clone(),
            "POST",
            "/api/storage/orders",
            Some(&token),
            Some(serde_json::json!({"plan_id": "plus", "period": "month", "channel": "alipay"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(order["pay_url"].is_null());
        // 支付页仍可用，提示走线下转账。
        let order_id = order["order_id"].as_str().unwrap();
        let (status, html) = http_get_text(state.clone(), &format!("/pay/{order_id}")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(html.contains("线下转账"));
    }

    /// 回归：alipay.trade.page.pay 是页面跳转类请求，sign_type 必须参与签名
    ///（网关验签字符串包含 sign_type，与 API 调用/异步通知的规则不同）。
    /// 2026-10-20 生产实测：排除 sign_type 被网关判 invalid-signature。
    #[test]
    fn page_pay_sign_includes_sign_type() {
        let (cfg, _alipay_priv) = test_pay();
        let params = pay::page_pay_params(
            "order-1",
            "plus",
            6.0,
            &cfg,
            "https://relay.seekpath.com.cn",
        );
        let sign = params.get("sign").unwrap();
        let merchant_pub = rsa::RsaPublicKey::from(&cfg.private_key);
        // 含 sign_type 的验签串必须验证通过。
        let mut with_sign_type = params.clone();
        with_sign_type.remove("sign");
        assert!(
            pay::rsa2_verify_page_redirect(&with_sign_type, sign, &merchant_pub),
            "page.pay sign must verify over the canonical string INCLUDING sign_type"
        );
        // 而 API 规则（排除 sign_type）下必须验证失败，防止回退。
        assert!(
            !pay::rsa2_verify(&with_sign_type, sign, &merchant_pub),
            "page.pay sign must NOT verify when sign_type is excluded"
        );
    }

    /// 幂等标配：同一订单并发/重复履约只有第一次生效——第二次得到    /// AlreadyPaid，配额到期时间不再叠加（回调重发 + 管理员同时确认的场景）。
    #[tokio::test]
    async fn double_fulfillment_is_idempotent() {
        std::env::set_var("JWT_SECRET", "test-secret");
        let state = Arc::new(test_state());
        seed_account(&state);
        let order = db::Order {
            id: uuid::Uuid::new_v4().to_string(),
            user_id: "user-1".to_string(),
            plan_id: "plus".to_string(),
            quota_bytes: 10i64 << 30,
            duration_days: 30,
            amount_cny: 6.0,
            status: db::OrderStatus::Pending,
            created_at: now_iso(),
            paid_at: None,
            admin_note: None,
            channel: Some("alipay".to_string()),
            trade_no: None,
        };
        let order_id = order.id.clone();
        state.db.create_order(order).unwrap();

        let first = activate_order(&state, &order_id, Some("t1".to_string()), None).unwrap();
        assert!(matches!(first, db::Activation::Fulfilled(_)));
        let expiry1 = state.db.get_user_quota("user-1").unwrap().1.unwrap();

        // 第二次履约（重复回调）：AlreadyPaid，到期时间与交易号都不变。
        let second = activate_order(&state, &order_id, Some("t2".to_string()), None).unwrap();
        assert!(matches!(second, db::Activation::AlreadyPaid(_)));
        let expiry2 = state.db.get_user_quota("user-1").unwrap().1.unwrap();
        assert_eq!(expiry1, expiry2);
        assert_eq!(
            state.db.get_order(&order_id).unwrap().trade_no.as_deref(),
            Some("t1")
        );
    }

    /// 未配置 SMTP 时 /api/auth/code 不可用，密码登录的旧流程不受影响。
    #[tokio::test]
    async fn auth_code_endpoint_requires_mailer() {
        std::env::set_var("JWT_SECRET", "test-secret");
        let state = Arc::new(test_state());
        assert!(state.mailer.is_none(), "tests must not pick up real SMTP env");
        let (status, _) = http_json(
            state.clone(),
            "POST",
            "/api/auth/code",
            None,
            Some(serde_json::json!({ "email": "a@b.com" })),
        )
        .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);

        // 无验证码的旧流程注册仍然可用。
        let (status, _) = http_json(
            state.clone(),
            "POST",
            "/api/register",
            None,
            Some(serde_json::json!({ "email": "a@b.com", "password": "pw-123456" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }

    /// 验证码登录：已注册邮箱直接登录；未见过的邮箱持有效验证码隐式建号，
    /// 建号后无密码（密码登录不再适用，验证码登录仍可用）。
    #[tokio::test]
    async fn code_login_registers_passwordless_account() {
        std::env::set_var("JWT_SECRET", "test-secret");
        let state = Arc::new(test_state());
        // 测试环境无 SMTP：直接向验证码存储注入一枚有效验证码。
        let code = state.codes.issue("new@example.com").unwrap();
        let (status, json) = http_json(
            state.clone(),
            "POST",
            "/api/login",
            None,
            Some(serde_json::json!({
                "email": "new@example.com",
                "code": code,
                "device_id": "dev-1",
                "device_name": "D1"
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(json["access_token"].as_str().unwrap().len() > 10);
        let user = state.db.get_user_by_email("new@example.com").unwrap();
        assert!(user.password_hash.is_empty(), "code-registered account is passwordless");
        // 密码登录对无密码账号一律失败。
        let (status, _) = http_json(
            state.clone(),
            "POST",
            "/api/login",
            None,
            Some(serde_json::json!({
                "email": "new@example.com",
                "password": "whatever",
                "device_id": "dev-1",
                "device_name": "D1"
            })),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        // 验证码已消费：同一验证码不能二次登录。
        let (status, _) = http_json(
            state.clone(),
            "POST",
            "/api/login",
            None,
            Some(serde_json::json!({
                "email": "new@example.com",
                "code": state.codes.issue("x@y.com").unwrap(), // valid format, wrong email's code
                "device_id": "dev-1",
                "device_name": "D1"
            })),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    /// 密码登录时未知邮箱返回 404（客户端据此引导验证码注册），错误密码 401。
    #[tokio::test]
    async fn password_login_distinguishes_unknown_account() {
        std::env::set_var("JWT_SECRET", "test-secret");
        let state = Arc::new(test_state());
        let (status, _) = http_json(
            state.clone(),
            "POST",
            "/api/login",
            None,
            Some(serde_json::json!({
                "email": "ghost@example.com",
                "password": "pw",
                "device_id": "dev-1",
                "device_name": "D1"
            })),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    /// 设备归属冲突：其它账号名下的设备登录返回 409 + 脱敏归属邮箱；
    /// 带 transfer_device 重试后设备转移到新账号。
    #[tokio::test]
    async fn device_conflict_prompts_then_transfers() {
        std::env::set_var("JWT_SECRET", "test-secret");
        let state = Arc::new(test_state());
        for (email, pw) in [("a@example.com", "pw-a"), ("b@example.com", "pw-b")] {
            let (status, _) = http_json(
                state.clone(),
                "POST",
                "/api/register",
                None,
                Some(serde_json::json!({ "email": email, "password": pw })),
            )
            .await;
            assert_eq!(status, StatusCode::OK);
        }
        // 设备 dev-x 先登录账号 A。
        let (status, _) = http_json(
            state.clone(),
            "POST",
            "/api/login",
            None,
            Some(serde_json::json!({
                "email": "a@example.com", "password": "pw-a",
                "device_id": "dev-x", "device_name": "X"
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        // 同一设备登录账号 B → 409 + 脱敏归属邮箱，未确认前不转移。
        let (status, body) = http_json(
            state.clone(),
            "POST",
            "/api/login",
            None,
            Some(serde_json::json!({
                "email": "b@example.com", "password": "pw-b",
                "device_id": "dev-x", "device_name": "X"
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body, "device_conflict:a***@example.com");
        let b_id = state.db.get_user_by_email("b@example.com").unwrap().id;
        assert!(state.db.list_devices(&b_id).is_empty(), "no transfer before confirm");

        // 用户确认后带 transfer_device 重试 → 设备归到 B，A 的列表变空。
        let (status, _) = http_json(
            state.clone(),
            "POST",
            "/api/login",
            None,
            Some(serde_json::json!({
                "email": "b@example.com", "password": "pw-b",
                "device_id": "dev-x", "device_name": "X",
                "transfer_device": true
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(state.db.list_devices(&b_id).len(), 1);
        let a_id = state.db.get_user_by_email("a@example.com").unwrap().id;
        assert!(state.db.list_devices(&a_id).is_empty(), "device left the old account");
    }

    #[tokio::test]
    async fn e2ee_bootstrap_and_enrollment_api() {
        use base64::Engine as _;
        std::env::set_var("JWT_SECRET", "test-secret");
        let state = Arc::new(test_state());
        seed_account(&state);
        let token_a = auth::issue_test_token(&state.auth, "user-1", "device-a").unwrap();
        let token_b = auth::issue_test_token(&state.auth, "user-1", "device-b").unwrap();
        let b64 = |n: usize| base64::engine::general_purpose::STANDARD.encode(vec![5u8; n]);
        let recovery = serde_json::json!({
            "version": 1, "salt": b64(16), "nonce": b64(12), "ciphertext": b64(48)
        });
        let device_wrap = serde_json::json!({
            "version": 1, "ephemeral_public": b64(32), "nonce": b64(12), "ciphertext": b64(48)
        });
        let body = serde_json::json!({
            "key_version": 1,
            "fingerprint": "deadbeef",
            "device_public_key": b64(32),
            "recovery_wrap": recovery,
            "device_wrap": device_wrap,
        });
        let (status, _json) = http_json(
            state.clone(), "POST", "/api/e2ee/bootstrap", Some(&token_a), Some(body.clone()),
        ).await;
        assert_eq!(status, StatusCode::OK);
        assert!(state.db.get_user("user-1").unwrap().sync_key.is_empty());
        let (status, _json) = http_json(
            state.clone(), "POST", "/api/e2ee/bootstrap", Some(&token_a), Some(body),
        ).await;
        assert_eq!(status, StatusCode::CONFLICT);

        let (status, json) = http_json(
            state.clone(), "POST", "/api/e2ee/enroll/begin", Some(&token_b),
            Some(serde_json::json!({ "device_public_key": b64(32) })),
        ).await;
        assert_eq!(status, StatusCode::OK);
        let request_id = json["id"].as_str().unwrap().to_string();

        let (status, pending) = http_json(
            state.clone(), "GET", "/api/e2ee/enroll/pending", Some(&token_a), None,
        ).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(pending.as_array().unwrap().len(), 1);

        // An unapproved device cannot list/approve enrollment requests.
        let (status, _) = http_json(
            state.clone(), "GET", "/api/e2ee/enroll/pending", Some(&token_b), None,
        ).await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        let (status, _) = http_json(
            state.clone(), "POST", &format!("/api/e2ee/enroll/{request_id}/approve"),
            Some(&token_a),
            Some(serde_json::json!({ "device_wrap": device_wrap })),
        ).await;
        assert_eq!(status, StatusCode::OK);

        let (status, json) = http_json(
            state.clone(), "GET", &format!("/api/e2ee/enroll/{request_id}/status"),
            Some(&token_b), None,
        ).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json["status"], "approved");
        assert!(json["wrap"].is_object());
        let (status, bundle) = http_json(
            state.clone(), "GET", "/api/e2ee/key-bundle", Some(&token_b), None,
        ).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(bundle["account"]["state"], "pending");
        assert!(bundle["device_wrap"].is_object());
    }

    /// 注册与登录都规范化邮箱（trim+小写）：大小写差异不会分裂账号。
    #[tokio::test]
    async fn register_and_login_normalize_email() {
        std::env::set_var("JWT_SECRET", "test-secret");
        let state = Arc::new(test_state());
        let (status, _) = http_json(
            state.clone(),
            "POST",
            "/api/register",
            None,
            Some(serde_json::json!({ "email": "  NewUser@Example.COM ", "password": "pw-123456" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let user = state.db.get_user_by_email("newuser@example.com").unwrap();
        assert_eq!(user.email, "newuser@example.com");

        let (status, json) = http_json(
            state.clone(),
            "POST",
            "/api/login",
            None,
            Some(serde_json::json!({
                "email": "NEWUSER@example.com",
                "password": "pw-123456",
                "device_id": "dev-x",
                "device_name": "X"
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json["sync_key"], user.sync_key);
    }

    /// argon2id 哈希可验证；旧 sha256$ 格式仍能验证且被识别为 legacy。
    #[test]
    fn password_hash_argon2_and_legacy() {
        let fresh = auth::hash_password("s3cret").unwrap();
        assert!(!auth::is_legacy_hash(&fresh));
        auth::verify_password("s3cret", &fresh).unwrap();
        assert!(auth::verify_password("wrong", &fresh).is_err());

        // 手工构造旧格式（与历史 hash_password 相同参数）。
        let legacy = {
            use sha2::Digest as _;
            let salt = [7u8; 16];
            let hash = (1..100_000u32).fold(
                sha2::Sha256::digest([salt.as_slice(), b"s3cret".as_slice()].concat()).to_vec(),
                |digest, _| sha2::Sha256::digest(&digest).to_vec(),
            );
            use base64::Engine as _;
            let b64 = base64::engine::general_purpose::STANDARD;
            format!("sha256$100000${}${}", b64.encode(salt), b64.encode(hash))
        };
        assert!(auth::is_legacy_hash(&legacy));
        auth::verify_password("s3cret", &legacy).unwrap();
        assert!(auth::verify_password("wrong", &legacy).is_err());
    }
    #[tokio::test]
    async fn e2ee_gc_keeps_legacy_mailbox_and_indexed_refs() {
        let state = Arc::new(test_state());
        seed_account(&state);
        seed_active_e2ee(&state);

        async fn put_object(state: &AppState, id: &str, bytes: &[u8]) {
            state.objects.put("user-1", id, bytes).await.unwrap();
            let digest = {
                use sha2::Digest as _;
                hex::encode(sha2::Sha256::digest(bytes))
            };
            state
                .e2ee
                .record_object(
                    "user-1",
                    id,
                    1,
                    bytes.len() as u64,
                    state.objects.backend_name(),
                    &digest,
                )
                .unwrap();
        }
        let legacy = "aa".repeat(32);
        put_object(&state, &legacy, b"legacy").await;
        // Separate seconds because mailbox timestamps are whole seconds.
        tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
        state
            .mailboxes
            .deposit(
                "user-1",
                "device-a",
                mailbox::ACCOUNT_LEVEL_TARGET,
                "legacy-message".into(),
                "n".into(),
                None,
                None,
                1 << 30,
                None,
                None,
            )
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(1100)).await;

        let a = "11".repeat(32);
        let b = "22".repeat(32);
        let c = "33".repeat(32);
        let d = "44".repeat(32);
        put_object(&state, &a, b"a").await;
        put_object(&state, &b, b"bb").await;
        put_object(&state, &c, b"ccc").await;
        put_object(&state, &d, b"dddd").await;

        let m1 = "10".repeat(32);
        let m2 = "20".repeat(32);
        state
            .e2ee
            .save_manifest("user-1", &m1, 1, "manifest-one", 1, &[a.clone(), b.clone()])
            .unwrap();
        state
            .e2ee
            .save_manifest("user-1", &m2, 1, "manifest-two", 1, &[a.clone(), c.clone()])
            .unwrap();
        state
            .mailboxes
            .deposit_with_object_refs(
                "user-1",
                "device-a",
                mailbox::ACCOUNT_LEVEL_TARGET,
                "indexed-message".into(),
                "n".into(),
                None,
                None,
                1 << 30,
                None,
                None,
                Some(vec![d.clone()]),
            )
            .unwrap();

        let dry = state.run_e2ee_gc_with(true, 0, 0).await;
        assert_eq!(dry.manifests_selected, 1);
        assert_eq!(dry.objects_selected, 1, "only B is unreferenced");
        assert_eq!(dry.bytes_selected, 2);
        assert_eq!(dry.manifests_deleted, 0);
        assert_eq!(dry.objects_deleted, 0);
        assert!(state.e2ee.manifest("user-1", &m1).is_some());
        assert!(state.objects.exists("user-1", &b).await);

        let report = state.run_e2ee_gc_with(false, 0, 0).await;
        assert_eq!(report.manifests_deleted, 1);
        assert_eq!(report.objects_deleted, 1);
        assert_eq!(report.bytes_reclaimed, 2);
        assert!(state.e2ee.manifest("user-1", &m1).is_none());
        assert!(state.e2ee.manifest("user-1", &m2).is_some());
        assert!(!state.objects.exists("user-1", &b).await);
        assert!(state.e2ee.object_meta("user-1", &b).is_none());
        for id in [&legacy, &a, &c, &d] {
            assert!(
                state.objects.exists("user-1", id).await,
                "object {id} must survive GC"
            );
        }
    }

    #[tokio::test]
    async fn admin_gc_endpoint_defaults_to_dry_run() {
        let mut state = test_state();
        state.admin_token = Some("test-admin-token".to_string());
        let state = Arc::new(state);
        let (status, report) = http_json(
            state.clone(),
            "POST",
            "/api/admin/e2ee/gc",
            Some("test-admin-token"),
            Some(serde_json::json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(report["dry_run"], true);
        assert_eq!(report["objects_deleted"], 0);

        let (status, _) = http_json(
            state.clone(),
            "POST",
            "/api/admin/e2ee/gc",
            None,
            Some(serde_json::json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn e2ee_rotation_r1_commits_and_revokes_other_devices() {
        use base64::Engine as _;
        let state = Arc::new(test_state());
        seed_account(&state);
        seed_active_e2ee(&state);
        let b64 = |n: usize| base64::engine::general_purpose::STANDARD.encode(vec![9u8; n]);

        // Give device-b an old-version wrap so the rotation must revoke it.
        let account = state.e2ee.account("user-1").unwrap();
        let enroll = state
            .e2ee
            .begin_enroll("user-1", "device-b", &b64(32), &account, 3600)
            .unwrap();
        let old_b_wrap = e2ee::DeviceKeyWrap {
            version: 1,
            ephemeral_public: b64(32),
            nonce: b64(12),
            ciphertext: b64(48),
        };
        state
            .e2ee
            .approve_enroll("user-1", &enroll.id, "device-a", &old_b_wrap)
            .unwrap();

        // Old mailbox data must be purged when the rotation commits.
        state
            .mailboxes
            .deposit_with_object_refs(
                "user-1",
                "device-a",
                mailbox::ACCOUNT_LEVEL_TARGET,
                "old-mailbox".into(),
                "n".into(),
                None,
                None,
                1 << 30,
                None,
                None,
                Some(Vec::new()),
            )
            .unwrap();
        assert!(state.mailboxes.usage_bytes("user-1") > 0);

        let token_a = auth::issue_test_token(&state.auth, "user-1", "device-a").unwrap();
        let token_b = auth::issue_test_token(&state.auth, "user-1", "device-b").unwrap();
        let new_wrap = e2ee::RecoveryKeyWrap {
            version: 1,
            salt: b64(16),
            nonce: b64(12),
            ciphertext: b64(48),
        };
        let new_device_wrap = e2ee::DeviceKeyWrap {
            version: 1,
            ephemeral_public: b64(32),
            nonce: b64(12),
            ciphertext: b64(48),
        };
        let (status, begin) = http_json(
            state.clone(),
            "POST",
            "/api/e2ee/rotation/begin",
            Some(&token_a),
            Some(serde_json::json!({
                "mode": "current_device_only",
                "fingerprint": "rotated-fingerprint",
                "recovery_wrap": new_wrap,
                "wraps": [{
                    "device_id": "device-a",
                    "device_public_key": b64(32),
                    "device_wrap": new_device_wrap,
                }],
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(begin["from_key_version"], 1);
        assert_eq!(begin["to_key_version"], 2);
        let rotation_id = begin["rotation_id"].as_str().unwrap().to_string();

        // Old-key uploads and normal writes are blocked while staging.
        let blocked_id = "66".repeat(32);
        let (status, _, _) = http_bytes(
            state.clone(),
            "PUT",
            &format!("/api/e2ee/objects/{blocked_id}?key_version=1"),
            &token_a,
            b"blocked".to_vec(),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);

        let staged_id = "77".repeat(32);
        let (status, _, _) = http_bytes(
            state.clone(),
            "PUT",
            &format!("/api/e2ee/objects/{staged_id}?key_version=2&rotation_id={rotation_id}"),
            &token_a,
            b"staged-object".to_vec(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        // Another device cannot use the initiator's rotation session.
        let other_id = "99".repeat(32);
        let (status, _, _) = http_bytes(
            state.clone(),
            "PUT",
            &format!("/api/e2ee/objects/{other_id}?key_version=2&rotation_id={rotation_id}"),
            &token_b,
            b"not-allowed".to_vec(),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        let manifest_id = "88".repeat(32);
        let manifest_ciphertext = base64::engine::general_purpose::STANDARD.encode(b"rotated-manifest");
        let (status, _) = http_json(
            state.clone(),
            "POST",
            "/api/e2ee/manifests",
            Some(&token_a),
            Some(serde_json::json!({
                "manifest_id": manifest_id,
                "key_version": 2,
                "ciphertext": manifest_ciphertext,
                "objects": [staged_id],
                "rotation_id": rotation_id,
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(state.e2ee.latest_manifest_id("user-1"), None);

        let (status, committed) = http_json(
            state.clone(),
            "POST",
            "/api/e2ee/rotation/commit",
            Some(&token_a),
            Some(serde_json::json!({
                "rotation_id": rotation_id,
                "manifest_id": manifest_id,
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(committed["key_version"], 2);
        let account = state.e2ee.account("user-1").unwrap();
        assert_eq!(account.key_version, 2);
        assert_eq!(state.e2ee.latest_manifest_id("user-1").as_deref(), Some(manifest_id.as_str()));
        assert!(state.e2ee.device_wrap("user-1", 2, "device-a").is_some());
        assert!(state.e2ee.device_wrap("user-1", 1, "device-a").is_none());
        assert!(state.e2ee.device_wrap("user-1", 2, "device-b").is_none());
        assert!(state.e2ee.recovery_wrap("user-1", 2).is_some());
        assert!(state.e2ee.recovery_wrap("user-1", 1).is_none());
        assert_eq!(state.mailboxes.usage_bytes("user-1"), 0);
    }

    #[tokio::test]
    async fn e2ee_rotation_r2_commits_all_current_devices() {
        use base64::Engine as _;
        let state = Arc::new(test_state());
        seed_account(&state);
        seed_active_e2ee(&state);
        let b64 = |n: usize| base64::engine::general_purpose::STANDARD.encode(vec![9u8; n]);

        let account = state.e2ee.account("user-1").unwrap();
        let enroll = state
            .e2ee
            .begin_enroll("user-1", "device-b", &b64(32), &account, 3600)
            .unwrap();
        let device_b_wrap = e2ee::DeviceKeyWrap {
            version: 1,
            ephemeral_public: b64(32),
            nonce: b64(12),
            ciphertext: b64(48),
        };
        state
            .e2ee
            .approve_enroll("user-1", &enroll.id, "device-a", &device_b_wrap)
            .unwrap();
        let devices = state.e2ee.devices("user-1");
        let device_b_public = devices
            .iter()
            .find(|device| device.device_id == "device-b")
            .unwrap()
            .public_key
            .clone();
        let token_a = auth::issue_test_token(&state.auth, "user-1", "device-a").unwrap();
        let token_b = auth::issue_test_token(&state.auth, "user-1", "device-b").unwrap();
        let recovery = e2ee::RecoveryKeyWrap {
            version: 1,
            salt: b64(16),
            nonce: b64(12),
            ciphertext: b64(48),
        };
        let new_a_wrap = e2ee::DeviceKeyWrap {
            version: 1,
            ephemeral_public: b64(32),
            nonce: b64(12),
            ciphertext: b64(48),
        };
        let new_b_wrap = e2ee::DeviceKeyWrap {
            version: 1,
            ephemeral_public: b64(32),
            nonce: b64(12),
            ciphertext: b64(48),
        };
        let new_a_public = b64(32);

        // The initiator starts the preflight; every other active device must
        // flush and mark itself ready before the initiator may begin.
        let (status, preflight) = http_json(
            state.clone(),
            "POST",
            "/api/e2ee/rotation/preflight",
            Some(&token_a),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(preflight["status"], "collecting");
        let preflight_id = preflight["id"].as_str().unwrap().to_string();
        let (status, _) = http_json(
            state.clone(),
            "POST",
            &format!("/api/e2ee/rotation/preflight/{preflight_id}/ready"),
            Some(&token_b),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        // all_devices rotation must cover every currently approved device.
        let (status, _) = http_json(
            state.clone(),
            "POST",
            "/api/e2ee/rotation/begin",
            Some(&token_a),
            Some(serde_json::json!({
                "mode": "all_devices",
                "fingerprint": "r2-fingerprint",
                "recovery_wrap": recovery,
                "wraps": [{
                    "device_id": "device-a",
                    "device_public_key": new_a_public,
                    "device_wrap": new_a_wrap,
                }],
                "preflight_id": preflight_id,
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);

        let (status, begin) = http_json(
            state.clone(),
            "POST",
            "/api/e2ee/rotation/begin",
            Some(&token_a),
            Some(serde_json::json!({
                "mode": "all_devices",
                "fingerprint": "r2-fingerprint",
                "recovery_wrap": recovery,
                "wraps": [
                    {
                        "device_id": "device-a",
                        "device_public_key": new_a_public,
                        "device_wrap": new_a_wrap,
                    },
                    {
                        "device_id": "device-b",
                        "device_public_key": device_b_public,
                        "device_wrap": new_b_wrap,
                    }
                ],
                "preflight_id": preflight_id,
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(begin["to_key_version"], 2);
        assert!(
            state
                .e2ee
                .active_preflight_view("user-1", "device-a")
                .is_none(),
            "begin must replace the sealed preflight with the rotation barrier"
        );
        let rotation_id = begin["rotation_id"].as_str().unwrap().to_string();

        let staged_id = "77".repeat(32);
        let (status, _, _) = http_bytes(
            state.clone(),
            "PUT",
            &format!("/api/e2ee/objects/{staged_id}?key_version=2&rotation_id={rotation_id}"),
            &token_a,
            b"r2-staged-object".to_vec(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let manifest_id = "88".repeat(32);
        let manifest_ciphertext =
            base64::engine::general_purpose::STANDARD.encode(b"r2-manifest");
        let (status, _) = http_json(
            state.clone(),
            "POST",
            "/api/e2ee/manifests",
            Some(&token_a),
            Some(serde_json::json!({
                "manifest_id": manifest_id,
                "key_version": 2,
                "ciphertext": manifest_ciphertext,
                "objects": [staged_id],
                "rotation_id": rotation_id,
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, committed) = http_json(
            state.clone(),
            "POST",
            "/api/e2ee/rotation/commit",
            Some(&token_a),
            Some(serde_json::json!({
                "rotation_id": rotation_id,
                "manifest_id": manifest_id,
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(committed["key_version"], 2);
        let account = state.e2ee.account("user-1").unwrap();
        assert_eq!(account.key_version, 2);
        assert!(state.e2ee.device_wrap("user-1", 2, "device-a").is_some());
        assert!(state.e2ee.device_wrap("user-1", 2, "device-b").is_some());
        assert!(state.e2ee.device_wrap("user-1", 1, "device-a").is_none());
        assert!(state.e2ee.device_wrap("user-1", 1, "device-b").is_none());
        assert_eq!(
            state.e2ee.latest_manifest_id("user-1").as_deref(),
            Some(manifest_id.as_str())
        );
    }

    #[tokio::test]
    async fn e2ee_roster_roundtrip() {
        let state = Arc::new(test_state());
        seed_account(&state);
        seed_active_e2ee(&state);
        let token = auth::issue_test_token(&state.auth, "user-1", "device-a").unwrap();
        let (status, empty) = http_json(
            state.clone(),
            "GET",
            "/api/e2ee/roster",
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(empty.is_null());

        let (status, saved) = http_json(
            state.clone(),
            "PUT",
            "/api/e2ee/roster",
            Some(&token),
            Some(serde_json::json!({
                "key_version": 1,
                "ciphertext": "opaque-client-roster",
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(saved["key_version"], 1);
        let (status, roster) = http_json(
            state.clone(),
            "GET",
            "/api/e2ee/roster",
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(roster["ciphertext"], "opaque-client-roster");

        let (status, _) = http_json(
            state.clone(),
            "PUT",
            "/api/e2ee/roster",
            Some(&token),
            Some(serde_json::json!({
                "key_version": 2,
                "ciphertext": "wrong-version",
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn e2ee_rotation_r2_requires_all_devices_online() {
        use base64::Engine as _;
        let mut raw = test_state();
        raw.r2_require_online = true;
        let state = Arc::new(raw);
        seed_account(&state);
        seed_active_e2ee(&state);
        let token = auth::issue_test_token(&state.auth, "user-1", "device-a").unwrap();
        let b64 = |n: usize| base64::engine::general_purpose::STANDARD.encode(vec![5u8; n]);
        let recovery = e2ee::RecoveryKeyWrap {
            version: 1,
            salt: b64(16),
            nonce: b64(12),
            ciphertext: b64(48),
        };
        let new_wrap = e2ee::DeviceKeyWrap {
            version: 1,
            ephemeral_public: b64(32),
            nonce: b64(12),
            ciphertext: b64(48),
        };
        let (status, _) = http_json(
            state.clone(),
            "POST",
            "/api/e2ee/rotation/preflight",
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn e2ee_rotation_preflight_waits_for_all_devices_and_seals_barrier() {
        use base64::Engine as _;
        let state = Arc::new(test_state());
        seed_account(&state);
        seed_active_e2ee(&state);
        let b64 = |n: usize| base64::engine::general_purpose::STANDARD.encode(vec![7u8; n]);
        let account = state.e2ee.account("user-1").unwrap();
        let enroll = state
            .e2ee
            .begin_enroll("user-1", "device-b", &b64(32), &account, 3600)
            .unwrap();
        let device_b_wrap = e2ee::DeviceKeyWrap {
            version: 1,
            ephemeral_public: b64(32),
            nonce: b64(12),
            ciphertext: b64(48),
        };
        state
            .e2ee
            .approve_enroll("user-1", &enroll.id, "device-a", &device_b_wrap)
            .unwrap();
        let token_a = auth::issue_test_token(&state.auth, "user-1", "device-a").unwrap();
        let token_b = auth::issue_test_token(&state.auth, "user-1", "device-b").unwrap();

        let (status, preflight) = http_json(
            state.clone(),
            "POST",
            "/api/e2ee/rotation/preflight",
            Some(&token_a),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(preflight["status"], "collecting");
        assert_eq!(preflight["target_count"], 2);
        assert_eq!(preflight["ready_count"], 1);
        let preflight_id = preflight["id"].as_str().unwrap().to_string();

        let (status, active) = http_json(
            state.clone(),
            "GET",
            "/api/e2ee/rotation/preflight",
            Some(&token_b),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(active["is_target"], true);
        assert_eq!(active["ready"], false);

        let (status, ready) = http_json(
            state.clone(),
            "POST",
            &format!("/api/e2ee/rotation/preflight/{preflight_id}/ready"),
            Some(&token_b),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(ready["status"], "sealed");
        assert_eq!(ready["ready_count"], 2);

        let (status, _, _) = http_bytes(
            state.clone(),
            "PUT",
            "/api/e2ee/objects/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa?key_version=1",
            &token_a,
            b"blocked-by-preflight".to_vec(),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);

        let (status, _) = http_json(
            state.clone(),
            "POST",
            &format!("/api/e2ee/rotation/preflight/{preflight_id}/abort"),
            Some(&token_a),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn e2ee_rotation_r2_requires_sealed_preflight() {
        use base64::Engine as _;
        let state = Arc::new(test_state());
        seed_account(&state);
        seed_active_e2ee(&state);
        let token = auth::issue_test_token(&state.auth, "user-1", "device-a").unwrap();
        let b64 = |n: usize| base64::engine::general_purpose::STANDARD.encode(vec![6u8; n]);
        let recovery = e2ee::RecoveryKeyWrap {
            version: 1,
            salt: b64(16),
            nonce: b64(12),
            ciphertext: b64(48),
        };
        let wrap = e2ee::DeviceKeyWrap {
            version: 1,
            ephemeral_public: b64(32),
            nonce: b64(12),
            ciphertext: b64(48),
        };
        let (status, _) = http_json(
            state.clone(),
            "POST",
            "/api/e2ee/rotation/begin",
            Some(&token),
            Some(serde_json::json!({
                "mode": "all_devices",
                "fingerprint": "r2-no-preflight",
                "recovery_wrap": recovery,
                "wraps": [{
                    "device_id": "device-a",
                    "device_public_key": b64(32),
                    "device_wrap": wrap,
                }],
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
    }

    #[tokio::test]
    #[ignore = "requires RELAY_OBJECT_STORE=s3 and a running MinIO/S3 endpoint"]
    async fn object_migration_reads_local_fallback_then_s3() {
        use sha2::Digest as _;
        let state = Arc::new(test_state());
        seed_account(&state);
        seed_active_e2ee(&state);
        let token = auth::issue_test_token(&state.auth, "user-1", "device-a").unwrap();
        let object_id = "cd".repeat(32);
        let payload = b"pre-migration-local-object".to_vec();
        state
            .local_objects
            .put("user-1", &object_id, &payload)
            .await
            .unwrap();
        let digest = hex::encode(sha2::Sha256::digest(&payload));
        state
            .e2ee
            .record_object(
                "user-1",
                &object_id,
                1,
                payload.len() as u64,
                "local",
                &digest,
            )
            .unwrap();

        let uri = format!("/api/e2ee/objects/{object_id}?key_version=1");
        let (status, headers, got) = http_bytes(
            state.clone(),
            "GET",
            &uri,
            &token,
            Vec::new(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers["x-siku-object-backend"], "local");
        assert_eq!(got, payload);

        let report = state.run_object_migration(false, 100).await.unwrap();
        assert!(report.migrated >= 1);
        state
            .local_objects
            .remove("user-1", &object_id)
            .await
            .unwrap();
        let (status, headers, got) = http_bytes(
            state.clone(),
            "GET",
            &uri,
            &token,
            Vec::new(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers["x-siku-object-backend"], "s3");
        assert_eq!(got, payload);
    }

}
