//! Client-side encrypted mailbox: deposit/poll/ack over the relay, with a
//! background listener that delivers `MailboxBatch` messages to a callback.

use crate::sync::relay_client::RelayClient;
use crate::sync::types::{
    JoinPayload, MailboxAckPayload, MailboxBatchPayload,
    MailboxMessage, RelayClientMsg, RelayServerMsg,
};
use anyhow::{Context, Result};
use tracing::info;

pub struct MailboxClient {
    relay: RelayClient,
    tasks: std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>,
}

impl MailboxClient {
    /// Connect to the relay and join the account room under `device_id`.
    pub async fn connect(
        relay_url: &str,
        token: &str,
        room_id: &str,
        device_id: &str,
        role: &'static str,
    ) -> Result<Self> {
        let relay = RelayClient::connect_with_role(relay_url, token, role).await?;
        relay.send(RelayClientMsg::Join {
            payload: JoinPayload {
                room_id: room_id.to_string(),
                device_id: Some(device_id.to_string()),
                role: Some("data".to_string()),
            },
        })?;
        info!(
            connection_id = %relay.connection_id(),
            role = %relay.role(),
            room = %room_id,
            device = %device_id,
            "mailbox client connected"
        );
        Ok(Self {
            relay,
            tasks: std::sync::Mutex::new(Vec::new()),
        })
    }

    /// Register a handler for incoming mailbox batches, plus a handler for
    /// relay `Error` messages (surfaced so the engine can record them in its
    /// status). The handlers run on a background task; they must be cheap
    /// (spawn heavy work themselves).
    pub fn on_batch<F, E>(&self, handler: F, on_error: E)
    where
        F: Fn(Vec<MailboxMessage>) + Send + Sync + 'static,
        E: Fn(String) + Send + Sync + 'static,
    {
        self.spawn_listener(move |msg| match msg {
            RelayServerMsg::MailboxBatch { payload: MailboxBatchPayload { messages } } => {
                handler(messages);
            }
            RelayServerMsg::Error { payload } => {
                on_error(format!("{}: {}", payload.code, payload.message));
            }
            _ => {}
        });
    }

    fn spawn_listener<F>(&self, handler: F)
    where
        F: Fn(RelayServerMsg) + Send + Sync + 'static,
    {
        let relay = self.relay.clone();
        let task = tokio::spawn(async move {
            loop {
                match relay.recv().await {
                    Some(msg) => handler(msg),
                    None => {
                        info!("mailbox relay closed");
                        break;
                    }
                }
            }
        });
        if let Ok(mut tasks) = self.tasks.lock() {
            tasks.push(task);
        }
    }

    pub async fn ack(&self, message_ids: Vec<String>) -> Result<()> {
        self.relay
            .send(RelayClientMsg::MailboxAck {
                payload: MailboxAckPayload { message_ids },
            })
            .context("send mailbox ack")
    }

    /// The underlying relay connection (used for one-shot deposits and acks
    /// without owning a separate client).
    pub fn relay(&self) -> &RelayClient {
        &self.relay
    }

    /// Stop every background listener task and close the underlying relay
    /// WebSocket, so the device stops appearing online the moment a session
    /// (or the account) is torn down. Dropping the client afterwards releases
    /// the remaining references.
    pub fn shutdown(&self) {
        if let Ok(mut tasks) = self.tasks.lock() {
            for task in tasks.drain(..) {
                task.abort();
            }
        }
        self.relay.shutdown_with_reason("mailbox-client-shutdown");
        info!(
            connection_id = %self.relay.connection_id(),
            role = %self.relay.role(),
            "mailbox client shut down"
        );
    }
}

/// Load the account sync key (base64) from device-local settings (never from
/// the synced `settings` table — the key must not leave the device via sync).
/// Returns None when no account/pairing has happened yet.
pub async fn load_sync_key(db: &sqlx::SqlitePool) -> Option<[u8; crate::sync::crypto::SYNC_KEY_LEN]> {
    // E2EE accounts use the client-generated account root key for mailbox
    // payloads. The relay still never sees it; it only stores ciphertext.
    if crate::commands::e2ee::rotation_in_progress(db).await {
        return None;
    }
    let e2ee_state = crate::commands::e2ee::local_e2ee_state(db).await;
    if e2ee_state == "none" && crate::commands::e2ee::client_requires_e2ee() {
        return None;
    }
    if e2ee_state != "none" && !e2ee_state.is_empty() {
        return crate::commands::e2ee::load_e2ee_sync_key(db).await;
    }
    use base64::Engine;
    let raw = crate::core::settings_service::get_device_setting(
        db,
        crate::sync::onboarding::ACCOUNT_SYNC_KEY_SETTING,
    )
    .await
    .ok()?
    .filter(|v| !v.is_empty())?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(raw)
        .ok()?;
    bytes.try_into().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::db::{tests::connect_with_crsqlite, SCHEMA_INIT_SQL};
    use crate::core::settings_service;

    #[tokio::test]
    async fn forced_e2ee_client_never_loads_legacy_sync_key() -> anyhow::Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "siku-mailbox-key-test-{}-{}",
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
        settings_service::set_device_setting(
            &db,
            crate::commands::e2ee::E2EE_STATE_SETTING,
            "none",
        )
        .await
        .map_err(anyhow::Error::msg)?;
        settings_service::set_device_setting(
            &db,
            crate::sync::onboarding::ACCOUNT_SYNC_KEY_SETTING,
            "legacy-key-placeholder",
        )
        .await
        .map_err(anyhow::Error::msg)?;

        assert!(
            crate::commands::e2ee::client_requires_e2ee(),
            "this client line must retire server-key sync"
        );
        assert!(
            load_sync_key(&db).await.is_none(),
            "forced E2EE clients must not use the server-issued legacy key"
        );

        sqlx::query("SELECT crsql_finalize()").execute(&db).await?;
        db.close().await;
        let _ = std::fs::remove_dir_all(dir);
        Ok(())
    }
}
