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
use crate::pdf::layout::{generate_layout, LayoutConfig, LayoutPageEvent, LayoutPageResult, LayoutStartEvent, LayoutStreamEvent, PaperLayout, PROMPT_VERSION};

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


#[derive(Debug, Clone, serde::Serialize)]
pub struct LayoutSummary {
    pub paper_id: String,
    pub model: String,
    pub prompt_version: String,
    pub total_pages: usize,
    pub done_pages: usize,
    pub complete: bool,
    pub frontmatter: serde_json::Value,
    pub pages: Vec<LayoutPageMeta>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct LayoutPageMeta {
    pub page: u16,
    pub status: String,
}

async fn migrate_legacy_layout(db: &sqlx::SqlitePool, id: &str) -> Result<(), String> {
    let pages_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM paper_layout_pages WHERE paper_id = ?")
        .bind(id)
        .fetch_one(db)
        .await
        .map_err(|e| format!("db: {e}"))?;
    if pages_count > 0 { return Ok(()); }
    let legacy: Option<(String, String, String)> = sqlx::query_as(
        "SELECT layout_json, frontmatter_json, prompt_version FROM paper_layouts WHERE paper_id = ?",
    )
    .bind(id)
    .fetch_optional(db)
    .await
    .map_err(|e| format!("db: {e}"))?;
    let Some((json, _, _)) = legacy else { return Ok(()) };
    if json.trim().is_empty() || json == "{}" { return Ok(()); }
    let Ok(layout) = serde_json::from_str::<PaperLayout>(&json) else { return Ok(()) };
    let total = layout.pages.len();
    let mut done = 0usize;
    for page in &layout.pages {
        let page_json = serde_json::to_string(page).map_err(|e| e.to_string())?;
        let status = if page.error.is_some() { "error" } else { "done" };
        if status == "done" { done += 1; }
        sqlx::query(
            "INSERT INTO paper_layout_pages (paper_id,page,status,page_json,diagnostics_json,request_json,updated_at)
             VALUES (?,?,?,?, '{}', '{}', ?)
             ON CONFLICT(paper_id,page) DO UPDATE SET status=excluded.status,page_json=excluded.page_json,updated_at=excluded.updated_at",
        )
        .bind(id).bind(page.page as i64).bind(status).bind(page_json)
        .bind(crate::core::time::now_iso())
        .execute(db).await.map_err(|e| format!("db: {e}"))?;
    }
    let front = serde_json::to_string(&layout.frontmatter).unwrap_or_else(|_| "{}".into());
    sqlx::query(
        "UPDATE paper_layouts SET layout_json='{}', frontmatter_json=?, total_pages=?, done_pages=?, complete=?, updated_at=? WHERE paper_id=?",
    )
    .bind(front).bind(total as i64).bind(done as i64).bind(if layout.complete && done == total {1} else {0})
    .bind(crate::core::time::now_iso()).bind(id)
    .execute(db).await.map_err(|e| format!("db: {e}"))?;
    Ok(())
}

async fn load_page_rows(db: &sqlx::SqlitePool, id: &str) -> Result<Vec<LayoutPageResult>, String> {
    let rows: Vec<(String,)> = sqlx::query_as(
        "SELECT page_json FROM paper_layout_pages WHERE paper_id = ? ORDER BY page",
    )
    .bind(id)
    .fetch_all(db)
    .await
    .map_err(|e| format!("db: {e}"))?;
    let mut pages = Vec::new();
    for (json,) in rows {
        if let Ok(page) = serde_json::from_str::<LayoutPageResult>(&json) { pages.push(page); }
    }
    Ok(pages)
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
pub async fn paper_layout_summary(
    state: State<'_, crate::AppState>,
    id: String,
) -> Result<Option<LayoutSummary>, String> {
    let paper = paper_service::get_paper(&state.db, &id).await.map_err(|e| e.to_string())?;
    migrate_legacy_layout(&state.db, &id).await?;
    let meta: Option<(String, String, i64, i64, i64, String)> = sqlx::query_as(
        "SELECT model, prompt_version, total_pages, done_pages, complete, frontmatter_json
         FROM paper_layouts WHERE paper_id = ?",
    )
    .bind(&id)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| format!("db: {e}"))?;
    let Some((model, prompt_version, total_pages, done_pages, complete, front)) = meta else {
        return Ok(None);
    };
    if prompt_version != PROMPT_VERSION { return Ok(None); }
    let rows: Vec<(i64, String)> = sqlx::query_as(
        "SELECT page, status FROM paper_layout_pages WHERE paper_id = ? ORDER BY page",
    )
    .bind(&id)
    .fetch_all(&state.db)
    .await
    .map_err(|e| format!("db: {e}"))?;
    let pages = rows.into_iter().map(|(page, status)| LayoutPageMeta { page: page as u16, status }).collect();
    Ok(Some(LayoutSummary {
        paper_id: id,
        model,
        prompt_version,
        total_pages: total_pages.max(paper.page_count.unwrap_or(0) as i64) as usize,
        done_pages: done_pages as usize,
        complete: complete != 0,
        frontmatter: serde_json::from_str(&front).unwrap_or_else(|_| serde_json::json!({})),
        pages,
    }))
}

#[tauri::command]
pub async fn paper_layout_page(
    state: State<'_, crate::AppState>,
    id: String,
    page: u16,
) -> Result<Option<LayoutPageResult>, String> {
    migrate_legacy_layout(&state.db, &id).await?;
    let row: Option<(String,)> = sqlx::query_as(
        "SELECT page_json FROM paper_layout_pages WHERE paper_id = ? AND page = ?",
    )
    .bind(&id)
    .bind(page as i64)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| format!("db: {e}"))?;
    match row {
        Some((json,)) => serde_json::from_str(&json).map(Some).map_err(|e| format!("layout page: {e}")),
        None => Ok(None),
    }
}

