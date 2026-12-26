use serde::{Deserialize, Serialize};

/// 客户端 → 中继 的消息。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RelayClientMsg {
    Join { payload: JoinPayload },
    Signal { payload: SignalPayload },
    Relay { payload: serde_json::Value },
    MailboxDeposit { payload: MailboxDepositPayload },
    /// Ask whether a previously deposited message id still exists on the relay.
    /// Used to reconcile an outbox row after an ACK was lost/delayed.
    MailboxDepositStatus { payload: MailboxDepositStatusPayload },
    MailboxPoll { payload: MailboxPollPayload },
    MailboxAck { payload: MailboxAckPayload },
    /// Reply to the relay's periodic `Ping`. Without it the relay's receive
    /// timeout drops idle connections, silently marking the device offline.
    Pong,
}

/// 中继 → 客户端 的消息。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RelayServerMsg {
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
    /// Capability handshake sent by the relay right after a successful Join.
    /// `protocol >= 2` means mailbox deposit acks are supported; a relay that
    /// never sends this (or sends protocol 1) is a legacy build.
    ServerHello { payload: ServerHelloPayload },
}

impl RelayServerMsg {
    /// Kind label for logs. Never Debug-dump a whole message: MailboxBatch
    /// carries base64 ciphertext (potentially MBs) that would flood the log.
    pub fn kind_name(&self) -> &'static str {
        match self {
            RelayServerMsg::PeerOnline { .. } => "peer_online",
            RelayServerMsg::PeerOffline { .. } => "peer_offline",
            RelayServerMsg::Presence { .. } => "presence",
            RelayServerMsg::Signal { .. } => "signal",
            RelayServerMsg::Relay { .. } => "relay",
            RelayServerMsg::Ping => "ping",
            RelayServerMsg::Error { .. } => "error",
            RelayServerMsg::MailboxBatch { .. } => "mailbox_batch",
            RelayServerMsg::MailboxDepositAck { .. } => "mailbox_deposit_ack",
            RelayServerMsg::MailboxDepositStatus { .. } => "mailbox_deposit_status",
            RelayServerMsg::ServerHello { .. } => "server_hello",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerHelloPayload {
    pub protocol: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JoinPayload {
    pub room_id: String,
    /// PoC pairing: the guest joins with the guest identity assigned in the
    /// pairing payload while still authenticating with the host's token.
    /// Removed in the account phase (each device gets its own token).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_id: Option<String>,
    /// `control` for presence/signaling/ephemeral control, `data` for
    /// durable mailbox traffic. `None` keeps the legacy combined behavior.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SignalPayload {
    pub to_device_id: String,
    pub data: SignalData,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum SignalData {
    Offer { sdp: String },
    Answer { sdp: String },
    Ice {
        candidate: String,
        sdp_mid: Option<String>,
        sdp_mline_index: Option<u16>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelaySignalPayload {
    pub from_device_id: String,
    pub to_device_id: String,
    pub data: SignalData,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerPayload {
    pub device_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PresencePayload {
    pub device_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ErrorPayload {
    pub code: String,
    pub message: String,
}

// ── Encrypted mailbox ──────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MailboxDepositPayload {
    pub to_device_id: String,
    pub ciphertext: String,
    pub nonce: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl_seconds: Option<u64>,
    /// Client correlation id: the relay echoes it back in `MailboxDepositAck`
    /// so the sender only advances its sync cursor after the message is
    /// durably stored. Re-depositing the same id is an idempotent retry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    /// Opaque content key for blob payloads: `HMAC(sync_key, blob_hash)`. The
    /// relay dedupes deposits carrying the same key within the account (no
    /// double storage), but cannot correlate the key with any known file.
    /// Ignored by relays that predate it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dedup_key: Option<String>,
    /// State-slot metadata (relay protocol v3+): this deposit is one slice of
    /// a checkpoint group. Account-level deposits only. Relays that predate
    /// v3 ignore the field and treat the deposit as a legacy TTL'd message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot: Option<SlotMeta>,
    /// Object ids referenced by an encrypted ObjectRef envelope, visible to
    /// the relay for GC bookkeeping. `Some(vec![])` marks a message as fully
    /// indexed; `None` is the legacy/unindexed path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub object_refs: Option<Vec<String>>,
}

/// One slice of a checkpoint group; see `MailboxDepositPayload::slot`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SlotMeta {
    pub group: String,
    pub index: u32,
    pub total: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MailboxPollPayload {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_count: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MailboxAckPayload {
    pub message_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MailboxMessage {
    pub id: String,
    pub from_device_id: String,
    pub ciphertext: String,
    pub nonce: String,
    /// True for account-level archive messages (shared by every device of the
    /// account); false for per-device messages.
    #[serde(default)]
    pub account_level: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MailboxDepositAckPayload {
    /// The stored message id (the client's `message_id` when provided).
    pub id: String,
    pub ok: bool,
    #[serde(default)]
    pub error: Option<String>,
}

/// `MailboxDepositStatus` request/response. The client sends only
/// `message_id`; the relay fills `stored` (or `error`) in the response.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MailboxDepositStatusPayload {
    pub message_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stored: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MailboxBatchPayload {
    pub messages: Vec<MailboxMessage>,
}
