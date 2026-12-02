use tauri::{AppHandle, State};
use tracing::instrument;

use crate::AppState;

/// Translate a single text segment (uses cache)
#[tauri::command]
#[instrument(skip(state))]
pub async fn translate_text(
    state: State<'_, AppState>,
    text: String,
    source_lang: Option<String>,
    target_lang: Option<String>,
    force: Option<bool>,
) -> Result<String, String> {
    crate::ai::translation::service::translate_text(
        &state.db,
        &text,
        source_lang.as_deref(),
        target_lang.as_deref(),
        force.unwrap_or(false),
    )
    .await
}

/// Stream-translate a single text segment (uses cache).
///
/// Deltas are emitted as `translation:event` payloads tagged with
/// `request_id` for live display; the full translation is returned as the
/// command result. See `translate_text_stream` in the service module.
#[tauri::command]
#[instrument(skip(state, app_handle))]
pub async fn translate_text_stream(
    app_handle: AppHandle,
    state: State<'_, AppState>,
    text: String,
    source_lang: Option<String>,
    target_lang: Option<String>,
    request_id: String,
) -> Result<String, String> {
    crate::ai::translation::service::translate_text_stream(
        &app_handle,
        &state.db,
        &text,
        source_lang.as_deref(),
        target_lang.as_deref(),
        &request_id,
    )
    .await
}

/// Clear translation cache
#[tauri::command]
#[instrument(skip(state))]
pub async fn translation_clear_cache(
    state: State<'_, AppState>,
    model: Option<String>,
) -> Result<u64, String> {
    crate::ai::translation::cache::clear(&state.db, model.as_deref()).await
}

/// Look up cached translations for a batch of texts (no LLM calls).
#[tauri::command]
#[instrument(skip(state, texts))]
pub async fn translation_lookup_cached(
    state: State<'_, AppState>,
    texts: Vec<String>,
    target_lang: Option<String>,
) -> Result<Vec<Option<String>>, String> {
    crate::ai::translation::service::lookup_cached_batch(
        &state.db,
        &texts,
        target_lang.as_deref(),
    )
    .await
}

/// Batch-translate texts (reader full-text translation). Progress is emitted
/// as `translation:batch-event` payloads tagged with `request_id`; cancel via
/// `translation_cancel_batch`. Resolves when the batch finishes (or is
/// cancelled); per-item failures are reported as events, not command errors.
#[tauri::command]
#[instrument(skip(state, app_handle, texts))]
pub async fn translation_translate_batch(
    app_handle: AppHandle,
    state: State<'_, AppState>,
    texts: Vec<String>,
    target_lang: Option<String>,
    request_id: String,
    paper_id: Option<String>,
    title: Option<String>,
    keys: Option<Vec<String>>,
    kind: Option<String>,
    concurrency: Option<u32>,
) -> Result<(), String> {
    let key = format!("translation-batch:{request_id}");
    let token = tokio_util::sync::CancellationToken::new();
    {
        let mut tokens = state.cancel_tokens.lock().await;
        tokens.insert(key.clone(), token.clone());
    }
    let result = crate::ai::translation::service::translate_texts_batch(
        &app_handle,
        &state.db,
        texts,
        target_lang.as_deref(),
        &request_id,
        paper_id.as_deref(),
        title.as_deref(),
        keys.unwrap_or_default(),
        kind.as_deref().unwrap_or("text"),
        concurrency.unwrap_or(2) as usize,
        token,
    )
    .await;
    state.cancel_tokens.lock().await.remove(&key);
    result
}

/// Cancel an in-flight batch translation.
#[tauri::command]
#[instrument(skip(state))]
pub async fn translation_cancel_batch(
    state: State<'_, AppState>,
    request_id: String,
) -> Result<(), String> {
    let key = format!("translation-batch:{request_id}");
    let tokens = state.cancel_tokens.lock().await;
    if let Some(token) = tokens.get(&key) {
        token.cancel();
    }
    Ok(())
}

