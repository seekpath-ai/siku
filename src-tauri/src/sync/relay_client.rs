use crate::sync::types::{
    MailboxDepositAckPayload, MailboxDepositPayload, MailboxDepositStatusPayload, RelayClientMsg,
    RelayServerMsg,
};
use anyhow::{Context, Result};
use futures::{SinkExt, StreamExt};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, Mutex};
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tracing::{info, warn};

/// Whether a [`RelayClient::connect`] failure is the relay rejecting the
/// token (HTTP 401: expired legacy token / device removed / revoked) rather
/// than a network problem — retrying with the same token will never succeed.
pub fn is_auth_rejection(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<tokio_tungstenite::tungstenite::Error>(),
            Some(tokio_tungstenite::tungstenite::Error::Http(resp))
                if resp.status() == http::StatusCode::UNAUTHORIZED
        )
    })
}

/// Outcome of a `MailboxDeposit` sent through [`RelayClient::deposit_await_ack`].
#[derive(Debug, Clone)]
pub enum AckError {
    /// The message could not be handed to the WebSocket at all. Also used for
    /// the fail-fast rejection when the relay is known to be a legacy build
    /// that never acks deposits ("relay too old: ...").
    SendFailed(String),
    /// The relay explicitly rejected the deposit (e.g. per-device target not
    /// in the room). The message was NOT stored — retry or queue it.
    Rejected(String),
    /// No ack arrived within the timeout. The deposit may or may not have been
    /// stored — treat as unconfirmed and re-queue (idempotent retry via the
    /// same message_id).
    TimedOut,
}


/// Floor for the deposit-ack wait, scaled by payload size. The relay can only
/// ack after it has received the WHOLE frame, and a large frame takes
/// non-negligible time just to cross the wire — production: a 13.4MB mailbox
/// deposit at ~4.5MB/s needs ~3s of pure transmission, so a fixed 3s timeout
/// aborted every large deposit and made the outbox retransmit the full payload
/// on every tick. Scales as `max(3s, 2s + ciphertext_bytes / 2MB/s)`, capped
/// at 60s.
fn payload_scaled_ack_timeout(ciphertext_b64_len: usize) -> Duration {
    // The payload ciphertext is base64 (4:3); the decoded byte count is what
    // costs bandwidth.
    let payload_bytes = (ciphertext_b64_len as u64).saturating_mul(3) / 4;
    let transfer_secs = payload_bytes / (2 * 1024 * 1024);
    Duration::from_secs(2)
        .saturating_add(Duration::from_secs(transfer_secs))
        .clamp(Duration::from_secs(3), Duration::from_secs(60))
}

/// Detected relay capability, learned from the `ServerHello` handshake.
/// A missing hello is not treated as legacy: the relay may simply be busy and
/// can still upgrade this state when its hello arrives later.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RelayProtocol {
    /// No Join sent yet on this connection.
    Unknown,
    /// Join sent; waiting for `ServerHello`.
    AwaitingHello,
    /// Handshake received with protocol >= 2: mailbox deposit acks work. The
    /// number is retained so callers can gate newer capabilities (v3 = state
    /// slots, v4 = deposit status queries) without another enum variant per
    /// version.
    V2OrLater(u32),
    /// The relay explicitly announced protocol < 2. A missing `ServerHello`
    /// is not enough to conclude this: slow relays (for example one busy with
    /// mailbox I/O) can answer late, and a late hello upgrades this state.
    Legacy,
}

impl std::fmt::Display for AckError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AckError::SendFailed(e) => write!(f, "mailbox deposit send failed: {e}"),
            AckError::Rejected(e) => write!(f, "mailbox deposit rejected: {e}"),
            AckError::TimedOut => write!(f, "mailbox deposit ack timed out"),
        }
    }
}

impl AckError {
    /// 配额拒收：relay 因账号 mailbox 存储已满（quota_exceeded）拒绝了这次
    /// deposit。这不是传输故障——消息不是 poison，不应计入重试次数，扩容
    /// 或用量回落后重试即可恢复。
    pub fn is_quota_exceeded(&self) -> bool {
        match self {
            AckError::Rejected(e) | AckError::SendFailed(e) => e.contains("quota_exceeded"),
            AckError::TimedOut => false,
        }
    }
}

