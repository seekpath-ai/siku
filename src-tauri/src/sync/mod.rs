pub mod attachments;
pub mod crdt;
pub mod crypto;
pub mod control_channel;
#[allow(unused_imports)]
pub use siku_e2ee as e2ee;
pub mod engine;
pub mod lan_discovery;
pub mod local_signaling;
pub mod mailbox_client;
pub mod onboarding;
pub mod relay_client;
pub mod types;
pub mod webrtc_peer;

#[allow(unused_imports)]
pub use engine::SyncEngine;
#[allow(unused_imports)]
pub use webrtc_peer::{start_sync_session, SyncSession};

/// Event emitted after remote changes (changeset or snapshot) were applied to
/// the local database. Payload is the number of applied rows/statements. The
/// frontend listens, debounces, and reloads the affected views.
pub const REMOTE_APPLIED_EVENT: &str = "sync:remote_applied";
/// Emitted when this device adopts a newer E2EE key version after another
/// device performed an all-device root rotation. The frontend can then prompt
/// the user to restore the latest encrypted snapshot.
pub const E2EE_KEY_VERSION_ADOPTED_EVENT: &str = "e2ee:key_version_adopted";
/// Progress for a full encrypted snapshot build/upload (database + blobs).
pub const E2EE_SNAPSHOT_PROGRESS_EVENT: &str = "e2ee:snapshot_progress";
/// Progress for downloading and applying the latest encrypted snapshot on a
/// new or rotated device. Payload is an object-count progress plus bytes ready.
pub const E2EE_RESTORE_PROGRESS_EVENT: &str = "e2ee:restore_progress";

/// App handle used to emit sync events. Sync code runs in detached tasks with
/// no access to a handle, so it is registered once at app startup.
static APP_HANDLE: std::sync::OnceLock<tauri::AppHandle> = std::sync::OnceLock::new();

pub fn register_app_handle(handle: tauri::AppHandle) {
    let _ = APP_HANDLE.set(handle);
}

pub(crate) fn emit_remote_applied(count: i64) {
    if let Some(h) = APP_HANDLE.get() {
        use tauri::Emitter as _;
        let _ = h.emit(REMOTE_APPLIED_EVENT, count);
    }
}

pub(crate) fn emit_e2ee_key_version_adopted(key_version: u32) {
    if let Some(h) = APP_HANDLE.get() {
        use tauri::Emitter as _;
        let _ = h.emit(
            E2EE_KEY_VERSION_ADOPTED_EVENT,
            serde_json::json!({ "key_version": key_version }),
        );
    }
}

pub(crate) fn emit_e2ee_snapshot_progress(phase: &str, done_bytes: u64, total_bytes: u64) {
    if let Some(h) = APP_HANDLE.get() {
        use tauri::Emitter as _;
        let _ = h.emit(
            E2EE_SNAPSHOT_PROGRESS_EVENT,
            serde_json::json!({
                "phase": phase,
                "done_bytes": done_bytes,
                "total_bytes": total_bytes,
            }),
        );
    }
}


pub(crate) fn emit_e2ee_restore_progress(
    phase: &str,
    objects_done: usize,
    objects_total: usize,
    bytes_done: u64,
    cache_hits: usize,
) {
    if let Some(h) = APP_HANDLE.get() {
        use tauri::Emitter as _;
        let _ = h.emit(
            E2EE_RESTORE_PROGRESS_EVENT,
            serde_json::json!({
                "phase": phase,
                "objects_done": objects_done,
                "objects_total": objects_total,
                "bytes_done": bytes_done,
                "cache_hits": cache_hits,
            }),
        );
    }
}