/// Translate a full semantic flow while preserving `[[BLOCK:id]]` markers.
#[tauri::command]
#[instrument(skip(state))]
pub async fn translation_translate_marked(
    state: State<'_, AppState>,
    text: String,
    target_lang: Option<String>,
    force: Option<bool>,
) -> Result<String, String> {
    crate::ai::translation::service::translate_text_marked(
        &state.db,
        &text,
        target_lang.as_deref(),
        force.unwrap_or(false),
    )
    .await
}

/// Active/recent translation jobs for task-center hydration after restart.
#[tauri::command]
#[instrument(skip(state))]
pub async fn translation_jobs_active(
    state: State<'_, AppState>,
) -> Result<Vec<serde_json::Value>, String> {
    let rows: Vec<(String, String, String, i64, i64, i64, String, String)> = sqlx::query_as(
        "SELECT request_id, paper_id, title, total, done, failed, status, kind
         FROM translation_jobs
         WHERE status IN ('running', 'interrupted')
         ORDER BY updated_at DESC LIMIT 30",
    )
    .fetch_all(&state.db)
    .await
    .map_err(|e| e.to_string())?;
    Ok(rows.into_iter().map(|(request_id, paper_id, title, total, done, failed, status, kind)| {
        serde_json::json!({
            "request_id": request_id,
            "paper_id": paper_id,
            "title": title,
            "total": total,
            "done": done,
            "failed": failed,
            "status": status,
            "kind": kind,
        })
    }).collect())
}

/// Latest translation job + per-item snapshot for Reader recovery.
#[tauri::command]
#[instrument(skip(state))]
pub async fn translation_job_get(
    state: State<'_, AppState>,
    paper_id: String,
) -> Result<Option<serde_json::Value>, String> {
    let row: Option<(String, String, String, i64, i64, i64, String, String)> = sqlx::query_as(
        "SELECT request_id, paper_id, title, total, done, failed, status, kind
         FROM translation_jobs WHERE paper_id = ? ORDER BY updated_at DESC LIMIT 1",
    )
    .bind(&paper_id)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| e.to_string())?;
    let Some((request_id, paper_id, title, total, done, failed, status, kind)) = row else { return Ok(None); };
    let items: Vec<(String, String, String, String)> = sqlx::query_as(
        "SELECT item_key, source_text, translated_text, status
         FROM translation_job_items WHERE request_id = ? ORDER BY item_key",
    )
    .bind(&request_id)
    .fetch_all(&state.db)
    .await
    .map_err(|e| e.to_string())?;
    Ok(Some(serde_json::json!({
        "request_id": request_id,
        "paper_id": paper_id,
        "title": title,
        "total": total,
        "done": done,
        "failed": failed,
        "status": status,
        "kind": kind,
        "items": items.into_iter().map(|(item_key, source_text, translated_text, status)| serde_json::json!({
            "item_key": item_key,
            "source_text": source_text,
            "translated_text": translated_text,
            "status": status,
        })).collect::<Vec<_>>(),
    })))
}

#[derive(serde::Deserialize)]
pub struct TableCellInput {
    pub key: String,
    pub text: String,
}

#[derive(serde::Serialize)]
pub struct TableCellOutput {
    pub key: String,
    pub text: String,
}

/// Translate table cells as structured JSON. The model never emits table
/// syntax; the caller rebuilds the Markdown table from the keyed cells.
#[tauri::command]
#[instrument(skip(state, cells))]
pub async fn translation_translate_table_cells(
    state: State<'_, AppState>,
    cells: Vec<TableCellInput>,
    target_lang: Option<String>,
    force: Option<bool>,
) -> Result<Vec<TableCellOutput>, String> {
    crate::ai::translation::service::translate_table_cells(
        &state.db,
        cells.into_iter().map(|c| (c.key, c.text)).collect(),
        target_lang.as_deref(),
        force.unwrap_or(false),
    )
    .await
    .map(|out| out.into_iter().map(|(key, text)| TableCellOutput { key, text }).collect())
}
