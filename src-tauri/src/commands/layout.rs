//! Optional AI layout commands (PDF | Markdown).
//!
//! Device-local only: the result is derived from the current PDF and the
//! configured model. It is never synced.

use std::collections::HashMap;
use std::sync::Mutex;

use once_cell::sync::Lazy;
use tauri::{Emitter, State};
use tokio::task::AbortHandle;

use crate::core::{llm_provider_service, paper_service};
use crate::pdf::layout::{generate_layout, LayoutConfig, LayoutPageEvent, LayoutStartEvent, LayoutStreamEvent, PaperLayout, PROMPT_VERSION};

/// Cheap cache key: metadata only. Never read or hash the PDF on the UI path.
/// A changed mtime/size invalidates the cache without blocking on a large file.
fn source_hash(path: &std::path::Path, model: &str) -> String {
    let (size, modified) = std::fs::metadata(path)
        .map(|m| {
            let modified = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_millis())
                .unwrap_or(0);
            (m.len(), modified)
        })
        .unwrap_or((0, 0));
    format!("{size}:{modified}:{model}:{PROMPT_VERSION}")
}

fn normalized_layout(mut layout: PaperLayout, page_count: Option<i32>) -> PaperLayout {
    let expected = page_count.unwrap_or(0).max(0) as usize;
    if expected > 0
        && (layout.pages.len() < expected || layout.pages.iter().any(|p| p.error.is_some()))
    {
        layout.complete = false;
    }
    layout
}

static LAYOUT_ABORTS: Lazy<Mutex<HashMap<String, AbortHandle>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));

const LAYOUT_DPI: i32 = 150;
const LAYOUT_MAX_TOKENS: i32 = 24000;

/// AI layout follows the starred default provider — the same model used by
/// translation, RAG, PDF region detection and the agent.
async fn layout_config(db: &sqlx::SqlitePool) -> Result<LayoutConfig, String> {
    let llm = llm_provider_service::load_default_llm_config(db).await?;
    if !llm.is_vision {
        return Err("当前星标模型未启用视觉能力，请在模型提供商设置中勾选视觉".into());
    }
    Ok(LayoutConfig {
        base_url: llm.base_url,
        api_key: llm.api_key,
        model: llm.model,
        dpi: LAYOUT_DPI,
        max_tokens: LAYOUT_MAX_TOKENS,
        proxy: llm.proxy,
    })
}

#[tauri::command]
pub async fn paper_layout_get(
    state: State<'_, crate::AppState>,
    id: String,
) -> Result<Option<PaperLayout>, String> {
    let paper = paper_service::get_paper(&state.db, &id)
        .await
        .map_err(|e| e.to_string())?;
    let Some(rel) = paper.file_path.as_deref() else { return Ok(None) };
    let path = crate::file_store::resolve_blob_path(&state.app_data_dir, rel);
    if !path.exists() { return Ok(None); }
    let row: Option<(String, String)> = sqlx::query_as(
        "SELECT prompt_version, layout_json FROM paper_layouts WHERE paper_id = ?",
    )
    .bind(&id)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| format!("db: {e}"))?;
    match row {
        Some((version, json)) if version == PROMPT_VERSION => {
            let layout: PaperLayout = serde_json::from_str(&json).map_err(|e| format!("layout cache: {e}"))?;
            Ok(Some(normalized_layout(layout, paper.page_count)))
        }
        _ => Ok(None),
    }
}