#[tauri::command]
pub async fn paper_layout_request(
    state: State<'_, crate::AppState>,
    id: String,
    page: u16,
) -> Result<Option<serde_json::Value>, String> {
    let path = state
        .app_data_dir
        .join("layout_assets")
        .join(&id)
        .join(format!("request-{page:03}.json"));
    if !path.exists() { return Ok(None); }
    let text = std::fs::read_to_string(&path).map_err(|e| format!("read request: {e}"))?;
    let value = serde_json::from_str(&text).map_err(|e| format!("parse request: {e}"))?;
    Ok(Some(value))
}

#[tauri::command]
pub async fn paper_layout_generate(
    app: tauri::AppHandle,
    state: State<'_, crate::AppState>,
    id: String,
    force: Option<bool>,
    pages: Option<Vec<u16>>,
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

    migrate_legacy_layout(&state.db, &id).await?;
    let target_pages: Option<std::collections::HashSet<u16>> = pages
        .as_ref()
        .map(|v| v.iter().copied().collect::<std::collections::HashSet<_>>());
    let force_all = force.unwrap_or(false) && target_pages.is_none();

    let meta: Option<(String, String, i64, String)> = sqlx::query_as(
        "SELECT model, prompt_version, complete, frontmatter_json FROM paper_layouts WHERE paper_id = ?",
    )
    .bind(&id)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| format!("db: {e}"))?;
    let meta_matches = meta.as_ref().is_some_and(|(m, v, _, _)| m == &cfg.model && v == PROMPT_VERSION);
    let mut existing_pages = if meta_matches {
        load_page_rows(&state.db, &id).await?
    } else {
        // Model/prompt changed: stale page rows must not count toward the new
        // document's done_pages.
        let _ = sqlx::query("DELETE FROM paper_layout_pages WHERE paper_id = ?")
            .bind(&id)
            .execute(&state.db)
            .await;
        Vec::new()
    };
    if force_all {
        existing_pages.clear();
    }
    if let Some(target) = &target_pages {
        existing_pages.retain(|p| !target.contains(&p.page));
        for page in target {
            let _ = sqlx::query("DELETE FROM paper_layout_pages WHERE paper_id = ? AND page = ?")
                .bind(&id)
                .bind(*page as i64)
                .execute(&state.db)
                .await;
        }
    } else if force.unwrap_or(false) {
        let _ = sqlx::query("DELETE FROM paper_layout_pages WHERE paper_id = ?")
            .bind(&id)
            .execute(&state.db)
            .await;
    }
    let complete_cached = meta_matches
        && meta.as_ref().map(|(_, _, c, _)| *c != 0).unwrap_or(false)
        && target_pages.is_none()
        && !force.unwrap_or(false);
    if complete_cached {
        let frontmatter = meta
            .as_ref()
            .map(|(_, _, _, f)| serde_json::from_str(f).unwrap_or_else(|_| serde_json::json!({})))
            .unwrap_or_else(|| serde_json::json!({}));
        return Ok(PaperLayout {
            paper_id: id,
            model: cfg.model,
            prompt_version: PROMPT_VERSION.to_string(),
            frontmatter,
            pages: existing_pages,
            complete: true,
        });
    }
    let existing_frontmatter = meta
        .as_ref()
        .map(|(_, _, _, f)| serde_json::from_str(f).unwrap_or_else(|_| serde_json::json!({})))
        .unwrap_or_else(|| serde_json::json!({}));
    let existing = Some(PaperLayout {
        paper_id: id.clone(),
        model: cfg.model.clone(),
        prompt_version: PROMPT_VERSION.to_string(),
        frontmatter: existing_frontmatter.clone(),
        pages: existing_pages,
        complete: false,
    });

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

    // Persist each page independently. The old implementation rewrote the
    // whole document JSON after every page; the page table removes that write
    // amplification and keeps cache reads layered.
    let partial_db = state.db.clone();
    let partial_id = id.clone();
    let partial_hash = hash.clone();
    let partial_model = cfg.model.clone();
    let partial_total = total_pages as i64;
    let writer = tokio::spawn(async move {
        let mut frontmatter = existing_frontmatter;
        while let Some((page, _done, _total, fm)) = partial_rx.recv().await {
            if fm.as_object().map(|o| !o.is_empty()).unwrap_or(false) {
                frontmatter = fm;
            }
            let status = if page.error.is_some() { "error" } else { "done" };
            let page_json = serde_json::to_string(&page).unwrap_or_else(|_| "{}".into());
            let diagnostics = serde_json::to_string(&serde_json::json!({
                "diagnostics": page.diagnostics,
                "error": page.error,
            }))
            .unwrap_or_else(|_| "{}".into());
            let now = crate::core::time::now_iso();
            let _ = sqlx::query(
                "INSERT INTO paper_layout_pages
                   (paper_id, page, status, page_json, diagnostics_json, request_json, updated_at)
                 VALUES (?, ?, ?, ?, ?, '{}', ?)
                 ON CONFLICT(paper_id, page) DO UPDATE SET
                   status = excluded.status,
                   page_json = excluded.page_json,
                   diagnostics_json = excluded.diagnostics_json,
                   updated_at = excluded.updated_at",
            )
            .bind(&partial_id)
            .bind(page.page as i64)
            .bind(status)
            .bind(&page_json)
            .bind(&diagnostics)
            .bind(&now)
            .execute(&partial_db)
            .await;
            let done: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM paper_layout_pages WHERE paper_id = ? AND status = 'done'",
            )
            .bind(&partial_id)
            .fetch_one(&partial_db)
            .await
            .unwrap_or(0);
            let front = serde_json::to_string(&frontmatter).unwrap_or_else(|_| "{}".into());
            let _ = sqlx::query(
                "INSERT INTO paper_layouts
                   (paper_id, source_hash, model, prompt_version, layout_json, complete,
                    total_pages, done_pages, frontmatter_json, updated_at, created_at)
                 VALUES (?, ?, ?, ?, '{}', 0, ?, ?, ?, ?, ?)
                 ON CONFLICT(paper_id) DO UPDATE SET
                   source_hash = excluded.source_hash,
                   model = excluded.model,
                   prompt_version = excluded.prompt_version,
                   complete = 0,
                   total_pages = excluded.total_pages,
                   done_pages = excluded.done_pages,
                   frontmatter_json = excluded.frontmatter_json,
                   updated_at = excluded.updated_at",
            )
            .bind(&partial_id)
            .bind(&partial_hash)
            .bind(&partial_model)
            .bind(PROMPT_VERSION)
            .bind(partial_total)
            .bind(done)
            .bind(front)
            .bind(&now)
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
    let now = crate::core::time::now_iso();
    let front = serde_json::to_string(&layout.frontmatter).unwrap_or_else(|_| "{}".into());
    let done_pages: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM paper_layout_pages WHERE paper_id = ? AND status = 'done'",
    )
    .bind(&id)
    .fetch_one(&state.db)
    .await
    .unwrap_or(0);
    sqlx::query(
        "UPDATE paper_layouts SET
           source_hash = ?, model = ?, prompt_version = ?, layout_json = '{}',
           complete = ?, total_pages = ?, done_pages = ?, frontmatter_json = ?, updated_at = ?
         WHERE paper_id = ?",
    )
    .bind(&hash)
    .bind(&cfg.model)
    .bind(PROMPT_VERSION)
    .bind(if layout.complete { 1i32 } else { 0i32 })
    .bind(total_pages as i64)
    .bind(done_pages)
    .bind(&front)
    .bind(&now)
    .bind(&id)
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

fn artifact_dir(state: &crate::AppState, id: &str) -> std::path::PathBuf {
    state.app_data_dir.join("layout_assets").join(id)
}

fn artifact_source(state: &crate::AppState, id: &str, page: u16, kind: &str) -> Option<std::path::PathBuf> {
    let dir = artifact_dir(state, id);
    let path = match kind {
        "request" => dir.join(format!("request-{page:03}.json")),
        "response" => dir.join(format!("response-{page:03}.txt")),
        "reasoning" => dir.join(format!("reasoning-{page:03}.txt")),
        "image" => dir.join(format!("page-{page:03}.png")),
        _ => return None,
    };
    path.exists().then_some(path)
}

#[tauri::command]
pub async fn paper_layout_export(
    state: State<'_, crate::AppState>,
    id: String,
    page: u16,
    kind: String,
    dest: String,
) -> Result<(), String> {
    if kind == "diagnostics" {
        let row: Option<(String,)> = sqlx::query_as(
            "SELECT diagnostics_json FROM paper_layout_pages WHERE paper_id = ? AND page = ?",
        )
        .bind(&id)
        .bind(page as i64)
        .fetch_optional(&state.db)
        .await
        .map_err(|e| format!("db: {e}"))?;
        let Some((json,)) = row else { return Err("该页没有诊断数据".into()); };
        if let Some(parent) = std::path::Path::new(&dest).parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        return std::fs::write(&dest, json).map_err(|e| e.to_string());
    }
    let src = artifact_source(&state, &id, page, &kind)
        .ok_or_else(|| format!("没有找到 {kind} 文件"))?;
    if let Some(parent) = std::path::Path::new(&dest).parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    std::fs::copy(&src, &dest).map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
pub async fn paper_layout_export_bundle(
    state: State<'_, crate::AppState>,
    id: String,
    page: u16,
    dest: String,
) -> Result<(), String> {
    use std::io::Write as _;
    use zip::write::SimpleFileOptions;
    if let Some(parent) = std::path::Path::new(&dest).parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let file = std::fs::File::create(&dest).map_err(|e| e.to_string())?;
    let mut zip = zip::ZipWriter::new(file);
    let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    let prefix = format!("page-{page:03}");
    for (kind, name) in [
        ("request", format!("{prefix}/request.json")),
        ("response", format!("{prefix}/response.txt")),
        ("reasoning", format!("{prefix}/reasoning.txt")),
        ("image", format!("{prefix}/page.png")),
    ] {
        let Some(path) = artifact_source(&state, &id, page, kind) else { continue };
        let bytes = std::fs::read(&path).map_err(|e| e.to_string())?;
        zip.start_file(name, options).map_err(|e| e.to_string())?;
        zip.write_all(&bytes).map_err(|e| e.to_string())?;
    }
    let diag: Option<(String, String)> = sqlx::query_as(
        "SELECT status, diagnostics_json FROM paper_layout_pages WHERE paper_id = ? AND page = ?",
    )
    .bind(&id)
    .bind(page as i64)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| format!("db: {e}"))?;
    if let Some((status, diagnostics)) = diag {
        zip.start_file(format!("{prefix}/diagnostics.json"), options).map_err(|e| e.to_string())?;
        write!(zip, "{{\"status\":{},\"diagnostics\":{}}}", serde_json::to_string(&status).unwrap_or_default(), diagnostics)
            .map_err(|e| e.to_string())?;
    }
    let manifest = serde_json::json!({
        "paper_id": id,
        "page": page,
        "created_at": crate::core::time::now_iso(),
        "prompt_version": PROMPT_VERSION,
        "files": ["request.json", "response.txt", "reasoning.txt", "page.png", "diagnostics.json"],
    });
    zip.start_file(format!("{prefix}/manifest.json"), options).map_err(|e| e.to_string())?;
    zip.write_all(serde_json::to_string_pretty(&manifest).unwrap_or_default().as_bytes())
        .map_err(|e| e.to_string())?;
    zip.finish().map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
pub async fn paper_layout_export_text(dest: String, content: String) -> Result<(), String> {
    if let Some(parent) = std::path::Path::new(&dest).parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    std::fs::write(&dest, content).map_err(|e| e.to_string())
}