#[derive(Clone)]
pub struct RelayClient {
    tx: mpsc::UnboundedSender<RelayClientMsg>,
    rx: Arc<Mutex<mpsc::UnboundedReceiver<RelayServerMsg>>>,
    /// Background tasks driving the WebSocket; aborted by `shutdown()`.
    tasks: Arc<Vec<tokio::task::JoinHandle<()>>>,
    /// In-flight mailbox deposits awaiting their `MailboxDepositAck`, keyed by
    /// the client message_id. Completed (or timed-out) entries are removed.
    pending_acks: Arc<std::sync::Mutex<HashMap<String, oneshot::Sender<Result<(), String>>>>>,
    /// In-flight deposit-status probes, keyed by message_id.
    pending_status:
        Arc<std::sync::Mutex<HashMap<String, oneshot::Sender<Result<bool, String>>>>>,
    /// Relay capability learned from the `ServerHello` handshake.
    protocol: Arc<std::sync::Mutex<RelayProtocol>>,
    /// Stable identity for correlating client logs with relay logs.
    connection_id: Arc<str>,
    /// Which subsystem opened this connection (discovery, engine mailbox, …).
    role: &'static str,
    /// Set by `shutdown` so in-flight deposits fail instead of waiting.
    shutdown_requested: Arc<AtomicBool>,
}

/// Route one `MailboxDepositAck` to the waiting sender (if any). Acks with no
/// waiter (already timed out) are dropped.
fn route_ack(
    pending: &Arc<std::sync::Mutex<HashMap<String, oneshot::Sender<Result<(), String>>>>>,
    payload: MailboxDepositAckPayload,
) {
    if let Some(tx) = pending.lock().unwrap().remove(&payload.id) {
        let result = if payload.ok {
            Ok(())
        } else {
            Err(payload
                .error
                .unwrap_or_else(|| "mailbox deposit rejected by relay".to_string()))
        };
        let _ = tx.send(result);
    }
}

fn route_status(
    pending: &Arc<std::sync::Mutex<HashMap<String, oneshot::Sender<Result<bool, String>>>>>,
    payload: MailboxDepositStatusPayload,
) {
    if let Some(tx) = pending.lock().unwrap().remove(&payload.message_id) {
        let result = match payload.stored {
            Some(stored) => Ok(stored),
            None => Err(payload
                .error
                .unwrap_or_else(|| "mailbox deposit status rejected by relay".to_string())),
        };
        let _ = tx.send(result);
    }
}

impl RelayClient {
    #[cfg(test)]
    pub async fn connect(relay_url: &str, token: &str) -> Result<Self> {
        Self::connect_with_role(relay_url, token, "unknown").await
    }