#[tauri::command]
pub async fn paper_layout_generate(
    app: tauri::AppHandle,
    state: State<'_, crate::AppState>,
    id: String,
    force: Option<bool>,
) -> Result<PaperLayout, String> {
    let paper = paper_service::get_paper(&state.db, &id)
        .await
        .map_err(|e| e.to_string())?;
    let rel = paper
        .file_path
        .as_deref()
        .ok_or_else(|| "该文献没有关联的 PDF 文件".to_string())?;
    let path = crate::file_store::resolve_blob_path(&state.app_data_dir, rel);
    if !path.exists() {
        return Err(format!("PDF 文件不存在: {path:?}"));
    }
    let cfg = layout_config(&state.db).await?;
    let hash = source_hash(&path, &cfg.model);

    if !force.unwrap_or(false) {
        let row: Option<(String, String)> = sqlx::query_as(
            "SELECT source_hash, layout_json FROM paper_layouts WHERE paper_id = ?",
        )
        .bind(&id)
        .fetch_optional(&state.db)
        .await
        .map_err(|e| format!("db: {e}"))?;
        if let Some((cached_hash, json)) = row {
            if cached_hash == hash {
                if let Ok(layout) = serde_json::from_str::<PaperLayout>(&json) {
                    let layout = normalized_layout(layout, paper.page_count);
                    if layout.complete {
                        return Ok(layout);
                    }
                }
            }
        }
    }

    // Resume an interrupted document instead of redoing pages already cached.
    let existing: Option<PaperLayout> = if force.unwrap_or(false) {
        None
    } else {
        let row: Option<(String, String)> = sqlx::query_as(
            "SELECT source_hash, layout_json FROM paper_layouts WHERE paper_id = ?",
        )
        .bind(&id)
        .fetch_optional(&state.db)
        .await
        .map_err(|e| format!("db: {e}"))?;
        match row {
            // Resume even if the cache was written by an older hash scheme.
            // The explicit "continue" action wins; "regenerate" (force) still
            // rebuilds everything.
            Some((_cached_hash, json)) => {
                serde_json::from_str::<PaperLayout>(&json)
                    .ok()
                    .filter(|l| l.prompt_version == PROMPT_VERSION)
                    .map(|l| normalized_layout(l, paper.page_count))
                    .filter(|l| !l.complete)
            }
            _ => None,
        }
    };

    let cancel_key = format!("layout:{id}");
    let cancel = tokio_util::sync::CancellationToken::new();
    {
        let mut tokens = state.cancel_tokens.lock().await;
        tokens.insert(cancel_key.clone(), cancel.clone());
    }

    let total_pages = crate::pdf::extractor::extract_layout_pages(&path)
        .map(|pages| pages.len())
        .unwrap_or(0);
    let _ = app.emit(
        "paper:layout-start",
        LayoutStartEvent {
            paper_id: id.clone(),
            model: cfg.model.clone(),
            prompt_version: PROMPT_VERSION.to_string(),
            total: total_pages,
            done: existing.as_ref().map(|l| l.pages.len()).unwrap_or(0),
        },
    );

    let out_dir = state.app_data_dir.join("layout_assets").join(&id);
    let event_paper_id = id.clone();
    let event_model = cfg.model.clone();
    let (partial_tx, mut partial_rx) = tokio::sync::mpsc::unbounded_channel::<(
        crate::pdf::layout::LayoutPageResult,
        usize,
        usize,
        serde_json::Value,
    )>();

    // Persist after every page (complete=0) so quitting the app or closing the
    // panel never loses an already-rendered page.
    let partial_db = state.db.clone();
    let partial_id = id.clone();
    let partial_hash = hash.clone();
    let partial_model = cfg.model.clone();
    let (existing_pages, existing_frontmatter) = existing
        .as_ref()
        .map(|l| (l.pages.clone(), l.frontmatter.clone()))
        .unwrap_or_default();
    let writer = tokio::spawn(async move {
        let mut pages: std::collections::BTreeMap<u16, crate::pdf::layout::LayoutPageResult> =
            existing_pages.into_iter().map(|p| (p.page, p)).collect();
        let mut frontmatter = existing_frontmatter;
        while let Some((page, done, total, fm)) = partial_rx.recv().await {
            let _ = (done, total);
            pages.insert(page.page, page);
            if fm.as_object().map(|o| !o.is_empty()).unwrap_or(false) {
                frontmatter = fm;
            }
            let partial = PaperLayout {
                paper_id: partial_id.clone(),
                model: partial_model.clone(),
                prompt_version: PROMPT_VERSION.to_string(),
                frontmatter: frontmatter.clone(),
                pages: pages.values().cloned().collect(),
                complete: false,
            };
            let Ok(json) = serde_json::to_string(&partial) else { continue };
            let now = crate::core::time::now_iso();
            let _ = sqlx::query(
                "INSERT INTO paper_layouts
                   (paper_id, source_hash, model, prompt_version, layout_json, complete, created_at)
                 VALUES (?, ?, ?, ?, ?, 0, ?)
                 ON CONFLICT(paper_id) DO UPDATE SET
                   source_hash = excluded.source_hash,
                   model = excluded.model,
                   prompt_version = excluded.prompt_version,
                   layout_json = excluded.layout_json,
                   complete = 0,
                   created_at = excluded.created_at",
            )
            .bind(&partial_id)
            .bind(&partial_hash)
            .bind(&partial_model)
            .bind(PROMPT_VERSION)
            .bind(&json)
            .bind(&now)
            .execute(&partial_db)
            .await;
        }
    });

    let stream_app = app.clone();
    let stream_paper_id = id.clone();
    let mut on_stream = move |page: u16, kind: &str, delta: &str, elapsed_ms: u64| {
        let _ = stream_app.emit(
            "paper:layout-stream",
            LayoutStreamEvent {
                paper_id: stream_paper_id.clone(),
                page,
                kind: kind.to_string(),
                delta: delta.to_string(),
                elapsed_ms,
            },
        );
    };
    let page_tx = partial_tx.clone();
    let mut on_page = move |layout: crate::pdf::layout::LayoutPageResult, done: usize, total: usize, frontmatter: serde_json::Value| {
        let _ = page_tx.send((layout.clone(), done, total, frontmatter.clone()));
        let _ = app.emit(
            "paper:layout-page",
            LayoutPageEvent {
                paper_id: event_paper_id.clone(),
                page: layout.page,
                total,
                done,
                model: event_model.clone(),
                prompt_version: PROMPT_VERSION.to_string(),
                frontmatter,
                layout,
            },
        );
    };
    let task_path = path.clone();
    let task_id = id.clone();
    let task_cfg = cfg.clone();
    let task_out_dir = out_dir.clone();
    let task_existing = existing.clone();
    let task_cancel = cancel.clone();
    let task = tokio::spawn(async move {
        generate_layout(
            &task_path,
            &task_id,
            &task_cfg,
            &task_out_dir,
            task_existing.as_ref(),
            &task_cancel,
            &mut on_page,
            &mut on_stream,
        )
        .await
    });
    let abort = task.abort_handle();
    LAYOUT_ABORTS.lock().unwrap().insert(id.clone(), abort);
    let layout_result = match task.await {
        Ok(result) => result,
        Err(e) => Err(crate::core::error::SikuError::PdfParse(format!(
            "layout generation cancelled or aborted: {e}"
        ))),
    };
    drop(partial_tx);
    let _ = writer.await;
    LAYOUT_ABORTS.lock().unwrap().remove(&id);
    state.cancel_tokens.lock().await.remove(&cancel_key);
    let layout = layout_result.map_err(|e| e.to_string())?;
    let json = serde_json::to_string(&layout).map_err(|e| format!("layout json: {e}"))?;
    let now = crate::core::time::now_iso();
    sqlx::query(
        "INSERT INTO paper_layouts
           (paper_id, source_hash, model, prompt_version, layout_json, complete, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT(paper_id) DO UPDATE SET
           source_hash = excluded.source_hash,
           model = excluded.model,
           prompt_version = excluded.prompt_version,
           layout_json = excluded.layout_json,
           complete = excluded.complete,
           created_at = excluded.created_at",
    )
    .bind(&id)
    .bind(&hash)
    .bind(&cfg.model)
    .bind(PROMPT_VERSION)
    .bind(&json)
    .bind(if layout.complete { 1i32 } else { 0i32 })
    .bind(&now)
    .execute(&state.db)
    .await
    .map_err(|e| format!("db: {e}"))?;
    Ok(layout)
}

#[tauri::command]
pub async fn paper_layout_cancel(
    state: State<'_, crate::AppState>,
    id: String,
) -> Result<(), String> {
    let key = format!("layout:{id}");
    if let Some(abort) = LAYOUT_ABORTS.lock().unwrap().remove(&id) {
        abort.abort();
    }
    let tokens = state.cancel_tokens.lock().await;
    if let Some(token) = tokens.get(&key) {
        token.cancel();
    }
    Ok(())
}
