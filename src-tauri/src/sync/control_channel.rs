//! Ephemeral encrypted control channel for sync protocol metadata.
//!
//! Control messages (`Pull`, blob requests) are deliberately not written to
//! the mailbox or sent over the WebRTC data channel. They travel as opaque
//! `Relay` frames on a control-role WebSocket connection, encrypted with the
//! same account key as mailbox payloads. The relay only sees routing metadata
//! (`from_device_id`, `to_device_id`) and an opaque ciphertext.

use crate::sync::crypto;
use crate::sync::engine::SyncMessage;
use crate::sync::relay_client::RelayClient;
use crate::sync::types::RelayClientMsg;
use anyhow::{bail, Context, Result};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::json;

#[derive(Debug, Serialize, Deserialize)]
struct ControlEnvelope {
    v: u32,
    from_device_id: String,
    to_device_id: String,
    nonce: String,
    ciphertext: String,
}

/// These are the only message kinds allowed on the control plane. Data
/// messages must use the WebRTC data channel or the durable mailbox.
pub fn is_control_message(msg: &SyncMessage) -> bool {
    matches!(
        msg,
        SyncMessage::Pull
            | SyncMessage::AttachmentRequest { .. }
            | SyncMessage::AttachmentChunkRequest { .. }
    )
}

/// Encrypt a control message and send it as an ephemeral relay frame. The
/// relay never persists this frame; if the target is offline it is dropped
/// and the next connection re-issues the request.
pub fn send_control(
    relay: &RelayClient,
    key: &[u8; crypto::SYNC_KEY_LEN],
    from_device_id: &str,
    to_device_id: &str,
    msg: &SyncMessage,
) -> Result<()> {
    if !is_control_message(msg) {
        bail!(
            "refusing to send non-control message {} over control channel",
            msg.kind_name()
        );
    }
    let plaintext = serde_json::to_vec(msg).context("serialize control message")?;
    let (ciphertext, nonce) =
        crypto::encrypt_bytes(key, &plaintext).map_err(anyhow::Error::msg)?;
    let envelope = ControlEnvelope {
        v: 1,
        from_device_id: from_device_id.to_string(),
        to_device_id: to_device_id.to_string(),
        nonce: base64::engine::general_purpose::STANDARD.encode(nonce),
        ciphertext: base64::engine::general_purpose::STANDARD.encode(ciphertext),
    };
    let wire = base64::engine::general_purpose::STANDARD
        .encode(serde_json::to_vec(&envelope).context("serialize control envelope")?);
    relay.send(RelayClientMsg::Relay {
        payload: json!({
            "to_device_id": to_device_id,
            "ciphertext": wire,
            "ttl_seconds": 120,
        }),
    })?;
    Ok(())
}

/// Decrypt a `Relay` frame received on the control connection. The outer
/// `from_device_id`/`to_device_id` are supplied by the relay, while the
/// authenticated inner copy prevents cross-device replay.
pub fn decrypt_control(
    key: &[u8; crypto::SYNC_KEY_LEN],
    self_device_id: &str,
    relay_from_device_id: &str,
    relay_to_device_id: &str,
    wire_ciphertext: &str,
) -> Result<SyncMessage> {
    if relay_to_device_id != self_device_id {
        bail!("control message target does not match this device");
    }
    let wire = base64::engine::general_purpose::STANDARD
        .decode(wire_ciphertext)
        .context("decode control envelope")?;
    let envelope: ControlEnvelope =
        serde_json::from_slice(&wire).context("parse control envelope")?;
    if envelope.v != 1 {
        bail!("unsupported control envelope version {}", envelope.v);
    }
    if envelope.from_device_id != relay_from_device_id || envelope.to_device_id != self_device_id {
        bail!("control envelope identity mismatch");
    }
    let nonce = base64::engine::general_purpose::STANDARD
        .decode(envelope.nonce)
        .context("decode control nonce")?;
    let ciphertext = base64::engine::general_purpose::STANDARD
        .decode(envelope.ciphertext)
        .context("decode control ciphertext")?;
    let plaintext =
        crypto::decrypt_bytes(key, &nonce, &ciphertext).map_err(anyhow::Error::msg)?;
    let msg: SyncMessage = serde_json::from_slice(&plaintext).context("parse control message")?;
    if !is_control_message(&msg) {
        bail!(
            "control channel received non-control message {}",
            msg.kind_name()
        );
    }
    Ok(msg)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::engine::SyncMessage;

    #[tokio::test]
    async fn control_roundtrip_uses_opaque_relay_frame() -> anyhow::Result<()> {
        let key = crypto::generate_sync_key();
        let (tx, mut rx) =
            tokio::sync::mpsc::unbounded_channel::<RelayClientMsg>();
        let relay = RelayClient::new_for_test(tx);
        send_control(
            &relay,
            &key,
            "device-b",
            "device-a",
            &SyncMessage::AttachmentRequest {
                hashes: vec![("ab".repeat(32), "pdf".to_string())],
            },
        )?;
        let frame = rx.recv().await.ok_or_else(|| anyhow::anyhow!("no control frame"))?;
        let RelayClientMsg::Relay { payload } = frame else {
            anyhow::bail!("expected ephemeral relay frame");
        };
        let wire = payload
            .get("ciphertext")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow::anyhow!("missing ciphertext"))?;
        let decoded = decrypt_control(&key, "device-a", "device-b", "device-a", wire)?;
        match decoded {
            SyncMessage::AttachmentRequest { hashes } => {
                assert_eq!(hashes, vec![("ab".repeat(32), "pdf".to_string())]);
            }
            other => anyhow::bail!("unexpected decoded control: {}", other.kind_name()),
        }
        Ok(())
    }

    #[test]
    fn control_channel_rejects_data_messages() {
        let key = crypto::generate_sync_key();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<RelayClientMsg>();
        let relay = RelayClient::new_for_test(tx);
        let data = SyncMessage::FullSnapshot {
            statements: vec!["INSERT INTO notes VALUES (1)".to_string()],
        };
        assert!(send_control(&relay, &key, "device-a", "device-b", &data).is_err());
    }
}