    pub async fn connect_with_role(
        relay_url: &str,
        token: &str,
        role: &'static str,
    ) -> Result<Self> {
        let connection_id = uuid::Uuid::new_v4().simple().to_string();
        // The JWT goes in the `Authorization` header, NOT the URL query
        // string: query strings are logged by proxies and reverse proxies
        // (access logs, Caddy/nginx) and leak the credential. The relay still
        // accepts the legacy `?token=` form for older clients.
        let mut request = relay_url
            .to_string()
            .into_client_request()
            .context("build relay request")?;
        request.headers_mut().insert(
            http::header::AUTHORIZATION,
            http::HeaderValue::from_str(&format!("Bearer {token}"))
                .context("invalid token for header")?,
        );
        let (ws_stream, _) = connect_async(request)
            .await
            .context("connect to sync relay")?;
        let (mut ws_tx, mut ws_rx) = ws_stream.split();

        let (client_tx, mut client_rx) = mpsc::unbounded_channel::<RelayClientMsg>();
        let (server_tx, server_rx) = mpsc::unbounded_channel::<RelayServerMsg>();

        let forward_task = tokio::spawn(async move {
            while let Some(msg) = client_rx.recv().await {
                let json = serde_json::to_string(&msg).unwrap_or_default();
                if ws_tx.send(WsMessage::Text(json)).await.is_err() {
                    break;
                }
            }
        });

        let pong_tx = client_tx.clone();
        let pending = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let recv_pending = pending.clone();
        let pending_status = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let recv_pending_status = pending_status.clone();
        let protocol = Arc::new(std::sync::Mutex::new(RelayProtocol::Unknown));
        let recv_protocol = protocol.clone();
        let recv_task = tokio::spawn(async move {
            while let Some(Ok(ws_msg)) = ws_rx.next().await {
                if let WsMessage::Text(text) = ws_msg {
                    match serde_json::from_str::<RelayServerMsg>(&text) {
                        Ok(RelayServerMsg::Ping) => {
                            // Answer the relay's heartbeat so an idle
                            // connection is not dropped by its receive
                            // timeout (which would silently mark this device
                            // offline). Best-effort; routed through the same
                            // outgoing queue as every other client message.
                            let _ = pong_tx.send(RelayClientMsg::Pong);
                        }
                        Ok(RelayServerMsg::ServerHello { payload }) => {
                            // Capability handshake: record it and consume the
                            // message (other consumers would only warn about
                            // an unexpected type).
                            let mut proto = recv_protocol.lock().unwrap();
                            if payload.protocol >= 2 {
                                *proto = RelayProtocol::V2OrLater(payload.protocol);
                            } else {
                                *proto = RelayProtocol::Legacy;
                                warn!(
                                    protocol = payload.protocol,
                                    "relay 版本过旧，mailbox 确认不可用，请升级 relay"
                                );
                            }
                        }
                        Ok(RelayServerMsg::MailboxDepositAck { payload }) => {
                            // Route to the deposit's waiter instead of the
                            // shared stream, so ack-awaiting senders never
                            // race other readers of `recv()`.
                            route_ack(&recv_pending, payload);
                        }
                        Ok(RelayServerMsg::MailboxDepositStatus { payload }) => {
                            route_status(&recv_pending_status, payload);
                        }
                        Ok(msg) => {
                            if server_tx.send(msg).is_err() {
                                break;
                            }
                        }
                        // Unknown message types from a NEWER relay land here
                        // and are ignored, keeping old clients forward-
                        // compatible. Cap the logged text: mailbox batches
                        // carry base64 ciphertext that would flood the log.
                        Err(e) => warn!(
                            error = %e,
                            text_len = text.len(),
                            text_prefix = %text.chars().take(160).collect::<String>(),
                            "failed to parse relay msg"
                        ),
                    }
                }
            }
        });

        info!(
            connection_id = %connection_id,
            role = %role,
            "connected to sync relay"
        );
        Ok(Self {
            tx: client_tx,
            rx: Arc::new(Mutex::new(server_rx)),
            tasks: Arc::new(vec![forward_task, recv_task]),
            pending_acks: pending,
            pending_status,
            protocol,
            connection_id: Arc::from(connection_id),
            role,
            shutdown_requested: Arc::new(AtomicBool::new(false)),
        })
    }

    pub fn send(&self, msg: RelayClientMsg) -> Result<()> {
        if matches!(msg, RelayClientMsg::Join { .. }) {
            self.mark_awaiting_hello();
        }
        self.tx
            .send(msg)
            .map_err(|_| anyhow::anyhow!("relay send failed"))
    }

    /// Record that Join was sent and the server's capability hello is pending.
    /// There is deliberately no fixed "old relay" deadline here: a delayed
    /// ServerHello still upgrades this state when it arrives, while a real
    /// protocol<2 relay is identified by the hello payload itself.
    fn mark_awaiting_hello(&self) {
        let mut proto = self.protocol.lock().unwrap();
        if *proto == RelayProtocol::Unknown {
            *proto = RelayProtocol::AwaitingHello;
        }
    }

