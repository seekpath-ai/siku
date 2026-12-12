//! Optional AI layout commands (PDF | Markdown).
//!
//! Device-local only: the result is derived from the current PDF and the
//! configured model. It is never synced.

use std::collections::HashMap;
use std::io::Read as _;
use sha2::{Digest, Sha256};
use std::sync::Mutex;

use once_cell::sync::Lazy;
use tauri::{Emitter, State};
use tracing::instrument;
use tokio::task::AbortHandle;

use crate::core::{llm_provider_service, paper_service};
use crate::pdf::layout::{generate_layout, import_structure_page, prepare_structure_input, LayoutConfig, LayoutEndEvent, LayoutPageEvent, LayoutPageResult, LayoutStartEvent, LayoutStreamEvent, LayoutBlock, PaperLayout, PROMPT_VERSION};

/// Cheap cache key: metadata only. Never read or hash the PDF on the UI path.
/// A changed mtime/size invalidates the cache without blocking on a large file.
fn source_hash(path: &std::path::Path, model: &str) -> String {
    // Content identity, not mtime: copying a PDF or restoring a backup changes
    // mtime but not its bytes, and previously invalidated imported/local pages.
    let mut hasher = Sha256::new();
    let mut size = 0u64;
    if let Ok(mut file) = std::fs::File::open(path) {
        let mut buf = [0u8; 64 * 1024];
        loop {
            match file.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    size += n as u64;
                    hasher.update(&buf[..n]);
                }
                Err(_) => break,
            }
        }
    }
    format!(
        "{size}:{:x}:{model}:{PROMPT_VERSION}:v{}",
        hasher.finalize(),
        crate::pdf::extractor::PDF_EXTRACT_VERSION
    )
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
pub struct StructureExportResult {
    pub dir: String,
    pub pages: Vec<u16>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct LayoutImportResult {
    pub imported: Vec<u16>,
    pub skipped: Vec<u16>,
    pub errors: Vec<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct LayoutBundleExportResult {
    pub dest: String,
    pub pages: Vec<u16>,
    pub assets: usize,
    pub missing: Vec<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct LayoutPageMeta {
    pub page: u16,
    pub status: String,
    pub origin: String,
}

async fn migrate_legacy_layout(db: &sqlx::SqlitePool, app_data: &std::path::Path, id: &str) -> Result<(), String> {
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
        let page_json = serde_json::to_string(&page_for_storage(page, app_data)).map_err(|e| e.to_string())?;
        let diagnostics = serde_json::to_string(&serde_json::json!({
            "diagnostics": page.diagnostics,
            "error": page.error,
        })).unwrap_or_else(|_| "{}".into());
        let status = if page.error.is_some() { "error" } else { "done" };
        if status == "done" { done += 1; }
        sqlx::query(
            "INSERT INTO paper_layout_pages (paper_id,page,status,page_json,diagnostics_json,request_json,updated_at)
             VALUES (?,?,?,?,?, '{}', ?)
             ON CONFLICT(paper_id,page) DO UPDATE SET status=excluded.status,page_json=excluded.page_json,diagnostics_json=excluded.diagnostics_json,updated_at=excluded.updated_at",
        )
        .bind(id).bind(page.page as i64).bind(status).bind(page_json).bind(diagnostics)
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

async fn load_page_rows_with_origin(
    db: &sqlx::SqlitePool,
    id: &str,
) -> Result<Vec<(String, LayoutPageResult)>, String> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT page_json, origin FROM paper_layout_pages WHERE paper_id = ? ORDER BY page",
    )
    .bind(id)
    .fetch_all(db)
    .await
    .map_err(|e| format!("db: {e}"))?;
    Ok(rows
        .into_iter()
        .filter_map(|(json, origin)| serde_json::from_str::<LayoutPageResult>(&json).ok().map(|p| (origin, p)))
        .collect())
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
    migrate_legacy_layout(&state.db, &state.app_data_dir, &id).await?;
    let meta: Option<(String, String, i64, i64, i64, String, String)> = sqlx::query_as(
        "SELECT model, prompt_version, total_pages, done_pages, complete, frontmatter_json, source_hash
         FROM paper_layouts WHERE paper_id = ?",
    )
    .bind(&id)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| format!("db: {e}"))?;
    let Some((model, prompt_version, total_pages, done_pages, complete, front, source_hash)) = meta else {
        return Ok(None);
    };
    if prompt_version != PROMPT_VERSION
        || !crate::pdf::layout::layout_version_is_readable(&model, &source_hash)
    {
        return Ok(None);
    }
    let rows: Vec<(i64, String, String)> = sqlx::query_as(
        "SELECT page, status, origin FROM paper_layout_pages WHERE paper_id = ? ORDER BY page",
    )
    .bind(&id)
    .fetch_all(&state.db)
    .await
    .map_err(|e| format!("db: {e}"))?;
    let pages = rows.into_iter().map(|(page, status, origin)| LayoutPageMeta { page: page as u16, status, origin }).collect();

    // Repair frontmatter persisted by older partial runs. Page 1 used to be
    // skipped on resume because the blank frontmatter object made
    // `frontmatter.is_empty()` false; the model response in diagnostics still
    // carries the title/authors, so recover those fields without another API
    // call.
    let mut front_value: serde_json::Value =
        serde_json::from_str(&front).unwrap_or_else(|_| serde_json::json!({}));
    if crate::pdf::layout::frontmatter_needs_repair(&front_value) {
        // Page 1 is not guaranteed to carry the title/authors: journal covers,
        // supplementary PDFs and scanned first pages often put them on a later
        // page. Recover missing fields from the first page diagnostics that
        // actually contains a model response, in page order.
        let diagnostics: Vec<(i64, String)> = sqlx::query_as(
            "SELECT page, diagnostics_json FROM paper_layout_pages WHERE paper_id = ? ORDER BY page",
        )
        .bind(&id)
        .fetch_all(&state.db)
        .await
        .unwrap_or_default();
        let mut merged = front_value.clone();
        for (_, diagnostics_json) in diagnostics {
            if !crate::pdf::layout::frontmatter_needs_repair(&merged) {
                break;
            }
            let Ok(diag) = serde_json::from_str::<serde_json::Value>(&diagnostics_json) else { continue };
            let Some(raw) = diag["diagnostics"]["response_text"].as_str() else { continue };
            let Ok(response) = serde_json::from_str::<serde_json::Value>(raw) else { continue };
            let Some(fm) = response["frontmatter"].as_object() else { continue };
            for (key, value) in fm {
                let field = &merged[key];
                let empty_raw = field["raw"].as_str().map(str::trim).map(str::is_empty).unwrap_or(true);
                let empty_values = field["values"].as_array().map(|v| v.is_empty()).unwrap_or(true);
                if empty_raw && empty_values {
                    merged[key] = value.clone();
                }
            }
        }
        if merged != front_value {
            front_value = merged;
            let serialized = serde_json::to_string(&front_value).unwrap_or_else(|_| front.clone());
            let _ = sqlx::query(
                "UPDATE paper_layouts SET frontmatter_json = ? WHERE paper_id = ?",
            )
            .bind(&serialized)
            .bind(&id)
            .execute(&state.db)
            .await;
        }
    }

    Ok(Some(LayoutSummary {
        paper_id: id,
        model,
        prompt_version,
        total_pages: total_pages.max(paper.page_count.unwrap_or(0) as i64) as usize,
        done_pages: done_pages as usize,
        complete: complete != 0,
        frontmatter: front_value,
        pages,
    }))
}

fn asset_relative(app_data: &std::path::Path, asset: &str) -> String {
    let path = std::path::Path::new(asset);
    if path.is_absolute() {
        if let Ok(rel) = path.strip_prefix(app_data) {
            return rel.to_string_lossy().replace('\\', "/");
        }
    }
    asset.replace('\\', "/")
}

fn page_for_storage(page: &LayoutPageResult, app_data: &std::path::Path) -> LayoutPageResult {
    let mut out = page.clone();
    // Diagnostics and request data are device-local; page_json is synced.
    out.diagnostics = None;
    out.error = None;
    for block in &mut out.blocks {
        if let Some(asset) = block.asset.clone() {
            let rel = asset_relative(app_data, &asset);
            if rel != asset {
                block.markdown = block.markdown.replace(&asset, &rel);
            }
            block.asset = Some(rel);
        }
    }
    out
}

fn resolve_block_assets(page: &mut LayoutPageResult, app_data: &std::path::Path) {
    for block in &mut page.blocks {
        let Some(asset) = block.asset.clone() else { continue };
        let path = std::path::Path::new(&asset);
        let abs = if path.is_absolute() { path.to_path_buf() } else { app_data.join(path) };
        if abs.exists() {
            if asset != abs.to_string_lossy() {
                block.markdown = block.markdown.replace(&asset, &abs.to_string_lossy());
            }
            block.asset = Some(abs.to_string_lossy().to_string());
        } else if block.asset_origin.as_deref() == Some("pasted") {
            block.asset = None;
            if block.markdown.contains("![") {
                block.markdown = "*[图片未同步]*".to_string();
            }
        }
    }
}


async fn hydrate_missing_assets(
    state: &crate::AppState,
    id: &str,
    page: &mut LayoutPageResult,
) -> Result<(), String> {
    let missing: Vec<(usize, String, [f32; 4])> = page.blocks.iter().enumerate()
        .filter_map(|(i, b)| {
            if b.asset_origin.as_deref() == Some("pasted") { return None; }
            let asset = b.asset.as_ref()?;
            let path = std::path::Path::new(asset);
            if path.is_absolute() && path.exists() { return None; }
            if !path.is_absolute() && state.app_data_dir.join(path).exists() { return None; }
            Some((i, asset.clone(), b.bbox))
        })
        .collect();
    if missing.is_empty() { return Ok(()); }
    let paper = paper_service::get_paper(&state.db, id).await.map_err(|e| e.to_string())?;
    let Some(rel) = paper.file_path.as_deref() else { return Ok(()); };
    let pdf = crate::file_store::resolve_blob_path(&state.app_data_dir, rel);
    if !pdf.exists() { return Ok(()); }
    let dir = artifact_dir(state, id);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let page_png = dir.join(format!("page-{:03}.png", page.page));
    if !page_png.exists() {
        crate::pdf::renderer::render_page_png(&pdf, page.page - 1, 150.0, &page_png).map_err(|e| e.to_string())?;
    }
    for (index, old_asset, bbox) in missing {
        let block_id = page.blocks[index].id.clone();
        let asset_id = format!("{}-sync", block_id);
        if let Ok(abs) = crate::pdf::layout::recrop_asset(&page_png, &dir, &asset_id, bbox, page.width, page.height) {
            let block = &mut page.blocks[index];
            block.asset = Some(abs.clone());
            block.asset_origin = Some("pdf-crop".into());
            block.markdown = block.markdown.replace(&old_asset, &abs);
        }
    }
    Ok(())
}

#[tauri::command]
pub async fn paper_layout_page(
    state: State<'_, crate::AppState>,
    id: String,
    page: u16,
) -> Result<Option<LayoutPageResult>, String> {
    migrate_legacy_layout(&state.db, &state.app_data_dir, &id).await?;
    let row: Option<(String, String)> = sqlx::query_as(
        "SELECT page_json, diagnostics_json FROM paper_layout_pages WHERE paper_id = ? AND page = ?",
    )
    .bind(&id)
    .bind(page as i64)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| format!("db: {e}"))?;
    match row {
        Some((json, diagnostics)) => {
            let mut result: LayoutPageResult = serde_json::from_str(&json).map_err(|e| format!("layout page: {e}"))?;
            let missing_columns = result.blocks.iter().any(|b| b.column.is_none());
            if missing_columns {
                crate::pdf::layout::compute_columns(result.width, &mut result.blocks);
            }
            let mut link_changed = false;
            if page > 1 && result.blocks.iter().any(|b| b.continues_previous && b.continues_from.is_none()) {
                let prev_row: Option<(String,)> = sqlx::query_as(
                    "SELECT page_json FROM paper_layout_pages WHERE paper_id = ? AND page = ?",
                ).bind(&id).bind(page as i64 - 1).fetch_optional(&state.db).await.map_err(|e| format!("db: {e}"))?;
                if let Some((prev_json,)) = prev_row {
                    if let Ok(prev) = serde_json::from_str::<LayoutPageResult>(&prev_json) {
                        if let Some(prev_id) = prev.blocks.iter()
                            .filter(|b| b.visible && matches!(b.kind.as_str(), "paragraph" | "abstract"))
                            .max_by_key(|b| b.order).map(|b| b.id.clone())
                        {
                            if let Some(block) = result.blocks.iter_mut()
                                .filter(|b| b.visible && matches!(b.kind.as_str(), "paragraph" | "abstract"))
                                .find(|b| b.continues_previous && b.continues_from.is_none())
                            {
                                block.continues_from = Some(prev_id);
                                link_changed = true;
                            }
                        }
                    }
                }
            }
            if let Ok(diag) = serde_json::from_str::<serde_json::Value>(&diagnostics) {
                if result.diagnostics.is_none() {
                    result.diagnostics = diag.get("diagnostics").and_then(|v| serde_json::from_value(v.clone()).ok());
                }
                if result.error.is_none() {
                    result.error = diag.get("error").and_then(|v| serde_json::from_value(v.clone()).ok());
                }
            }
            if missing_columns || link_changed {
                let _ = save_page_for_edit(&state.db, &state.app_data_dir, &id, &result).await;
            }
            resolve_block_assets(&mut result, &state.app_data_dir);
            // Asset hydration is best-effort: a missing/remote PDF or a bad
            // crop must not make the whole page cache unreadable, otherwise
            // the UI falls back to "开始生成 AI 版式" even though the layout
            // exists.
            if let Err(e) = hydrate_missing_assets(&state, &id, &mut result).await {
                tracing::warn!(paper_id = %id, page = page, error = %e, "layout asset hydration failed");
            }
            Ok(Some(result))
        }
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
    strict: Option<bool>,
    concurrency: Option<u32>,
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

    migrate_legacy_layout(&state.db, &state.app_data_dir, &id).await?;
    let target_pages: Option<std::collections::HashSet<u16>> = pages
        .as_ref()
        .map(|v| v.iter().copied().collect::<std::collections::HashSet<_>>());
    let force_all = force.unwrap_or(false) && target_pages.is_none();

    let meta: Option<(String, String, i64, String, String)> = sqlx::query_as(
        "SELECT model, prompt_version, complete, frontmatter_json, source_hash FROM paper_layouts WHERE paper_id = ?",
    )
    .bind(&id)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| format!("db: {e}"))?;
    let prompt_matches = meta.as_ref().is_some_and(|(_, v, _, _, _)| v == PROMPT_VERSION);
    if strict.unwrap_or(false) {
        if let Some(selected) = pages.as_ref() {
            let selected_set: std::collections::HashSet<u16> = selected.iter().copied().collect();
            // A predecessor that is itself in this batch will be generated
            // before this page, so it does not have to be done yet. Only pages
            // whose predecessor is outside the batch need an existing layout.
            let needs_external_prior = selected.iter().any(|p| *p > 1 && !selected_set.contains(&(p - 1)));
            if needs_external_prior && !prompt_matches {
                return Err("严格模式需要先完成当前版本的 AI 版式识别".into());
            }
            for page in selected.iter().copied().filter(|p| *p > 1) {
                let prev = page - 1;
                if selected_set.contains(&prev) {
                    // It will be generated earlier in this same batch; if it
                    // fails, generate_layout will stop this page at runtime.
                    continue;
                }
                let row: Option<(String, String)> = sqlx::query_as(
                    "SELECT status, page_json FROM paper_layout_pages WHERE paper_id = ? AND page = ?",
                ).bind(&id).bind(prev as i64).fetch_optional(&state.db).await.map_err(|e| e.to_string())?;
                let Some((status, json)) = row else {
                    return Err(format!("严格模式：第 {prev} 页还没有完成的 AI 版式，不能生成第 {page} 页"));
                };
                if status != "done" {
                    return Err(format!("严格模式：第 {prev} 页还没有完成的 AI 版式，不能生成第 {page} 页"));
                }
                if serde_json::from_str::<LayoutPageResult>(&json).is_err() {
                    return Err(format!("严格模式：第 {prev} 页的 AI 版式数据无效，不能生成第 {page} 页"));
                }
            }
        }
    }
    let model_matches = meta.as_ref().is_some_and(|(m, _, _, _, _)| m == &cfg.model);
    let hash_matches = meta.as_ref().is_some_and(|(m, _, _, _, h)| {
        h == &hash
            || (m == "external-import"
                && (h.is_empty() || {
                    // Import hashes use the same size:mtime prefix but a
                    // different model field; compare file identity only.
                    h.split(':').take(2).eq(hash.split(':').take(2))
                }))
    });
    let mut existing_pages = {
        let rows = load_page_rows_with_origin(&state.db, &id).await?;
        if let Some(target) = &target_pages {
            // force=true is explicit regenerate: drop exactly the selected
            // pages. force=false is "continue": keep every existing page and
            // let generate_layout skip successful ones; failed pages are
            // retried there. Never let a model/hash change turn "continue"
            // into a silent regeneration of completed pages.
            if force.unwrap_or(false) {
                for page in target {
                    let _ = sqlx::query(
                        "DELETE FROM paper_layout_pages WHERE paper_id = ? AND page = ?",
                    )
                    .bind(&id)
                    .bind(*page as i64)
                    .execute(&state.db)
                    .await;
                }
            }
            rows.into_iter()
                .filter(|(_, p)| !target.contains(&p.page))
                .map(|(_, p)| p)
                .collect()
        } else if !prompt_matches || !hash_matches {
            // Full generation with a stale PDF/version: the whole document is
            // being rebuilt, so clear the old layout cache.
            let _ = sqlx::query("DELETE FROM paper_layout_pages WHERE paper_id = ?")
                .bind(&id)
                .execute(&state.db)
                .await;
            Vec::new()
        } else if !model_matches {
            let _ = sqlx::query(
                "DELETE FROM paper_layout_pages WHERE paper_id = ? AND origin != 'external-import'",
            )
            .bind(&id)
            .execute(&state.db)
            .await;
            rows.into_iter()
                .filter_map(|(origin, p)| (origin == "external-import").then_some(p))
                .collect()
        } else {
            rows.into_iter().map(|(_, p)| p).collect()
        }
    };
    if force_all {
        existing_pages.clear();
    }
    if force.unwrap_or(false) {
        if let Some(target) = &target_pages {
            // Explicit regenerate of a selected range: remove only those
            // pages. A plain "continue" (force=false) must keep completed
            // pages and let generate_layout skip them.
            existing_pages.retain(|p| !target.contains(&p.page));
            for page in target {
                let _ = sqlx::query("DELETE FROM paper_layout_pages WHERE paper_id = ? AND page = ?")
                    .bind(&id)
                    .bind(*page as i64)
                    .execute(&state.db)
                    .await;
            }
        } else {
            let _ = sqlx::query("DELETE FROM paper_layout_pages WHERE paper_id = ?")
                .bind(&id)
                .execute(&state.db)
                .await;
        }
    }
    let complete_cached = prompt_matches && model_matches && hash_matches
        && meta.as_ref().map(|(_, _, c, _, _)| *c != 0).unwrap_or(false)
        && target_pages.is_none()
        && !force.unwrap_or(false);
    if complete_cached {
        let frontmatter = meta
            .as_ref()
            .map(|(_, _, _, f, _)| serde_json::from_str(f).unwrap_or_else(|_| serde_json::json!({})))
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
    let frontmatter_regenerated = force_all
        || (force.unwrap_or(false)
            && target_pages.as_ref().map_or(false, |target| target.contains(&1)));
    let frontmatter_invalid = target_pages.is_none()
        && (!prompt_matches || !hash_matches);
    let existing_frontmatter = if frontmatter_invalid || frontmatter_regenerated {
        serde_json::json!({})
    } else {
        meta.as_ref()
            .map(|(_, _, _, f, _)| serde_json::from_str(f).unwrap_or_else(|_| serde_json::json!({})))
            .unwrap_or_else(|| serde_json::json!({}))
    };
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
    let scope_total = target_pages.as_ref().map(|t| t.len()).unwrap_or(total_pages);
    let in_scope = |page: u16| target_pages.as_ref().map_or(true, |t| t.contains(&page));
    let scope_done = existing
        .as_ref()
        .map(|l| l.pages.iter().filter(|p| p.error.is_none() && in_scope(p.page)).count())
        .unwrap_or(0);
    let _ = app.emit(
        "paper:layout-start",
        LayoutStartEvent {
            paper_id: id.clone(),
            title: paper.title.clone(),
            model: cfg.model.clone(),
            prompt_version: PROMPT_VERSION.to_string(),
            total: scope_total,
            done: scope_done,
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
    let partial_app_data = state.app_data_dir.clone();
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
            let page_json = serde_json::to_string(&page_for_storage(&page, &partial_app_data)).unwrap_or_else(|_| "{}".into());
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
    let end_app = app.clone();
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
    let task_target_pages = target_pages.clone();
    let task_cancel = cancel.clone();
    let task = tokio::spawn(async move {
        generate_layout(
            &task_path,
            &task_id,
            &task_cfg,
            &task_out_dir,
            task_existing.as_ref(),
            task_target_pages.as_ref(),
            strict.unwrap_or(false),
            concurrency.unwrap_or(2) as usize,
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
    // The writer persists each page as it arrives, before cross-page links can
    // be resolved. Persist the finalized pages once more.
    if let Ok(layout) = &layout_result {
        for page in layout.pages.iter().filter(|p| p.error.is_none()) {
            let _ = save_page_for_edit(&state.db, &state.app_data_dir, &id, page).await;
        }
    }
    LAYOUT_ABORTS.lock().unwrap().remove(&id);
    state.cancel_tokens.lock().await.remove(&cancel_key);
    let done_pages: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM paper_layout_pages WHERE paper_id = ? AND status = 'done'",
    )
    .bind(&id)
    .fetch_one(&state.db)
    .await
    .unwrap_or(0);
    let (end_status, end_error) = match &layout_result {
        Ok(layout) => (if layout.complete { "done" } else { "partial" }, None),
        Err(e) => {
            let msg = e.to_string();
            let cancelled = msg.contains("cancelled") || msg.contains("aborted");
            (if cancelled { "cancelled" } else { "error" }, Some(msg))
        }
    };
    let end_done = if let Ok(layout) = layout_result.as_ref() {
        layout.pages.iter().filter(|p| p.error.is_none() && in_scope(p.page)).count()
    } else if let Some(target) = &target_pages {
        let rows: Vec<(i64, String)> = sqlx::query_as(
            "SELECT page, status FROM paper_layout_pages WHERE paper_id = ?",
        )
        .bind(&id)
        .fetch_all(&state.db)
        .await
        .unwrap_or_default();
        rows.into_iter()
            .filter(|(page, status)| status == "done" && target.contains(&(*page as u16)))
            .count()
    } else {
        done_pages as usize
    };
    let _ = end_app.emit(
        "paper:layout-end",
        LayoutEndEvent {
            paper_id: id.clone(),
            model: cfg.model.clone(),
            status: end_status.to_string(),
            total: scope_total,
            done: end_done,
            error: end_error,
        },
    );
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

fn bundle_pdf_sha256(path: &std::path::Path) -> String {
    let mut hasher = Sha256::new();
    if let Ok(mut file) = std::fs::File::open(path) {
        let mut buf = [0u8; 64 * 1024];
        while let Ok(n) = file.read(&mut buf) {
            if n == 0 { break; }
            hasher.update(&buf[..n]);
        }
    }
    format!("{:x}", hasher.finalize())
}

#[tauri::command]
pub async fn paper_layout_export_layout_bundle(
    state: State<'_, crate::AppState>,
    id: String,
    dest: String,
) -> Result<LayoutBundleExportResult, String> {
    use std::io::Write as _;
    use zip::write::SimpleFileOptions;

    let paper = paper_service::get_paper(&state.db, &id).await.map_err(|e| e.to_string())?;
    let rel = paper.file_path.as_deref().ok_or_else(|| "该文献没有关联的 PDF 文件".to_string())?;
    let pdf = crate::file_store::resolve_blob_path(&state.app_data_dir, rel);
    if !pdf.exists() { return Err("PDF 文件不存在".into()); }
    let layout_meta: Option<(String, String, String)> = sqlx::query_as(
        "SELECT model, prompt_version, frontmatter_json FROM paper_layouts WHERE paper_id = ?",
    ).bind(&id).fetch_optional(&state.db).await.map_err(|e| format!("db: {e}"))?;
    let Some((model, prompt_version, frontmatter_json)) = layout_meta else {
        return Err("该文献还没有 AI 版式".into());
    };
    let rows: Vec<(i64, String)> = sqlx::query_as(
        "SELECT page, page_json FROM paper_layout_pages WHERE paper_id = ? ORDER BY page",
    ).bind(&id).fetch_all(&state.db).await.map_err(|e| format!("db: {e}"))?;
    if rows.is_empty() { return Err("该文献没有页面版式".into()); }

    if let Some(parent) = std::path::Path::new(&dest).parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let file = std::fs::File::create(&dest).map_err(|e| e.to_string())?;
    let mut zip = zip::ZipWriter::new(file);
    let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    let mut pages: Vec<serde_json::Value> = Vec::new();
    let mut page_numbers = Vec::new();
    let mut asset_count = 0usize;
    let mut missing = Vec::new();

    for (page_no, page_json) in rows {
        let mut page: LayoutPageResult = serde_json::from_str(&page_json)
            .map_err(|e| format!("第 {page_no} 页 page_json 无法解析: {e}"))?;
        if page.blocks.iter().any(|b| b.column.is_none()) {
            crate::pdf::layout::compute_columns(page.width, &mut page.blocks);
        }
        for block in &mut page.blocks {
            let Some(asset) = block.asset.clone() else { continue };
            let path = std::path::Path::new(&asset);
            let abs = if path.is_absolute() { path.to_path_buf() } else { state.app_data_dir.join(path) };
            if !abs.exists() {
                missing.push(format!("p{page_no}:{}", block.id));
                continue;
            }
            let ext = abs.extension().and_then(|e| e.to_str()).unwrap_or("png")
                .chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>();
            let filename = format!("p{:03}-{}.{}", page_no, block.id, if ext.is_empty() { "png" } else { &ext });
            let bundle_path = format!("assets/{filename}");
            let bytes = std::fs::read(&abs).map_err(|e| e.to_string())?;
            zip.start_file(&bundle_path, options).map_err(|e| e.to_string())?;
            zip.write_all(&bytes).map_err(|e| e.to_string())?;
            block.markdown = block.markdown.replace(&asset, &bundle_path);
            block.asset = Some(bundle_path);
            asset_count += 1;
        }
        pages.push(serde_json::to_value(&page).map_err(|e| e.to_string())?);
        page_numbers.push(page_no as u16);
    }

    let layout = serde_json::json!({
        "schema_version": "layout-bundle-v1",
        "paper_id": id,
        "model": model,
        "prompt_version": prompt_version,
        "frontmatter": serde_json::from_str::<serde_json::Value>(&frontmatter_json).unwrap_or_else(|_| serde_json::json!({})),
        "pages": pages,
    });
    zip.start_file("layout.json", options).map_err(|e| e.to_string())?;
    zip.write_all(serde_json::to_string_pretty(&layout).unwrap_or_default().as_bytes()).map_err(|e| e.to_string())?;

    let manifest = serde_json::json!({
        "schema_version": "layout-bundle-v1",
        "siku_version": env!("CARGO_PKG_VERSION"),
        "created_at": crate::core::time::now_iso(),
        "paper": {
            "title": paper.title,
            "page_count": paper.page_count,
            "pdf_sha256": bundle_pdf_sha256(&pdf),
        },
        "layout": {
            "model": model,
            "prompt_version": prompt_version,
            "origin": "ai-layout",
        },
        "files": ["layout.json"],
    });
    zip.start_file("manifest.json", options).map_err(|e| e.to_string())?;
    zip.write_all(serde_json::to_string_pretty(&manifest).unwrap_or_default().as_bytes()).map_err(|e| e.to_string())?;
    zip.finish().map_err(|e| e.to_string())?;

    Ok(LayoutBundleExportResult {
        dest,
        pages: page_numbers,
        assets: asset_count,
        missing,
    })
}

#[tauri::command]
pub async fn paper_layout_import_layout_bundle(
    state: State<'_, crate::AppState>,
    id: String,
    zip_path: String,
    overwrite: bool,
) -> Result<LayoutImportResult, String> {
    use std::io::Read as _;
    use zip::ZipArchive;
    let file = std::fs::File::open(&zip_path).map_err(|e| format!("打开 bundle 失败: {e}"))?;
    let mut archive = ZipArchive::new(file).map_err(|e| format!("读取 bundle 失败: {e}"))?;
    let mut manifest_text = String::new();
    archive.by_name("manifest.json").map_err(|_| "bundle 缺少 manifest.json".to_string())?
        .read_to_string(&mut manifest_text).map_err(|e| e.to_string())?;
    let manifest: serde_json::Value = serde_json::from_str(&manifest_text).map_err(|e| format!("manifest.json 无效: {e}"))?;
    let mut layout_text = String::new();
    archive.by_name("layout.json").map_err(|_| "bundle 缺少 layout.json".to_string())?
        .read_to_string(&mut layout_text).map_err(|e| e.to_string())?;
    let layout: serde_json::Value = serde_json::from_str(&layout_text).map_err(|e| format!("layout.json 无效: {e}"))?;
    if layout["schema_version"].as_str() != Some("layout-bundle-v1") {
        return Err("不支持的 layout bundle 版本".into());
    }

    let paper = paper_service::get_paper(&state.db, &id).await.map_err(|e| e.to_string())?;
    let rel = paper.file_path.as_deref().ok_or_else(|| "该文献没有关联的 PDF 文件".to_string())?;
    let pdf = crate::file_store::resolve_blob_path(&state.app_data_dir, rel);
    let expected = manifest["paper"]["pdf_sha256"].as_str().unwrap_or("");
    if !expected.is_empty() && bundle_pdf_sha256(&pdf) != expected {
        return Err("PDF 哈希与 bundle 不一致，拒绝导入".into());
    }
    let out_dir = state.app_data_dir.join("layout_assets").join(&id);
    std::fs::create_dir_all(&out_dir).map_err(|e| e.to_string())?;
    let page_values = layout["pages"].as_array().ok_or_else(|| "layout.json 缺少 pages".to_string())?;
    let mut imported = Vec::new();
    let mut skipped = Vec::new();
    let mut errors = Vec::new();
    let total_pages = page_values.len();

    for value in page_values {
        let mut page: LayoutPageResult = serde_json::from_value(value.clone())
            .map_err(|e| format!("页面数据无效: {e}"))?;
        let page_no = page.page;
        let exists: Option<(i64,)> = sqlx::query_as(
            "SELECT page FROM paper_layout_pages WHERE paper_id = ? AND page = ?",
        ).bind(&id).bind(page_no as i64).fetch_optional(&state.db).await.map_err(|e| format!("db: {e}"))?;
        if exists.is_some() && !overwrite {
            skipped.push(page_no);
            continue;
        }
        for block in &mut page.blocks {
            let Some(asset) = block.asset.clone() else { continue };
            if !asset.starts_with("assets/") { continue; }
            let name = std::path::Path::new(&asset).file_name().and_then(|s| s.to_str()).unwrap_or("asset.png");
            let safe: String = name.chars().map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' { c } else { '_' }).collect();
            let target = out_dir.join(&safe);
            let mut entry = match archive.by_name(&asset) { Ok(e) => e, Err(_) => { errors.push(format!("p{page_no}:{asset} 缺失")); continue; } };
            let mut bytes = Vec::new();
            entry.read_to_end(&mut bytes).map_err(|e| e.to_string())?;
            std::fs::write(&target, bytes).map_err(|e| e.to_string())?;
            let rel_asset = format!("layout_assets/{id}/{safe}");
            block.markdown = block.markdown.replace(&asset, &rel_asset);
            block.asset = Some(rel_asset);
        }
        let page_json = serde_json::to_string(&page).map_err(|e| e.to_string())?;
        let now = crate::core::time::now_iso();
        sqlx::query(
            "INSERT INTO paper_layout_pages
               (paper_id, page, status, page_json, diagnostics_json, request_json, origin, updated_at)
             VALUES (?, ?, 'done', ?, '{}', '{}', 'external-import', ?)
             ON CONFLICT(paper_id, page) DO UPDATE SET
               status='done', page_json=excluded.page_json,
               diagnostics_json='{}', origin='external-import', updated_at=excluded.updated_at",
        ).bind(&id).bind(page_no as i64).bind(page_json).bind(&now)
            .execute(&state.db).await.map_err(|e| format!("db: {e}"))?;
        imported.push(page_no);
    }

    let done_pages: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM paper_layout_pages WHERE paper_id = ? AND status = 'done'",
    ).bind(&id).fetch_one(&state.db).await.unwrap_or(0);
    let front = layout.get("frontmatter").cloned().unwrap_or_else(|| serde_json::json!({}));
    let front_json = serde_json::to_string(&front).unwrap_or_else(|_| "{}".into());
    let imported_hash = source_hash(&pdf, "external-import");
    let now = crate::core::time::now_iso();
    sqlx::query(
        "INSERT INTO paper_layouts
           (paper_id, source_hash, model, prompt_version, layout_json, complete,
            total_pages, done_pages, frontmatter_json, updated_at, created_at)
         VALUES (?, ?, 'external-import', ?, '{}', ?, ?, ?, ?, ?, ?)
         ON CONFLICT(paper_id) DO UPDATE SET
           source_hash=excluded.source_hash, prompt_version=excluded.prompt_version,
           complete=excluded.complete, total_pages=excluded.total_pages,
           done_pages=excluded.done_pages, frontmatter_json=excluded.frontmatter_json,
           updated_at=excluded.updated_at",
    ).bind(&id).bind(imported_hash).bind(PROMPT_VERSION).bind((done_pages as usize == total_pages) as i64)
        .bind(total_pages as i64).bind(done_pages).bind(front_json).bind(&now).bind(&now)
        .execute(&state.db).await.map_err(|e| format!("db: {e}"))?;

    Ok(LayoutImportResult { imported, skipped, errors })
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
        "files": ["request.json", "response.txt", "reasoning.txt", "page.png", "diagnostics.json", "page.json"],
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

#[tauri::command]
pub async fn paper_layout_export_input(
    state: State<'_, crate::AppState>,
    id: String,
    pages: Vec<u16>,
    dest_dir: String,
    strict: Option<bool>,
) -> Result<StructureExportResult, String> {
    let paper = paper_service::get_paper(&state.db, &id).await.map_err(|e| e.to_string())?;
    let rel = paper.file_path.as_deref().ok_or_else(|| "该文献没有关联的 PDF 文件".to_string())?;
    let path = crate::file_store::resolve_blob_path(&state.app_data_dir, rel);
    if !path.exists() { return Err(format!("PDF 文件不存在: {path:?}")); }
    let model = llm_provider_service::load_default_llm_config(&state.db)
        .await
        .map(|c| c.model)
        .unwrap_or_else(|_| "external".to_string());
    let mut safe: String = paper.title
        .chars()
        .map(|c| if c.is_alphanumeric() || c == '-' || c == '_' || c == ' ' { c } else { ' ' })
        .collect();
    safe = safe.split_whitespace().collect::<Vec<_>>().join(" ");
    if safe.is_empty() { safe = "layout-input".into(); }
    if safe.chars().count() > 80 { safe = safe.chars().take(80).collect(); }
    let folder = format!("{safe}-识别请求");
    let strict_tails = if strict.unwrap_or(false) {
        use crate::pdf::layout::{LayoutPageResult, PROMPT_VERSION};
        let needs_prior = pages.iter().any(|p| *p > 1);
        if needs_prior {
            let version: Option<String> = sqlx::query_scalar(
                "SELECT prompt_version FROM paper_layouts WHERE paper_id = ?",
            ).bind(&id).fetch_optional(&state.db).await.map_err(|e| e.to_string())?;
            if version.as_deref() != Some(PROMPT_VERSION) {
                return Err("严格模式需要先完成当前版本的 AI 版式识别".into());
            }
        }
        let mut tails = std::collections::BTreeMap::new();
        for page in &pages {
            if *page <= 1 { tails.insert(*page, String::new()); continue; }
            let prev = page - 1;
            let row: Option<(String, String)> = sqlx::query_as(
                "SELECT status, page_json FROM paper_layout_pages WHERE paper_id = ? AND page = ?",
            ).bind(&id).bind(prev as i64).fetch_optional(&state.db).await.map_err(|e| e.to_string())?;
            let Some((status, json)) = row else {
                return Err(format!("严格模式：第 {prev} 页还没有 AI 版式，不能导出第 {page} 页"));
            };
            if status != "done" {
                return Err(format!("严格模式：第 {prev} 页 AI 版式未完成，不能导出第 {page} 页"));
            }
            let result: LayoutPageResult = serde_json::from_str(&json).map_err(|e| e.to_string())?;
            let mut blocks = result.blocks;
            blocks.sort_by_key(|b| b.order);
            let tail = blocks.iter().rev()
                .find(|b| b.visible && matches!(b.kind.as_str(), "paragraph" | "abstract"))
                .map(|b| {
                    let t = b.source_text.trim();
                    t.chars().rev().take(600).collect::<String>().chars().rev().collect::<String>()
                })
                .unwrap_or_default();
            tails.insert(*page, tail);
        }
        Some(tails)
    } else {
        None
    };
    let (dir, written) = prepare_structure_input(
        &path,
        &pages,
        std::path::Path::new(&dest_dir),
        &folder,
        &model,
        strict_tails.as_ref(),
    ).map_err(|e| e.to_string())?;
    Ok(StructureExportResult { dir: dir.to_string_lossy().to_string(), pages: written })
}

fn import_pages_payload(payload: &serde_json::Value) -> Result<(Vec<(u16, serde_json::Value)>, Option<serde_json::Value>), String> {
    if let Some(arr) = payload.as_array() {
        let mut pages = Vec::new();
        for item in arr {
            let page = item["page"].as_u64().ok_or_else(|| "页面响应缺少 page".to_string())? as u16;
            pages.push((page, item.clone()));
        }
        return Ok((pages, None));
    }
    if let Some(arr) = payload["pages"].as_array() {
        let frontmatter = payload.get("frontmatter").cloned();
        let mut pages = Vec::new();
        for item in arr {
            let page = item["page"].as_u64().ok_or_else(|| "页面响应缺少 page".to_string())? as u16;
            pages.push((page, item.clone()));
        }
        return Ok((pages, frontmatter));
    }
    if let Some(page) = payload["page"].as_u64() {
        return Ok((vec![(page as u16, payload.clone())], payload.get("frontmatter").cloned()));
    }
    Err("无法识别结构输出格式：需要单页、页面数组或 {pages: []} 对象".into())
}

#[tauri::command]
pub async fn paper_layout_import_output(
    state: State<'_, crate::AppState>,
    id: String,
    payload: serde_json::Value,
    overwrite: bool,
) -> Result<LayoutImportResult, String> {
    let paper = paper_service::get_paper(&state.db, &id).await.map_err(|e| e.to_string())?;
    let rel = paper.file_path.as_deref().ok_or_else(|| "该文献没有关联的 PDF 文件".to_string())?;
    let path = crate::file_store::resolve_blob_path(&state.app_data_dir, rel);
    if !path.exists() { return Err(format!("PDF 文件不存在: {path:?}")); }
    let (items, top_frontmatter) = import_pages_payload(&payload)?;
    if items.is_empty() { return Err("没有可导入的页面".into()); }
    let out_dir = state.app_data_dir.join("layout_assets").join(&id);
    std::fs::create_dir_all(&out_dir).map_err(|e| e.to_string())?;
    let total_pages = crate::pdf::extractor::extract_layout_pages(&path)
        .map(|p| p.len())
        .unwrap_or_else(|_| paper.page_count.unwrap_or(0).max(1) as usize);
    let mut imported = Vec::new();
    let mut skipped = Vec::new();
    let mut errors = Vec::new();
    let existing_front: Option<(String,)> = sqlx::query_as(
        "SELECT frontmatter_json FROM paper_layouts WHERE paper_id = ?",
    )
    .bind(&id)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| format!("db: {e}"))?;
    let mut frontmatter = existing_front
        .as_ref()
        .and_then(|(json,)| serde_json::from_str::<serde_json::Value>(json).ok())
        .unwrap_or_else(|| serde_json::json!({}));
    if let Some(fm) = &top_frontmatter {
        crate::pdf::layout::merge_missing_frontmatter(&mut frontmatter, fm);
    }
    for (page, data) in items {
        let exists: Option<(i64,)> = sqlx::query_as(
            "SELECT page FROM paper_layout_pages WHERE paper_id = ? AND page = ?",
        )
        .bind(&id)
        .bind(page as i64)
        .fetch_optional(&state.db)
        .await
        .map_err(|e| format!("db: {e}"))?;
        if exists.is_some() && !overwrite {
            skipped.push(page);
            continue;
        }
        match import_structure_page(&path, page, &data, &out_dir) {
            Ok(result) => {
                if let Some(fm) = data.get("frontmatter") {
                    crate::pdf::layout::merge_missing_frontmatter(&mut frontmatter, fm);
                }
                let status = if result.error.is_some() { "error" } else { "done" };
                let page_json = serde_json::to_string(&page_for_storage(&result, &state.app_data_dir)).map_err(|e| e.to_string())?;
                let diagnostics = serde_json::to_string(&serde_json::json!({
                    "diagnostics": result.diagnostics,
                    "error": result.error,
                })).unwrap_or_else(|_| "{}".into());
                let now = crate::core::time::now_iso();
                sqlx::query(
                    "INSERT INTO paper_layout_pages
                       (paper_id, page, status, page_json, diagnostics_json, request_json, origin, updated_at)
                     VALUES (?, ?, ?, ?, ?, '{}', 'external-import', ?)
                     ON CONFLICT(paper_id, page) DO UPDATE SET
                       status=excluded.status, page_json=excluded.page_json,
                       diagnostics_json=excluded.diagnostics_json,
                       origin='external-import', updated_at=excluded.updated_at",
                )
                .bind(&id).bind(page as i64).bind(status).bind(page_json).bind(diagnostics).bind(&now)
                .execute(&state.db).await.map_err(|e| format!("db: {e}"))?;
                imported.push(page);
            }
            Err(e) => errors.push(format!("第 {page} 页导入失败: {e}")),
        }
    }
    let done_pages: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM paper_layout_pages WHERE paper_id = ? AND status = 'done'",
    )
    .bind(&id).fetch_one(&state.db).await.unwrap_or(0);
    let error_pages: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM paper_layout_pages WHERE paper_id = ? AND status = 'error'",
    )
    .bind(&id).fetch_one(&state.db).await.unwrap_or(0);
    let complete = done_pages == total_pages as i64 && error_pages == 0;
    let front = serde_json::to_string(&frontmatter).unwrap_or_else(|_| "{}".into());
    let imported_hash = source_hash(&path, "external-import");
    let now = crate::core::time::now_iso();
    sqlx::query(
        "INSERT INTO paper_layouts
           (paper_id, source_hash, model, prompt_version, layout_json, complete,
            total_pages, done_pages, frontmatter_json, updated_at, created_at)
         VALUES (?, ?, 'external-import', ?, '{}', ?, ?, ?, ?, ?, ?)
         ON CONFLICT(paper_id) DO UPDATE SET
           source_hash=excluded.source_hash,
           prompt_version=excluded.prompt_version,
           complete=excluded.complete,
           total_pages=excluded.total_pages,
           done_pages=excluded.done_pages,
           frontmatter_json=excluded.frontmatter_json,
           updated_at=excluded.updated_at",
    )
    .bind(&id).bind(&imported_hash).bind(PROMPT_VERSION).bind(if complete {1i32} else {0i32})
    .bind(total_pages as i64).bind(done_pages).bind(front)
    .bind(&now).bind(&now)
    .execute(&state.db).await.map_err(|e| format!("db: {e}"))?;
    Ok(LayoutImportResult { imported, skipped, errors })
}

fn parse_bbox(v: &serde_json::Value) -> Option<[f32; 4]> {
    let a = v.as_array()?;
    if a.len() != 4 { return None; }
    Some([a[0].as_f64()? as f32, a[1].as_f64()? as f32, a[2].as_f64()? as f32, a[3].as_f64()? as f32])
}

async fn load_page_for_edit(
    db: &sqlx::SqlitePool,
    id: &str,
    page: u16,
) -> Result<LayoutPageResult, String> {
    let row: Option<(String,)> = sqlx::query_as(
        "SELECT page_json FROM paper_layout_pages WHERE paper_id = ? AND page = ?",
    )
    .bind(id)
    .bind(page as i64)
    .fetch_optional(db)
    .await
    .map_err(|e| format!("db: {e}"))?;
    let (json,) = row.ok_or_else(|| "该页还没有 AI 版式结果".to_string())?;
    serde_json::from_str(&json).map_err(|e| format!("page json: {e}"))
}

async fn save_page_for_edit(
    db: &sqlx::SqlitePool,
    app_data: &std::path::Path,
    id: &str,
    page: &LayoutPageResult,
) -> Result<(), String> {
    let json = serde_json::to_string(&page_for_storage(page, app_data)).map_err(|e| e.to_string())?;
    sqlx::query(
        "UPDATE paper_layout_pages SET page_json = ?, updated_at = ? WHERE paper_id = ? AND page = ?",
    )
    .bind(json)
    .bind(crate::core::time::now_iso())
    .bind(id)
    .bind(page.page as i64)
    .execute(db)
    .await
    .map_err(|e| format!("db: {e}"))?;
    Ok(())
}

#[tauri::command]
pub async fn paper_layout_update_block(
    state: State<'_, crate::AppState>,
    id: String,
    page: u16,
    block_id: String,
    patch: serde_json::Value,
) -> Result<LayoutBlock, String> {
    let mut data = load_page_for_edit(&state.db, &id, page).await?;
    resolve_block_assets(&mut data, &state.app_data_dir);
    let block = data.blocks.iter_mut().find(|b| b.id == block_id)
        .ok_or_else(|| "没有找到这个 block".to_string())?;
    if patch.get("parts").is_some() && !block.merged_from.is_empty() {
        return Err("合并块不能直接编辑 regions/parts，请先取消合并".into());
    }
    if let Some(md) = patch.get("markdown").and_then(|v| v.as_str()) { block.markdown = md.to_string(); }
    if let Some(text) = patch.get("source_text").and_then(|v| v.as_str()) { block.source_text = text.to_string(); }
    if let Some(parts) = patch.get("parts") {
        if let Some(arr) = parts.as_array() {
            block.parts = arr.iter().filter_map(parse_bbox).collect();
            // Normal blocks are single-page; if a caller replaces the parts,
            // any old page mapping is stale. Empty means "all on block.page".
            block.part_pages.clear();
        }
    }
    if let Some(bbox) = patch.get("bbox").and_then(parse_bbox) { block.bbox = bbox; }
    if let Some(asset) = patch.get("asset").and_then(|v| v.as_str()) { block.asset = Some(asset.to_string()); }
    block.edited = true;
    crate::pdf::layout::compute_columns(data.width, &mut data.blocks);
    let updated = data.blocks.iter().find(|b| b.id == block_id).cloned()
        .ok_or_else(|| "更新后块丢失".to_string())?;
    save_page_for_edit(&state.db, &state.app_data_dir, &id, &data).await?;
    Ok(updated)
}

#[tauri::command]
pub async fn paper_layout_recrop_block(
    state: State<'_, crate::AppState>,
    id: String,
    page: u16,
    block_id: String,
    bbox: [f32; 4],
) -> Result<LayoutBlock, String> {
    let mut data = load_page_for_edit(&state.db, &id, page).await?;
    let block = data.blocks.iter_mut().find(|b| b.id == block_id)
        .ok_or_else(|| "没有找到这个 block".to_string())?;
    if !block.merged_from.is_empty() {
        return Err("合并块不能直接重裁，请先取消合并".into());
    }
    let dir = artifact_dir(&state, &id);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let page_png = dir.join(format!("page-{page:03}.png"));
    if !page_png.exists() {
        let paper = paper_service::get_paper(&state.db, &id).await.map_err(|e| e.to_string())?;
        let rel = paper.file_path.as_deref().ok_or_else(|| "该文献没有关联的 PDF 文件".to_string())?;
        let pdf = crate::file_store::resolve_blob_path(&state.app_data_dir, rel);
        crate::pdf::renderer::render_page_png(&pdf, page - 1, 150.0, &page_png).map_err(|e| e.to_string())?;
    }
    let asset_id = format!("{}-manual-{}", block_id, crate::core::time::now_iso().replace(':', ""));
    let asset = crate::pdf::layout::recrop_asset(&page_png, &dir, &asset_id, bbox, data.width, data.height)
        .map_err(|e| e.to_string())?;
    let old_asset = block.asset.clone();
    block.asset = Some(asset.clone());
    block.asset_origin = Some("pdf-crop".into());
    block.parts = vec![bbox];
    block.part_pages.clear();
    block.bbox = bbox;
    block.edited = true;
    if let Some(old) = old_asset {
        if !block.markdown.contains(&asset) {
            if block.markdown.contains(&old) { block.markdown = block.markdown.replace(&old, &asset); }
            else { block.markdown = format!("![]({asset})"); }
        }
    } else if matches!(block.kind.as_str(), "figure" | "table") {
        block.markdown = format!("![]({asset})");
    }
    crate::pdf::layout::compute_columns(data.width, &mut data.blocks);
    let updated = data.blocks.iter().find(|b| b.id == block_id).cloned()
        .ok_or_else(|| "重裁后块丢失".to_string())?;
    save_page_for_edit(&state.db, &state.app_data_dir, &id, &data).await?;
    Ok(updated)
}

#[tauri::command]
pub async fn paper_layout_save_block_image(
    state: State<'_, crate::AppState>,
    id: String,
    page: u16,
    block_id: String,
    bytes: Vec<u8>,
    extension: String,
) -> Result<LayoutBlock, String> {
    let mut data = load_page_for_edit(&state.db, &id, page).await?;
    let block = data.blocks.iter_mut().find(|b| b.id == block_id)
        .ok_or_else(|| "没有找到这个 block".to_string())?;
    let ext = extension.chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>();
    let ext = if ext.is_empty() { "png".to_string() } else { ext.to_lowercase() };
    let dir = artifact_dir(&state, &id);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let name = format!("{block_id}-paste-{}.{ext}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0));
    let path = dir.join(name);
    std::fs::write(&path, bytes).map_err(|e| e.to_string())?;
    let asset = path.to_string_lossy().to_string();
    let old = block.asset.clone();
    block.asset = Some(asset.clone());
    block.asset_origin = Some("pasted".into());
    block.markdown = if let Some(old) = old {
        block.markdown.replace(&old, &asset)
    } else {
        format!("![]({asset})")
    };
    block.edited = true;
    let updated = block.clone();
    save_page_for_edit(&state.db, &state.app_data_dir, &id, &data).await?;
    Ok(updated)
}

fn mergeable_kind(kind: &str) -> bool {
    matches!(
        kind,
        "paragraph" | "heading" | "abstract" | "list" | "code" | "formula" | "reference"
    )
}

async fn load_layout_pages(
    db: &sqlx::SqlitePool,
    id: &str,
) -> Result<std::collections::BTreeMap<u16, crate::pdf::layout::LayoutPageResult>, String> {
    let rows: Vec<(i64, String)> = sqlx::query_as(
        "SELECT page, page_json FROM paper_layout_pages WHERE paper_id = ? AND status = 'done' ORDER BY page",
    )
    .bind(id)
    .fetch_all(db)
    .await
    .map_err(|e| format!("db: {e}"))?;
    let mut pages = std::collections::BTreeMap::new();
    for (page, json) in rows {
        if let Ok(result) = serde_json::from_str::<crate::pdf::layout::LayoutPageResult>(&json) {
            pages.insert(page as u16, result);
        }
    }
    Ok(pages)
}

async fn save_layout_page(
    db: &sqlx::SqlitePool,
    id: &str,
    page: &crate::pdf::layout::LayoutPageResult,
) -> Result<(), String> {
    let json = serde_json::to_string(page).map_err(|e| e.to_string())?;
    sqlx::query(
        "UPDATE paper_layout_pages SET page_json = ?, updated_at = ? WHERE paper_id = ? AND page = ?",
    )
    .bind(&json)
    .bind(crate::core::time::now_iso())
    .bind(id)
    .bind(page.page as i64)
    .execute(db)
    .await
    .map_err(|e| format!("db: {e}"))?;
    Ok(())
}

fn join_merged_text(a: &str, b: &str) -> String {
    let a = a.trim_end();
    let b = b.trim_start();
    if a.is_empty() { return b.to_string(); }
    if b.is_empty() { return a.to_string(); }
    if a.ends_with('-') && b.chars().next().is_some_and(char::is_lowercase) {
        return format!("{}{}", &a[..a.len() - 1], b);
    }
    format!("{a} {b}")
}

/// Merge exactly two paragraph blocks. The later block (B) survives as the
/// visual host; A is hidden but retained in B.merged_from for undo.
#[tauri::command]
pub async fn paper_layout_merge_blocks(
    state: State<'_, crate::AppState>,
    id: String,
    block_ids: Vec<String>,
    survivor_id: String,
) -> Result<(), String> {
    if block_ids.len() != 2 || !block_ids.iter().any(|b| b == &survivor_id) {
        return Err("合并需要两个块，且 survivor_id 必须是其中一个".into());
    }
    let ordered_ids: Vec<String> = block_ids;
    let mut pages = load_layout_pages(&state.db, &id).await?;

    let mut found: Vec<(u16, usize, crate::pdf::layout::LayoutBlock)> = Vec::new();
    for page in pages.values() {
        for (idx, block) in page.blocks.iter().enumerate() {
            if ordered_ids.contains(&block.id) {
                found.push((page.page, idx, block.clone()));
            }
        }
    }
    if found.len() != 2 {
        return Err("没有找到两个待合并块".into());
    }
    found.sort_by_key(|(page, idx, _)| (*page, *idx));
    let (_, _, a) = &found[0];
    let (_, _, b) = &found[1];
    if a.id == b.id || b.id != survivor_id {
        return Err("survivor_id 必须是阅读顺序中的后一个块".into());
    }
    for block in [a, b] {
        if block.kind != "paragraph" || !block.visible {
            return Err("只允许合并可见的 paragraph 块".into());
        }
        if block.merged_into.is_some() || !block.merged_from.is_empty() {
            return Err("不能再次合并已合并的块".into());
        }
    }

    let a_page = found[0].0;
    let b_page = found[1].0;
    for page in pages.values() {
        for block in &page.blocks {
            if block.visible
                && mergeable_kind(&block.kind)
                && block.id != a.id
                && block.id != b.id
                && ((page.page, block.order) > (a_page, a.order))
                && ((page.page, block.order) < (b_page, b.order))
            {
                return Err(format!("两个段落之间还有文本块：{}", block.id));
            }
        }
    }

    let a_orig = a.clone();
    let b_orig = b.clone();
    let mut merged = b.clone();
    merged.source_text = join_merged_text(&a.source_text, &b.source_text);
    merged.source_ids = a.source_ids.iter().chain(b.source_ids.iter()).cloned().collect();
    let mut parts = Vec::new();
    let mut part_pages = Vec::new();
    for (block, page) in [(a, a_page), (b, b_page)] {
        let block_parts = if block.parts.is_empty() { vec![block.bbox] } else { block.parts.clone() };
        let pages_for = if block.part_pages.len() == block_parts.len() {
            block.part_pages.clone()
        } else {
            vec![page; block_parts.len()]
        };
        parts.extend(block_parts);
        part_pages.extend(pages_for);
    }
    merged.parts = parts;
    merged.part_pages = part_pages;
    merged.page = b.page;
    merged.bbox = b.bbox;
    merged.order = b.order;
    merged.markdown = merged.source_text.clone();
    merged.merged_from = vec![
        crate::pdf::layout::MergedBlockMember { block: a_orig.clone() },
        crate::pdf::layout::MergedBlockMember { block: b_orig },
    ];
    merged.merged_into = None;
    merged.visible = true;
    merged.edited = true;

    for page in pages.values_mut() {
        for block in &mut page.blocks {
            if block.id == a.id {
                block.visible = false;
                block.merged_into = Some(merged.id.clone());
            } else if block.id == merged.id {
                *block = merged.clone();
            }
        }
    }
    let touched: Vec<u16> = [a_page, b_page].into_iter().collect();
    for page_no in touched {
        if let Some(page) = pages.get_mut(&page_no) {
            crate::pdf::layout::compute_columns(page.width, &mut page.blocks);
            save_layout_page(&state.db, &id, page).await?;
        }
    }
    Ok(())
}

/// Restore the two original blocks stored in a merged block.
#[tauri::command]
pub async fn paper_layout_unmerge_block(
    state: State<'_, crate::AppState>,
    id: String,
    survivor_id: String,
) -> Result<(), String> {
    let mut pages = load_layout_pages(&state.db, &id).await?;
    let mut survivor: Option<crate::pdf::layout::LayoutBlock> = None;
    let mut survivor_page = 0u16;
    for page in pages.values() {
        if let Some(block) = page.blocks.iter().find(|b| b.id == survivor_id) {
            survivor = Some(block.clone());
            survivor_page = page.page;
            break;
        }
    }
    let survivor = survivor.ok_or_else(|| "没有找到合并块".to_string())?;
    if survivor.merged_from.len() < 2 {
        return Err("该块不是可取消合并的合并块".into());
    }
    // Remove the merged host first; if B's original page is the same page, a
    // later restore loop would otherwise re-add B and then delete it again.
    if let Some(page) = pages.get_mut(&survivor_page) {
        page.blocks.retain(|b| b.id != survivor.id);
    }
    let mut restored_pages = std::collections::BTreeSet::new();
    for member in &survivor.merged_from {
        let original = member.block.clone();
        restored_pages.insert(original.page);
        let page = pages.get_mut(&original.page)
            .ok_or_else(|| format!("缺少第 {} 页布局", original.page))?;
        if let Some(slot) = page.blocks.iter_mut().find(|b| b.id == original.id) {
            *slot = original;
        } else {
            page.blocks.push(original);
        }
    }
    for page in pages.values_mut() {
        page.blocks.sort_by_key(|b| (b.order, b.id.clone()));
    }
    restored_pages.insert(survivor_page);
    for page_no in restored_pages {
        if let Some(page) = pages.get_mut(&page_no) {
            crate::pdf::layout::compute_columns(page.width, &mut page.blocks);
            save_layout_page(&state.db, &id, page).await?;
        }
    }
    Ok(())
}

/// Detach one block from a model-declared semantic flow. The block stays in
/// place; only its flow links are cleared, so the next translation no longer
/// joins it with the rest of the flow.
#[tauri::command]
pub async fn paper_layout_split_flow(
    state: State<'_, crate::AppState>,
    id: String,
    block_id: String,
) -> Result<(), String> {
    let mut pages = load_layout_pages(&state.db, &id).await?;
    let mut found_page = None;
    for page in pages.values_mut() {
        if let Some(block) = page.blocks.iter_mut().find(|b| b.id == block_id) {
            if !block.merged_from.is_empty() {
                return Err("该块是合并块，请使用“取消合并”".into());
            }
            block.flow_id = None;
            block.continues_from = None;
            block.continues_previous = false;
            block.continuation = None;
            found_page = Some(page.page);
            break;
        }
    }
    let page_no = found_page.ok_or_else(|| "没有找到语义段".to_string())?;
    if let Some(page) = pages.get(&page_no) {
        save_layout_page(&state.db, &id, page).await?;
    }
    Ok(())
}

#[tauri::command]
#[instrument(skip(state))]
pub async fn paper_layout_split_block(
    state: State<'_, crate::AppState>,
    id: String,
    page: u16,
    block_id: String,
    split_before_source_id: String,
) -> Result<Vec<LayoutBlock>, String> {
    let paper = paper_service::get_paper(&state.db, &id).await.map_err(|e| e.to_string())?;
    let rel = paper.file_path.as_deref().ok_or_else(|| "该文献没有关联的 PDF 文件".to_string())?;
    let pdf = crate::file_store::resolve_blob_path(&state.app_data_dir, rel);
    let layout_pages = crate::pdf::extractor::extract_layout_pages(&pdf).map_err(|e| e.to_string())?;
    let layout_page = layout_pages.into_iter().find(|p| p.page == page)
        .ok_or_else(|| format!("找不到第 {page} 页源行"))?;

    let mut data = load_page_for_edit(&state.db, &id, page).await?;
    let pos = data.blocks.iter().position(|b| b.id == block_id)
        .ok_or_else(|| "没有找到这个 block".to_string())?;
    if !data.blocks[pos].merged_from.is_empty() {
        return Err("该块是合并块，请先取消合并".into());
    }
    if matches!(data.blocks[pos].kind.as_str(), "figure" | "table" | "formula") {
        return Err("图表/公式块不能拆分；请使用区域编辑".into());
    }
    let ids = data.blocks[pos].source_ids.clone();
    let split = ids.iter().position(|s| s == &split_before_source_id)
        .ok_or_else(|| "拆分点必须在该 block 的 source_ids 内".to_string())?;
    if split == 0 || split >= ids.len() {
        return Err("拆分点不能在首行之前或末尾".into());
    }
    let left_ids = ids[..split].to_vec();
    let right_ids = ids[split..].to_vec();

    let bbox_for = |slice: &[String]| -> [f32; 4] {
        let mut boxes: Vec<[f32; 4]> = Vec::new();
        for (i, line) in layout_page.lines.iter().enumerate() {
            let line_id = format!("p{}-l{}", page, i + 1);
            if slice.iter().any(|id| id == &line_id) {
                boxes.push(line.bbox);
            }
        }
        if boxes.is_empty() { return data.blocks[pos].bbox; }
        [
            boxes.iter().map(|b| b[0]).fold(f32::INFINITY, f32::min),
            boxes.iter().map(|b| b[1]).fold(f32::INFINITY, f32::min),
            boxes.iter().map(|b| b[2]).fold(f32::NEG_INFINITY, f32::max),
            boxes.iter().map(|b| b[3]).fold(f32::NEG_INFINITY, f32::max),
        ]
    };

    let previous_group = data.blocks[pos].split_group_id.clone();
    let mut split_ancestors = data.blocks[pos].split_ancestors.clone();
    if let Some(group) = previous_group.clone() {
        split_ancestors.insert(0, group);
    } else if let Some(group) = data.blocks[pos].split_parent_group.clone() {
        split_ancestors.insert(0, group);
    }
    let original = data.blocks[pos].clone();
    let mut first = original.clone();
    let mut second = original.clone();
    first.source_ids = left_ids.clone();
    second.source_ids = right_ids.clone();
    first.source_text = crate::pdf::layout::join_source_text(&layout_page, &left_ids, false);
    second.source_text = crate::pdf::layout::join_source_text(&layout_page, &right_ids, false);
    first.bbox = bbox_for(&left_ids);
    second.bbox = bbox_for(&right_ids);
    first.parts = vec![first.bbox];
    second.parts = vec![second.bbox];
    first.part_pages.clear();
    second.part_pages.clear();
    first.markdown = first.source_text.clone();
    second.markdown = second.source_text.clone();
    first.column = None;
    second.column = None;
    first.flow_id = None;
    second.flow_id = None;
    first.continues_from = None;
    second.continues_from = None;
    first.continues_previous = false;
    second.continues_previous = false;
    first.continuation = None;
    second.continuation = None;
    first.merged_from.clear();
    second.merged_from.clear();
    first.merged_into = None;
    second.merged_into = None;
    first.edited = true;
    second.edited = true;
    let split_group_id = format!("split-{block_id}-{}", crate::core::time::now_iso().replace(':', ""));
    first.split_group_id = Some(split_group_id.clone());
    second.split_group_id = Some(split_group_id.clone());
    first.split_parent = Some(block_id.clone());
    second.split_parent = Some(block_id.clone());
    first.split_order = Some(0);
    second.split_order = Some(1);
    first.split_parent_group = previous_group.clone();
    second.split_parent_group = previous_group;
    first.split_ancestors = split_ancestors.clone();
    second.split_ancestors = split_ancestors;
    second.id = format!("{block_id}-split");
    if data.blocks.iter().any(|b| b.id == second.id) {
        second.id = format!("{block_id}-split-{}", crate::core::time::now_iso().replace(':', ""));
    }
    second.order = original.order + 1;
    data.blocks[pos] = first;
    data.blocks.insert(pos + 1, second);
    for (i, b) in data.blocks.iter_mut().enumerate() { b.order = (i + 1) as i32; }
    data.blocks.sort_by_key(|b| (b.order, b.id.clone()));
    crate::pdf::layout::compute_columns(data.width, &mut data.blocks);
    save_page_for_edit(&state.db, &state.app_data_dir, &id, &data).await?;
    Ok(data.blocks.into_iter().filter(|b| b.id == block_id || b.id.starts_with(&format!("{block_id}-split"))).collect())
}

#[tauri::command]
#[instrument(skip(state))]
pub async fn paper_layout_undo_split(
    state: State<'_, crate::AppState>,
    id: String,
    page: u16,
    split_group_id: String,
) -> Result<Vec<LayoutBlock>, String> {
    let mut pages = load_layout_pages(&state.db, &id).await?;
    let mut page_data = pages.get_mut(&page).ok_or_else(|| format!("缺少第 {page} 页布局"))?.clone();
    let mut group: Vec<(usize, LayoutBlock)> = page_data.blocks.iter().cloned().enumerate()
        .filter(|(_, b)| b.split_group_id.as_deref() == Some(split_group_id.as_str()))
        .collect();
    if group.len() < 2 {
        return Err("拆分片段不完整，无法撤销".into());
    }
    group.sort_by_key(|(_, b)| b.split_order.unwrap_or(0));
    let first = group[0].1.clone();
    let second = group[1].1.clone();
    let parent = first.split_parent.clone().unwrap_or_else(|| first.id.clone());
    let insert_at = group.iter().map(|(i, _)| *i).min().unwrap_or(page_data.blocks.len());

    let paper = paper_service::get_paper(&state.db, &id).await.map_err(|e| e.to_string())?;
    let rel = paper.file_path.as_deref().ok_or_else(|| "该文献没有关联的 PDF 文件".to_string())?;
    let pdf = crate::file_store::resolve_blob_path(&state.app_data_dir, rel);
    let layout_pages = crate::pdf::extractor::extract_layout_pages(&pdf).map_err(|e| e.to_string())?;
    let layout_page = layout_pages.into_iter().find(|p| p.page == page);

    let mut merged = first.clone();
    merged.id = parent.clone();
    merged.source_ids = first.source_ids.iter().chain(second.source_ids.iter()).cloned().collect();
    merged.source_text = if let Some(lp) = &layout_page {
        crate::pdf::layout::join_source_text(lp, &merged.source_ids, false)
    } else {
        format!("{} {}", first.source_text, second.source_text)
    };
    merged.bbox = [
        first.bbox[0].min(second.bbox[0]), first.bbox[1].min(second.bbox[1]),
        first.bbox[2].max(second.bbox[2]), first.bbox[3].max(second.bbox[3]),
    ];
    merged.parts = vec![merged.bbox];
    merged.part_pages.clear();
    merged.markdown = merged.source_text.clone();
    merged.flow_id = None;
    merged.continues_from = None;
    merged.continues_previous = false;
    merged.continuation = None;
    let mut ancestors = first.split_ancestors.clone();
    let parent_group = if !ancestors.is_empty() {
        ancestors.remove(0).into()
    } else {
        first.split_parent_group.clone()
    };
    merged.split_group_id = parent_group;
    merged.split_parent = None;
    merged.split_order = None;
    merged.split_parent_group = None;
    merged.split_ancestors = ancestors;
    merged.edited = true;

    page_data.blocks.retain(|b| b.split_group_id.as_deref() != Some(split_group_id.as_str()));
    let insert_at = insert_at.min(page_data.blocks.len());
    page_data.blocks.insert(insert_at, merged);
    for (i, b) in page_data.blocks.iter_mut().enumerate() { b.order = (i + 1) as i32; }
    page_data.blocks.sort_by_key(|b| (b.order, b.id.clone()));
    crate::pdf::layout::compute_columns(page_data.width, &mut page_data.blocks);
    save_layout_page(&state.db, &id, &page_data).await?;
    Ok(page_data.blocks)
}

#[tauri::command]
#[instrument(skip(state))]
pub async fn paper_layout_translations_get(
    state: State<'_, crate::AppState>,
    paper_id: String,
    target_lang: String,
) -> Result<std::collections::HashMap<String, String>, String> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT block_id, markdown FROM paper_layout_translations
         WHERE paper_id = ? AND target_lang = ? ORDER BY block_id",
    )
    .bind(&paper_id)
    .bind(&target_lang)
    .fetch_all(&state.db)
    .await
    .map_err(|e| format!("db: {e}"))?;
    Ok(rows.into_iter().collect())
}

#[tauri::command]
#[instrument(skip(state))]
pub async fn paper_layout_translation_set(
    state: State<'_, crate::AppState>,
    paper_id: String,
    block_id: String,
    target_lang: String,
    markdown: String,
) -> Result<(), String> {
    let now = crate::core::time::now_iso();
    sqlx::query(
        "INSERT INTO paper_layout_translations
            (paper_id, block_id, target_lang, markdown, updated_at)
         VALUES (?, ?, ?, ?, ?)
         ON CONFLICT(paper_id, block_id, target_lang)
         DO UPDATE SET markdown = excluded.markdown, updated_at = excluded.updated_at",
    )
    .bind(&paper_id)
    .bind(&block_id)
    .bind(&target_lang)
    .bind(&markdown)
    .bind(&now)
    .execute(&state.db)
    .await
    .map_err(|e| format!("db: {e}"))?;
    Ok(())
}

#[tauri::command]
#[instrument(skip(state))]
pub async fn paper_layout_translations_clear(
    state: State<'_, crate::AppState>,
    paper_id: String,
    block_ids: Vec<String>,
    target_lang: String,
) -> Result<(), String> {
    for block_id in block_ids {
        sqlx::query(
            "DELETE FROM paper_layout_translations
             WHERE paper_id = ? AND block_id = ? AND target_lang = ?",
        )
        .bind(&paper_id)
        .bind(&block_id)
        .bind(&target_lang)
        .execute(&state.db)
        .await
        .map_err(|e| format!("db: {e}"))?;
    }
    Ok(())
}