    /// ServerHello protocol version of this connection: `Some(v)` once the
    /// handshake resolved (legacy relays report 1), `None` while unknown.
    pub fn protocol_version(&self) -> Option<u32> {
        match *self.protocol.lock().unwrap() {
            RelayProtocol::V2OrLater(v) => Some(v),
            RelayProtocol::Legacy => Some(1),
            _ => None,
        }
    }


    /// Send a mailbox deposit and wait for the relay's `MailboxDepositAck`.
    /// On success the message is durably stored; on rejection or timeout the
    /// caller must retry (same message_id = idempotent) or queue it locally.
    /// This is what lets the sync engine advance its cursor ONLY after a
    /// confirmed deposit.
    pub async fn deposit_await_ack(
        &self,
        mut payload: MailboxDepositPayload,
        timeout: Duration,
    ) -> std::result::Result<(), AckError> {
        // Only an explicit protocol < 2 hello proves the relay never acks.
        // A missing hello is left to the normal ack timeout so a slow relay
        // can still deliver its ServerHello and recover.
        if self.shutdown_requested.load(Ordering::SeqCst) {
            return Err(AckError::SendFailed(
                "relay connection was shut down".to_string(),
            ));
        }
        if *self.protocol.lock().unwrap() == RelayProtocol::Legacy {
            return Err(AckError::SendFailed(
                "relay too old: mailbox deposit acks unsupported, upgrade the relay".to_string(),
            ));
        }
        let message_id = payload
            .message_id
            .clone()
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        payload.message_id = Some(message_id.clone());

        // The caller-supplied timeout is only a floor: scale the wait with the
        // payload size so a multi-MB frame gets enough time to reach the relay
        // (which acks only after receiving the whole frame) before the deposit
        // is declared unconfirmed.
        let timeout = timeout.max(payload_scaled_ack_timeout(payload.ciphertext.len()));

        let (ack_tx, ack_rx) = oneshot::channel();
        self.pending_acks
            .lock()
            .unwrap()
            .insert(message_id.clone(), ack_tx);
        if let Err(e) = self.send(RelayClientMsg::MailboxDeposit { payload }) {
            self.pending_acks.lock().unwrap().remove(&message_id);
            return Err(AckError::SendFailed(e.to_string()));
        }
        match tokio::time::timeout(timeout, ack_rx).await {
            Ok(Ok(Ok(()))) => Ok(()),
            Ok(Ok(Err(rejected))) => Err(AckError::Rejected(rejected)),
            Ok(Err(_)) => Err(AckError::SendFailed("ack channel closed".to_string())),
            Err(_) => {
                // Late acks for this id are dropped by route_ack.
                self.pending_acks.lock().unwrap().remove(&message_id);
                Err(AckError::TimedOut)
            }
        }
    }

    /// Ask the relay whether this message id is already durably stored. This
    /// is the recovery path when an ACK was delayed behind bulk mailbox data
    /// or lost with a reconnect: the outbox can be reconciled without
    /// re-uploading the payload. Requires protocol v4+.
    pub async fn deposit_status(
        &self,
        message_id: &str,
        timeout: Duration,
    ) -> std::result::Result<bool, AckError> {
        if self.shutdown_requested.load(Ordering::SeqCst) {
            return Err(AckError::SendFailed(
                "relay connection was shut down".to_string(),
            ));
        }
        if !self.supports_deposit_status() {
            return Err(AckError::SendFailed(
                "relay does not support mailbox deposit status".to_string(),
            ));
        }
        let (status_tx, status_rx) = oneshot::channel();
        self.pending_status
            .lock()
            .unwrap()
            .insert(message_id.to_string(), status_tx);
        if let Err(e) = self.send(RelayClientMsg::MailboxDepositStatus {
            payload: MailboxDepositStatusPayload {
                message_id: message_id.to_string(),
                stored: None,
                error: None,
            },
        }) {
            self.pending_status.lock().unwrap().remove(message_id);
            return Err(AckError::SendFailed(e.to_string()));
        }
        match tokio::time::timeout(timeout, status_rx).await {
            Ok(Ok(Ok(stored))) => Ok(stored),
            Ok(Ok(Err(rejected))) => Err(AckError::Rejected(rejected)),
            Ok(Err(_)) => Err(AckError::SendFailed(
                "mailbox deposit status channel closed".to_string(),
            )),
            Err(_) => {
                self.pending_status.lock().unwrap().remove(message_id);
                Err(AckError::TimedOut)
            }
        }
    }

    pub fn supports_deposit_status(&self) -> bool {
        matches!(self.protocol_version(), Some(v) if v >= 4)
    }

    /// Route an incoming deposit ack to its waiter. Exposed for tests that
    /// drive a fake relay through [`RelayClient::new_for_test`]; the real
    /// recv task calls the same routing internally.
    #[cfg(test)]
    pub fn route_ack(&self, payload: MailboxDepositAckPayload) {
        route_ack(&self.pending_acks, payload);
    }

    #[cfg(test)]
    pub fn route_status(&self, payload: MailboxDepositStatusPayload) {
        route_status(&self.pending_status, payload);
    }

    /// Close the underlying WebSocket immediately: abort the forward/receive
    /// tasks (dropping their WebSocket halves) and drop the receive-channel
    /// sender, so any caller blocked in `recv()` unblocks with `None`.
    /// Idempotent and safe to call multiple times.
    pub fn shutdown(&self) {
        self.shutdown_with_reason("unspecified");
    }

    /// Close the connection and record why. Pending acks are released as
    /// send failures so an outbox flush cannot keep waiting on a dead socket.
    pub fn shutdown_with_reason(&self, reason: &str) {
        self.shutdown_requested.store(true, Ordering::SeqCst);
        let pending_acks = {
            let mut pending = self.pending_acks.lock().unwrap();
            let n = pending.len();
            *pending = HashMap::new();
            n
        };
        let pending_status = {
            let mut pending = self.pending_status.lock().unwrap();
            let n = pending.len();
            *pending = HashMap::new();
            n
        };
        info!(
            connection_id = %self.connection_id,
            role = %self.role,
            reason = %reason,
            pending_acks,
            pending_status,
            tasks = self.tasks.len(),
            "relay client shutting down"
        );
        for task in self.tasks.iter() {
            task.abort();
        }
    }

    pub fn connection_id(&self) -> &str {
        &self.connection_id
    }

    pub fn role(&self) -> &str {
        self.role
    }

    /// Whether two handles refer to the same underlying connection (identity
    /// comparison, since `RelayClient` is cheaply cloneable).
    pub fn is_same_connection(&self, other: &RelayClient) -> bool {
        Arc::ptr_eq(&self.rx, &other.rx)
    }

    pub async fn recv(&self) -> Option<RelayServerMsg> {
        self.rx.lock().await.recv().await
    }

    /// Test-only constructor that feeds outgoing messages into the supplied
    /// channel instead of a real WebSocket. Used by sync-engine tests to verify
    /// mailbox deposits without a live relay; acks are delivered by calling
    /// [`RelayClient::route_ack`].
    #[cfg(test)]
    pub fn new_for_test(tx: mpsc::UnboundedSender<RelayClientMsg>) -> Self {
        let (_server_tx, server_rx) = mpsc::unbounded_channel();
        Self {
            tx,
            rx: Arc::new(Mutex::new(server_rx)),
            tasks: Arc::new(vec![]),
            pending_acks: Arc::new(std::sync::Mutex::new(HashMap::new())),
            pending_status: Arc::new(std::sync::Mutex::new(HashMap::new())),
            protocol: Arc::new(std::sync::Mutex::new(RelayProtocol::Unknown)),
            connection_id: Arc::from("test-connection"),
            role: "test",
            shutdown_requested: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Test-only: pretend the relay handshake resolved as a legacy build, so
    /// `deposit_await_ack` takes the fail-fast path.
    #[cfg(test)]
    pub fn force_legacy_relay(&self) {
        *self.protocol.lock().unwrap() = RelayProtocol::Legacy;
    }

    /// Test-only: pretend the ServerHello arrived with the given protocol
    /// version (>= 2 means deposit acks work; >= 3 means state slots).
    #[cfg(test)]
    pub fn force_protocol(&self, version: u32) {
        *self.protocol.lock().unwrap() = RelayProtocol::V2OrLater(version);
    }

    pub async fn expect_signal(&self) -> Result<crate::sync::types::RelaySignalPayload> {
        loop {
            match self.recv().await {
                Some(RelayServerMsg::Signal { payload }) => return Ok(payload),
                Some(RelayServerMsg::Ping) => continue,
                Some(RelayServerMsg::Error { payload }) => {
                    anyhow::bail!("relay error {}: {}", payload.code, payload.message);
                }
                Some(other) => {
                    warn!(kind = other.kind_name(), "unexpected relay msg while waiting for signal");
                }
                None => anyhow::bail!("relay closed"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::{SinkExt, StreamExt};
    use std::time::Duration;
    use tokio::net::TcpListener;
    use tokio::time::timeout;

    /// Spawn a minimal WebSocket "server" that accepts one connection and
    /// reports whether the client's side of the socket was closed (i.e. the
    /// read stream returned None/Err) — i.e. whether `RelayClient::shutdown`
    /// actually tears the connection down at the TCP level.
    #[tokio::test]
    async fn shutdown_closes_websocket() -> anyhow::Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;

        let server = tokio::spawn(async move {
            let (stream, _) = match listener.accept().await {
                Ok(v) => v,
                Err(_) => return false,
            };
            let mut ws = match tokio_tungstenite::accept_async(stream).await {
                Ok(w) => w,
                Err(_) => return false,
            };
            // Drain until the peer closes the connection.
            loop {
                match ws.next().await {
                    Some(Ok(_)) => continue,
                    _ => return true, // stream ended / errored = connection closed
                }
            }
        });

        let client =
            RelayClient::connect(&format!("ws://{addr}/v1/signaling"), "test-token").await?;
        // Send something so the server is actively reading.
        client
            .send(crate::sync::types::RelayClientMsg::Join {
                payload: crate::sync::types::JoinPayload {
                    room_id: "room-1".to_string(),
                    device_id: Some("device-1".to_string()),
                    role: None,
                },
            })
            .ok();

        client.shutdown();

        let closed = timeout(Duration::from_secs(5), server)
            .await
            .context("server did not observe the connection closing in time")?
            .map_err(|e| anyhow::anyhow!("server task failed: {e}"))?;
        assert!(closed, "shutdown() must close the WebSocket at the TCP level");
        Ok(())
    }

    /// `deposit_await_ack` resolves only when the relay acks the deposit:
    /// accepted → Ok, rejected → Err(Rejected), no ack → Err(TimedOut).
    #[tokio::test]
    async fn deposit_await_ack_correlates_acks() -> anyhow::Result<()> {
        use crate::sync::types::{MailboxDepositAckPayload, MailboxDepositPayload};

        // Accepted.
        {
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<RelayClientMsg>();
            let client = RelayClient::new_for_test(tx);
            let ack_client = client.clone();
            let responder = tokio::spawn(async move {
                let msg = rx.recv().await.unwrap();
                let RelayClientMsg::MailboxDeposit { payload } = msg else {
                    panic!("expected deposit");
                };
                ack_client.route_ack(MailboxDepositAckPayload {
                    id: payload.message_id.unwrap(),
                    ok: true,
                    error: None,
                });
            });
            let result = client
                .deposit_await_ack(
                    MailboxDepositPayload {
                        to_device_id: "dev-b".to_string(),
                        ciphertext: "ct".to_string(),
                        nonce: "nn".to_string(),
                        ttl_seconds: None,
                        message_id: None,
                        dedup_key: None,
                        slot: None,
                    object_refs: None,
                    },
                    Duration::from_secs(2),
                )
                .await;
            assert!(result.is_ok(), "accepted deposit must resolve Ok");
            responder.await?;
        }

        // Rejected.
        {
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<RelayClientMsg>();
            let client = RelayClient::new_for_test(tx);
            let ack_client = client.clone();
            let responder = tokio::spawn(async move {
                let msg = rx.recv().await.unwrap();
                let RelayClientMsg::MailboxDeposit { payload } = msg else {
                    panic!("expected deposit");
                };
                ack_client.route_ack(MailboxDepositAckPayload {
                    id: payload.message_id.unwrap(),
                    ok: false,
                    error: Some("target device not in room".to_string()),
                });
            });
            let result = client
                .deposit_await_ack(
                    MailboxDepositPayload {
                        to_device_id: "ghost".to_string(),
                        ciphertext: "ct".to_string(),
                        nonce: "nn".to_string(),
                        ttl_seconds: None,
                        message_id: None,
                        dedup_key: None,
                        slot: None,
                    object_refs: None,
                    },
                    Duration::from_secs(2),
                )
                .await;
            assert!(matches!(result, Err(AckError::Rejected(_))), "rejection must surface");
            responder.await?;
        }

        // Timeout: no ack arrives.
        {
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<RelayClientMsg>();
            let client = RelayClient::new_for_test(tx);
            let result = client
                .deposit_await_ack(
                    MailboxDepositPayload {
                        to_device_id: "dev-b".to_string(),
                        ciphertext: "ct".to_string(),
                        nonce: "nn".to_string(),
                        ttl_seconds: None,
                        message_id: None,
                        dedup_key: None,
                        slot: None,
                    object_refs: None,
                    },
                    Duration::from_millis(150),
                )
                .await;
            assert!(matches!(result, Err(AckError::TimedOut)), "missing ack must time out");
        }

        Ok(())
    }

    /// The ack-timeout floor scales with payload size: small deposits keep
    /// the 3s floor, a ~13.4MB deposit (the production incident) gets ~8s,
    /// and huge payloads are capped at 60s.
    #[test]
    fn ack_timeout_scales_with_payload() {
        // Tiny payload → 3s floor.
        assert_eq!(payload_scaled_ack_timeout(8), Duration::from_secs(3));
        // Boundary: 2MB of ciphertext → 2s + 1s = 3s (still the floor).
        let two_mb_b64 = (2 * 1024 * 1024) * 4 / 3;
        assert_eq!(payload_scaled_ack_timeout(two_mb_b64), Duration::from_secs(3));
        // 13.4MB ciphertext → 2s + ~6s = ~8s.
        let thirteen_mb_b64 = (13_400_000u64 * 4 / 3) as usize;
        let t = payload_scaled_ack_timeout(thirteen_mb_b64);
        assert!(t >= Duration::from_secs(7) && t <= Duration::from_secs(9), "got {t:?}");
        // Huge payload → capped at 60s.
        let huge_b64 = (200 * 1024 * 1024) * 4 / 3;
        assert_eq!(payload_scaled_ack_timeout(huge_b64), Duration::from_secs(60));
    }

    /// Once the relay is known to be legacy (no/unsupported ServerHello),
    /// `deposit_await_ack` fails fast with a clear "relay too old" error
    /// instead of burning the full ack timeout on every deposit.
    #[tokio::test]
    async fn deposit_fast_fails_once_relay_known_legacy() {
        use crate::sync::types::MailboxDepositPayload;

        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<RelayClientMsg>();
        let client = RelayClient::new_for_test(tx);
        client.force_legacy_relay();

        let start = std::time::Instant::now();
        let result = client
            .deposit_await_ack(
                MailboxDepositPayload {
                    to_device_id: "dev-b".to_string(),
                    ciphertext: "ct".to_string(),
                    nonce: "nn".to_string(),
                    ttl_seconds: None,
                    message_id: None,
                    dedup_key: None,
                    slot: None,
                    object_refs: None,
                },
                Duration::from_secs(3),
            )
            .await;
        assert!(
            matches!(result, Err(AckError::SendFailed(ref e)) if e.contains("relay too old")),
            "legacy relay must fail fast with a clear error, got: {result:?}"
        );
        assert!(
            start.elapsed() < Duration::from_millis(500),
            "fail-fast must not wait for the ack timeout"
        );
    }

    /// Status requests correlate by message id and report whether the relay
    /// still stores the deposit.
    #[tokio::test]
    async fn deposit_status_correlates_reply() -> anyhow::Result<()> {
        use crate::sync::types::MailboxDepositStatusPayload;

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<RelayClientMsg>();
        let client = RelayClient::new_for_test(tx);
        client.force_protocol(4);
        let responder = client.clone();
        let server = tokio::spawn(async move {
            let msg = rx.recv().await.unwrap();
            let RelayClientMsg::MailboxDepositStatus { payload } = msg else {
                panic!("expected status request");
            };
            assert_eq!(payload.message_id, "msg-1");
            responder.route_status(MailboxDepositStatusPayload {
                message_id: payload.message_id,
                stored: Some(true),
                error: None,
            });
        });
        let stored = client
            .deposit_status("msg-1", Duration::from_secs(1))
            .await
            .expect("status request should succeed");
        assert!(stored);
        server.await?;
        Ok(())
    }

    /// A relay that never sends ServerHello (a pre-handshake build) must not
    /// be misclassified as legacy from a fixed timeout. Deposits fall through
    /// to the normal ack timeout, which the outbox already handles safely.
    #[tokio::test]
    async fn relay_without_server_hello_is_not_marked_legacy() -> anyhow::Result<()> {
        use crate::sync::types::MailboxDepositPayload;

        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;

        // Fake legacy relay: accepts the socket and drains messages, but
        // never sends ServerHello (nor any ack).
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            while let Some(Ok(_)) = ws.next().await {}
        });

        let client =
            RelayClient::connect(&format!("ws://{addr}/v1/signaling"), "test-token").await?;
        client.send(crate::sync::types::RelayClientMsg::Join {
            payload: crate::sync::types::JoinPayload {
                room_id: "room-1".to_string(),
                device_id: Some("device-1".to_string()),
                role: None,
            },
        })?;

        let start = std::time::Instant::now();
        let result = client
            .deposit_await_ack(
                MailboxDepositPayload {
                    to_device_id: "dev-b".to_string(),
                    ciphertext: "ct".to_string(),
                    nonce: "nn".to_string(),
                    ttl_seconds: None,
                    message_id: None,
                    dedup_key: None,
                    slot: None,
                    object_refs: None,
                },
                Duration::from_millis(150),
            )
            .await;
        assert!(
            matches!(result, Err(AckError::TimedOut)),
            "missing hello must not fail fast; it should wait for an ack, got: {result:?}"
        );
        assert!(
            start.elapsed() >= Duration::from_millis(140),
            "deposit must observe the ack timeout, not a synthetic legacy failure"
        );
        assert_eq!(client.protocol_version(), None);

        client.shutdown();
        server.abort();
        Ok(())
    }

    /// A delayed ServerHello still upgrades the connection: slow relays are
    /// not permanently stuck in the legacy state.
    #[tokio::test]
    async fn late_server_hello_upgrades_protocol_version() -> anyhow::Result<()> {
        use crate::sync::types::{RelayServerMsg, ServerHelloPayload};

        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            while let Some(Ok(tokio_tungstenite::tungstenite::Message::Text(text))) = ws.next().await {
                if text.contains("\"join\"") {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    let hello = RelayServerMsg::ServerHello {
                        payload: ServerHelloPayload { protocol: 3 },
                    };
                    ws.send(tokio_tungstenite::tungstenite::Message::Text(
                        serde_json::to_string(&hello).unwrap().into(),
                    ))
                    .await
                    .unwrap();
                    break;
                }
            }
        });

        let client =
            RelayClient::connect(&format!("ws://{addr}/v1/signaling"), "test-token").await?;
        client.send(crate::sync::types::RelayClientMsg::Join {
            payload: crate::sync::types::JoinPayload {
                room_id: "room-1".to_string(),
                device_id: Some("device-1".to_string()),
                role: None,
            },
        })?;
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(client.protocol_version(), Some(3));

        client.shutdown();
        server.abort();
        Ok(())
    }
}
