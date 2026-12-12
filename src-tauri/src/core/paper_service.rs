use std::path::Path;

use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use tracing::{info, instrument, warn};
use uuid::Uuid;

use crate::core::error::{Result, SikuError};
use crate::core::models::{ListPapersParams, Paper, PaperInput};
use crate::core::time::now_iso;
use crate::file_store;
use crate::pdf;
use crate::pdf::chunker::ChunkConfig;

/// Metadata used to create or finalize a paper import, whether the source is a
/// local PDF, a downloaded PDF, or a metadata-only link.
#[derive(Debug, Clone, Default)]
pub struct ImportMetadata {
    pub title: String,
    pub authors: Vec<String>,
    pub year: Option<i32>,
    pub journal: Option<String>,
    pub doi: Option<String>,
    pub url: Option<String>,
    pub abstract_text: Option<String>,
    pub keywords: Vec<String>,
    pub file_path: Option<String>,
    pub file_size: Option<i64>,
    pub page_count: Option<i32>,
    pub language: Option<String>,
    pub isbn: Option<String>,
}

/// Common finalization step for all import paths: insert the paper record,
/// create the attachment (if a PDF is available), generate thumbnail, and
/// extract text/chunks.
#[instrument(skip(db, app_data_dir, metadata), fields(paper_id = %paper_id))]
pub async fn finalize_paper_import(
    db: &SqlitePool,
    app_data_dir: &Path,
    paper_id: String,
    file_name: &str,
    metadata: ImportMetadata,
) -> Result<Paper> {
    let now = now_iso();
    let authors_json = serde_json::to_string(&metadata.authors).unwrap_or_else(|_| "[]".to_string());
    let keywords_json = serde_json::to_string(&metadata.keywords).unwrap_or_else(|_| "[]".to_string());
    let language = metadata.language.unwrap_or_else(|| "en".to_string());

    // Insert paper record
    let paper: Paper = sqlx::query_as(
        r#"INSERT INTO papers (
            id, title, authors, year, journal, doi, url, abstract, keywords,
            file_path, file_size, page_count, language, isbn,
            created_at, updated_at, imported_at
        ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?,
            ?, ?, ?, ?, ?,
            ?, ?, ?)
        RETURNING id, title, authors, year, journal, doi, url, abstract, keywords,
            citation_key, bibtex, file_path, file_size, page_count, language,
            item_type, volume, issue, pages, conference_name, publisher, place, editor,
            series, edition, isbn, issn, num_pages, archive_location, call_number, rights,
            deleted_at, is_favorite, read_status, last_read_at, created_at, updated_at, imported_at"#,
    )
    .bind(&paper_id)
    .bind(&metadata.title)
    .bind(&authors_json)
    .bind(metadata.year)
    .bind(&metadata.journal)
    .bind(&metadata.doi)
    .bind(&metadata.url)
    .bind(&metadata.abstract_text)
    .bind(&keywords_json)
    .bind(&metadata.file_path)
    .bind(metadata.file_size)
    .bind(metadata.page_count)
    .bind(&language)
    .bind(&metadata.isbn)
    .bind(&now)
    .bind(&now)
    .bind(&now)
    .fetch_one(db)
    .await?;

    // Create attachment record only when a PDF is present.
    if let Some(ref path) = metadata.file_path {
        let attachment_id = Uuid::new_v4().to_string();
        sqlx::query(
            "INSERT INTO attachments (id, paper_id, file_name, file_path, file_type, created_at) VALUES (?, ?, ?, ?, 'pdf', ?)",
        )
        .bind(&attachment_id)
        .bind(&paper_id)
        .bind(file_name)
        .bind(path)
        .bind(&now)
        .execute(db)
        .await?;
    }

    // Auto-create knowledge_item linking to the research domain
    let ki_id = Uuid::new_v4().to_string();
    let _ = sqlx::query(
        "INSERT OR IGNORE INTO knowledge_items (id, domain_id, title, content_type, content, source_type, source_id, tags, metadata, created_at, updated_at)
         VALUES (?, 'dom-research', ?, 'paper_ref', NULL, 'paper', ?, '[]', '{}', ?, ?)"
    )
    .bind(&ki_id)
    .bind(&metadata.title)
    .bind(&paper_id)
    .bind(&now)
    .bind(&now)
    .execute(db)
    .await;

    // Deep PDF parsing, only when a PDF is available.
    if let Some(ref pdf_rel_path) = metadata.file_path {
        let pdf_path = file_store::resolve_blob_path(app_data_dir, pdf_rel_path);

        // Generate thumbnail (best-effort)
        let thumbnail_path = file_store::thumbnail_path(app_data_dir, &paper_id);
        if let Err(e) = pdf::renderer::render_thumbnail(&pdf_path, &thumbnail_path) {
            warn!(
                paper_id = %paper_id,
                error = %e,
                "failed to generate thumbnail"
            );
        }

        // Extract full text and chunk
        match pdf::extractor::extract_text(&pdf_path) {
            Ok(pages) => {
                if !pages.is_empty() {
                    info!(
                        paper_id = %paper_id,
                        page_count = pages.len(),
                        "text extraction completed"
                    );

                    // Update page count if metadata didn't have it
                    if metadata.page_count.is_none() {
                        let _ = sqlx::query("UPDATE papers SET page_count = ?, updated_at = ? WHERE id = ?")
                            .bind(pages.len() as i32)
                            .bind(crate::core::time::now_iso())
                            .bind(&paper_id)
                            .execute(db)
                            .await;
                    }

                    match insert_chunks_for_paper(db, &paper_id, &pages).await {
                        Ok(n) => info!(paper_id = %paper_id, chunk_count = n, "text chunking completed"),
                        Err(e) => warn!(paper_id = %paper_id, error = %e, "chunking failed"),
                    }

                    // Figure/table metadata for paper_snapshot (best-effort).
                    match replace_paper_figures(db, &paper_id, &pdf_path).await {
                        Ok(n) => info!(paper_id = %paper_id, figure_count = n, "figure metadata extracted"),
                        Err(e) => warn!(paper_id = %paper_id, error = %e, "figure extraction failed"),
                    }
                }
            }
            Err(e) => {
                warn!(
                    paper_id = %paper_id,
                    error = %e,
                    "text extraction failed, skipping chunking"
                );
            }
        }
    }

    info!(
        paper_id = %paper_id,
        title = %metadata.title,
        pages = ?metadata.page_count,
        "paper import completed"
    );

    Ok(paper)
}

/// Full import pipeline: copy file, extract metadata, create records.
#[instrument(skip(db, app_data_dir, source_path), fields(paper_id))]
pub async fn import_paper(
    db: &SqlitePool,
    app_data_dir: &Path,
    source_path: &Path,
) -> Result<Paper> {
    let paper_id = Uuid::new_v4().to_string();
    let import_id = Uuid::new_v4().to_string();
    let now = now_iso();

    // Validate source exists
    if !source_path.exists() {
        return Err(SikuError::NotFound(format!(
            "source file not found: {}",
            source_path.display()
        )));
    }

    let file_name = source_path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "unknown.pdf".to_string());

    // Create import record (status: processing)
    sqlx::query(
        "INSERT INTO imports (id, file_path, source_url, status, created_at) VALUES (?, ?, NULL, 'processing', ?)",
    )
    .bind(&import_id)
    .bind(source_path.to_string_lossy().to_string())
    .bind(&now)
    .execute(db)
    .await?;

    // Copy PDF to content-addressed blob storage
    let blob_rel_path = file_store::copy_file_to_blob(app_data_dir, source_path)?;
    if let Some((hash, ext)) = file_store::parse_blob_path(&blob_rel_path) {
        crate::sync::attachments::mark_blob_pending_push(db, app_data_dir, &hash, &ext).await;
    }
    let file_size = std::fs::metadata(source_path)
        .map(|m| m.len() as i64)
        .unwrap_or(0);

    info!(
        paper_id = %paper_id,
        file_size = file_size,
        "PDF copied to managed storage"
    );

    // Extract metadata
    let extracted = pdf::parser::extract_metadata(source_path).unwrap_or_else(|e| {
        warn!("metadata extraction failed, using defaults: {}", e);
        pdf::parser::PdfMetadata {
            title: Some(file_name.trim_end_matches(".pdf").to_string()),
            authors: vec![],
            subject: None,
            keywords: vec![],
            page_count: 0,
        }
    });

    let title = extracted.title.unwrap_or_else(|| {
        file_name
            .trim_end_matches(".pdf")
            .trim_end_matches(".PDF")
            .to_string()
    });

    let metadata = ImportMetadata {
        title,
        authors: extracted.authors,
        year: None,
        journal: None,
        doi: None,
        url: None,
        abstract_text: extracted.subject,
        keywords: extracted.keywords,
        file_path: Some(blob_rel_path),
        file_size: Some(file_size),
        page_count: if extracted.page_count > 0 {
            Some(extracted.page_count as i32)
        } else {
            None
        },
        language: None,
        isbn: None,
    };

    let paper = finalize_paper_import(db, app_data_dir, paper_id, &file_name, metadata).await?;

    // Update import record to completed
    sqlx::query("UPDATE imports SET status = 'completed', paper_id = ?, completed_at = ? WHERE id = ?")
        .bind(&paper.id)
        .bind(&now)
        .bind(&import_id)
        .execute(db)
        .await?;

    Ok(paper)
}

/// Insert chunk rows inside an existing transaction.
async fn insert_chunks_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    paper_id: &str,
    chunks: &[pdf::chunker::ChunkData],
    now: &str,
) -> Result<()> {
    for chunk in chunks {
        let chunk_id = Uuid::new_v4().to_string();
        sqlx::query(
            "INSERT INTO chunks (id, paper_id, content, search_text, page_start, page_end, section, section_path, block_type, is_tail, chunk_index, token_count, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&chunk_id)
        .bind(paper_id)
        .bind(&chunk.content)
        // CJK bigram form for the Chinese-capable FTS index (ai/query.rs).
        .bind(crate::ai::query::bigram_index_text(&chunk.content))
        .bind(chunk.page_start)
        .bind(chunk.page_end)
        .bind(&chunk.section)
        .bind(&chunk.section_path)
        .bind(chunk.block_type.as_str())
        .bind(if chunk.is_tail { 1 } else { 0 })
        .bind(chunk.chunk_index)
        .bind(chunk.token_count)
        .bind(now)
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

/// Insert figure/table metadata rows inside an existing transaction.
/// Callers must have already deleted the paper's previous rows.
async fn insert_figures_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    paper_id: &str,
    figures: &[pdf::figures::FigureRecord],
    now: &str,
) -> Result<()> {
    for fig in figures {
        let bbox = fig
            .bbox
            .map(|b| serde_json::to_string(&b).unwrap_or_default());
        let caption_bbox = fig
            .caption_bbox
            .map(|b| serde_json::to_string(&b).unwrap_or_default());
        sqlx::query(
            "INSERT INTO paper_figures (id, paper_id, page, kind, label, caption, bbox, caption_bbox, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(paper_id)
        .bind(fig.page as i32)
        .bind(fig.kind.as_str())
        .bind(&fig.label)
        .bind(&fig.caption)
        .bind(bbox)
        .bind(caption_bbox)
        .bind(now)
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

/// Re-extract figure/table metadata for a paper and swap the rows in
/// atomically. Best-effort at the call sites: a failure only means the
/// paper_snapshot label lookup degrades for this paper.
pub(crate) async fn replace_paper_figures(
    db: &SqlitePool,
    paper_id: &str,
    pdf_path: &Path,
) -> Result<usize> {
    let figures = pdf::figures::extract_figures(pdf_path)?;
    let now = now_iso();
    let mut tx = db.begin().await?;
    sqlx::query("DELETE FROM paper_figures WHERE paper_id = ?")
        .bind(paper_id)
        .execute(&mut *tx)
        .await?;
    insert_figures_tx(&mut tx, paper_id, &figures, &now).await?;
    tx.commit().await?;
    Ok(figures.len())
}

/// Build one paper's figure index on demand and remember that it was attempted.
///
/// Two situations used to be indistinguishable: "the index was never built"
/// (papers imported before figure metadata existed are never backfilled) and
/// "this paper really has no figure captions". The scan row records the second,
/// so a caption-less paper is not re-parsed on every launch, while a paper with
/// a missing index gets fixed the first time something asks for it.
pub(crate) async fn index_figures(
    db: &SqlitePool,
    paper_id: &str,
    pdf_path: &Path,
) -> Result<usize> {
    let count = replace_paper_figures(db, paper_id, pdf_path).await?;
    let _ = sqlx::query(
        "INSERT INTO paper_figure_scans (paper_id, figures, scanned_at) VALUES (?, ?, ?)
         ON CONFLICT (paper_id) DO UPDATE SET figures = excluded.figures,
           scanned_at = excluded.scanned_at",
    )
    .bind(paper_id)
    .bind(count as i64)
    .bind(now_iso())
    .execute(db)
    .await;
    Ok(count)
}

/// Build the figure index for papers that never got one.
///
/// The figure index shipped after most of a long-lived library was imported, and
/// nothing ever went back for those papers: every `paper_snapshot(label=…)` on
/// them answered "no figure found" and fell back to a coarse page crop. This
/// walks the backlog in bounded batches (one launch picks up where the last one
/// stopped, because a finished paper leaves rows behind or a scan marker) so the
/// first launch after an upgrade repairs the library without blocking the UI.
pub async fn backfill_figure_index(
    db: &SqlitePool,
    app_data_dir: &Path,
    limit: usize,
) -> Result<usize> {
    let pending: Vec<(String, String)> = sqlx::query_as(
        "SELECT p.id, p.file_path FROM papers p
         WHERE p.deleted_at IS NULL
           AND p.file_path IS NOT NULL AND p.file_path <> ''
           AND EXISTS (SELECT 1 FROM chunks c WHERE c.paper_id = p.id)
           AND NOT EXISTS (SELECT 1 FROM paper_figures f WHERE f.paper_id = p.id)
           AND NOT EXISTS (SELECT 1 FROM paper_figure_scans s WHERE s.paper_id = p.id)
         ORDER BY p.created_at
         LIMIT ?",
    )
    .bind(limit as i64)
    .fetch_all(db)
    .await?;

    let mut done = 0usize;
    let total = pending.len();
    for (paper_id, rel_path) in pending {
        let path = file_store::resolve_blob_path(app_data_dir, &rel_path);
        if !path.exists() {
            continue;
        }
        match index_figures(db, &paper_id, &path).await {
            Ok(n) => {
                done += 1;
                if n > 0 {
                    info!(paper_id = %paper_id, figures = n, "figure backfill indexed");
                }
            }
            Err(e) => warn!(paper_id = %paper_id, error = %e, "figure backfill failed"),
        }
        // Yield between papers: pdfium work is serialized process-wide, so a
        // tight loop would stall the reader's rendering.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    if total > 0 {
        info!(done, total, "figure backfill batch finished");
    }
    Ok(done)
}

/// Kick off embedding generation in the background. The embedder picks up
/// whatever chunks of the paper still lack vectors, so it is safe to call
/// this after any chunk rewrite.
fn spawn_embedding_task(db: &SqlitePool, paper_id: &str) {
    let db_clone = db.clone();
    let pid = paper_id.to_string();
    tokio::spawn(async move {
        match crate::ai::embedder::generate_embeddings_for_paper(&db_clone, &pid).await {
            Ok(n) => info!(paper_id = %pid, count = n, "embeddings generated"),
            Err(e) => warn!(paper_id = %pid, error = %e, "embedding generation failed"),
        }
    });
}

/// Chunk extracted pages, persist the chunks (in one transaction), and kick
/// off embedding generation in the background. Returns the number of chunks
/// written. Does NOT delete existing chunks — callers handle cleanup as
/// needed.
#[instrument(skip(db))]
pub async fn insert_chunks_for_paper(
    db: &SqlitePool,
    paper_id: &str,
    pages: &[crate::pdf::extractor::PageText],
) -> Result<usize> {
    let config = ChunkConfig::default();
    let chunks = pdf::chunker::chunk_pages(pages, &config);
    if chunks.is_empty() {
        return Ok(0);
    }

    let now = now_iso();
    let mut tx = db.begin().await?;
    insert_chunks_tx(&mut tx, paper_id, &chunks, &now).await?;
    tx.commit().await?;

    spawn_embedding_task(db, paper_id);

    Ok(chunks.len())
}

/// What a rebuild produced. A text-only report hid the fact that the figure
/// index was empty — the user saw "索引已重建" while `paper_snapshot(label=…)`
/// kept saying "no figure found".
#[derive(Debug, Clone, Copy, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReprocessSummary {
    pub chunks: usize,
    pub figures: usize,
    /// Figures whose caption carries a bbox: the ones a label snapshot can crop
    /// precisely instead of falling back to a coarse page region.
    pub croppable_figures: usize,
}

/// Rebuild a paper's text index from its stored PDF: re-extract and re-chunk
/// FIRST (a parse failure leaves the existing index intact), then atomically
/// swap old chunks for new ones (embeddings cascade-delete, FTS stays in
/// sync via triggers), and finally re-embed in the background.
#[instrument(skip(db))]
pub async fn reprocess_paper_index(
    db: &SqlitePool,
    app_data_dir: &Path,
    paper: &Paper,
) -> Result<ReprocessSummary> {
    // Serialize rebuilds: concurrent DELETE+INSERT cycles (double-click,
    // multiple windows) would interleave and produce duplicate chunks.
    static REPROCESS_LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    let _guard = REPROCESS_LOCK
        .get_or_init(|| tokio::sync::Mutex::new(()))
        .lock()
        .await;

    let Some(rel_path) = paper.file_path.as_deref() else {
        return Err(SikuError::NotFound("该文献没有关联的 PDF 文件".into()));
    };
    let path = file_store::resolve_blob_path(app_data_dir, rel_path);
    if !path.exists() {
        return Err(SikuError::NotFound(format!("PDF 文件不存在: {path:?}")));
    }

    // Extract + chunk BEFORE touching the database. When AI layout has
    // completed pages, use its block order; otherwise use the PDFium text
    // pipeline. Partial layouts are merged page-by-page so no page vanishes.
    let layout_pages = layout_text_pages(db, &paper.id).await?;
    let pages = if let Some((layout_pages, seen)) = layout_pages {
        let complete = paper
            .page_count
            .map(|n| (1..=n.max(0) as u16).all(|p| seen.contains(&p)))
            .unwrap_or(true);
        if complete {
            layout_pages
        } else {
            let mut merged = layout_pages;
            merged.extend(
                pdf::extractor::extract_text(&path)?
                    .into_iter()
                    .filter(|p| !seen.contains(&p.page)),
            );
            merged.sort_by_key(|p| p.page);
            merged
        }
    } else {
        pdf::extractor::extract_text(&path)?
    };
    let config = ChunkConfig::default();
    let chunks = pdf::chunker::chunk_pages(&pages, &config);
    // Figure/table metadata comes from the same PDF pass — a failure here
    // must not block the text index rebuild (label lookup simply degrades).
    let figures = pdf::figures::extract_figures(&path).unwrap_or_else(|e| {
        warn!(paper_id = %paper.id, error = %e, "figure extraction failed");
        Vec::new()
    });

    // Atomic swap: old chunks out (embeddings cascade via FK, chunks_fts via
    // triggers), new chunks in, page count refreshed.
    let now = now_iso();
    let mut tx = db.begin().await?;
    sqlx::query("DELETE FROM chunks WHERE paper_id = ?")
        .bind(&paper.id)
        .execute(&mut *tx)
        .await?;
    insert_chunks_tx(&mut tx, &paper.id, &chunks, &now).await?;
    // The dual-pane paragraph cache derives from the same text layer —
    // recompute it on next open.
    sqlx::query("DELETE FROM paper_paragraphs WHERE paper_id = ?")
        .bind(&paper.id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM paper_figures WHERE paper_id = ?")
        .bind(&paper.id)
        .execute(&mut *tx)
        .await?;
    insert_figures_tx(&mut tx, &paper.id, &figures, &now).await?;
    sqlx::query("UPDATE papers SET page_count = ?, updated_at = ? WHERE id = ?")
        .bind(pages.len() as i32)
        .bind(&now)
        .bind(&paper.id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;

    if !chunks.is_empty() {
        spawn_embedding_task(db, &paper.id);
    }

    let croppable_figures = figures.iter().filter(|f| f.caption_bbox.is_some()).count();
    info!(
        paper_id = %paper.id,
        chunks = chunks.len(),
        figures = figures.len(),
        croppable_figures,
        "index rebuilt"
    );

    Ok(ReprocessSummary {
        chunks: chunks.len(),
        figures: figures.len(),
        croppable_figures,
    })
}

/// Bump when the extraction pipeline's output shape changes (geometry fixes,
/// new char sources) — cached paragraphs from older versions are recomputed.
///
/// v3: page `/Rotate` is applied before line reconstruction (landscape tables
/// on `/Rotate 90|270` pages were being shredded into one-char lines).
// 4: paragraphs carry per-line anchors (bbox + UTF-16 length) for the
// dual-pane line-level sync; older cached JSON has no `lines` and must be
// re-extracted.
// 7: line sources now split columns / clamp bad glyph bounds, and the text
// pane prefers AI layout block grouping when a current layout exists. Older
// cached paragraph lists must be re-extracted.
const PARAGRAPH_EXTRACTOR_VERSION: i32 = 7;

/// AI layout blocks are the authoritative paragraph grouping whenever a page
/// has a completed layout. This is what keeps the text pane's paragraph
/// boundaries (and bboxes) aligned with the Markdown pane. Pages without a
/// usable layout fall back to the PDFium auto-grouping below.
async fn paragraphs_from_layout(
    db: &SqlitePool,
    paper_id: &str,
) -> Result<Option<(Vec<crate::pdf::extractor::AnchoredParagraph>, std::collections::BTreeSet<u16>)>> {
    use crate::pdf::layout::{LayoutPageResult, PROMPT_VERSION};
    let prompt: Option<(String, String, String)> = sqlx::query_as(
        "SELECT model, prompt_version, source_hash FROM paper_layouts WHERE paper_id = ?",
    )
    .bind(paper_id)
    .fetch_optional(db)
    .await?;
    if !prompt.is_some_and(|(model, version, hash)| {
        version == PROMPT_VERSION
            && crate::pdf::layout::layout_version_is_readable(&model, &hash)
    }) {
        return Ok(None);
    }
    let rows: Vec<(i64, String)> = sqlx::query_as(
        "SELECT page, page_json FROM paper_layout_pages WHERE paper_id = ? AND status = 'done' ORDER BY page",
    )
    .bind(paper_id)
    .fetch_all(db)
    .await?;
    if rows.is_empty() { return Ok(None); }
    let mut by_page: std::collections::BTreeMap<u16, Vec<crate::pdf::extractor::AnchoredParagraph>> =
        std::collections::BTreeMap::new();
    for (page, json) in rows {
        let Ok(result) = serde_json::from_str::<LayoutPageResult>(&json) else { continue };
        let mut blocks = result.blocks;
        blocks.sort_by_key(|b| b.order);
        let mut paragraphs = Vec::new();
        for block in blocks {
            if !block.visible || block.source_text.trim().is_empty() { continue; }
            if matches!(block.kind.as_str(), "metadata" | "page-header" | "page-footer" | "figure") { continue; }
            let [x0, y0, x1, y1] = block.bbox;
            if !(x1 > x0 && y1 > y0) { continue; }
            paragraphs.push(crate::pdf::extractor::AnchoredParagraph {
                page: page as u16,
                bbox: Some([x0, y0, x1, y1]),
                text: block.source_text.trim().to_string(),
            });
        }
        if !paragraphs.is_empty() { by_page.insert(page as u16, paragraphs); }
    }
    if by_page.is_empty() { return Ok(None); }
    let pages = by_page.keys().copied().collect();
    Ok(Some((by_page.into_values().flatten().collect(), pages)))
}

/// Text pages projected from AI layout block order and grouped by semantic
/// flows, so a cross-page paragraph is one chunk source rather than two.
async fn layout_text_pages(
    db: &SqlitePool,
    paper_id: &str,
) -> Result<Option<(Vec<crate::pdf::extractor::PageText>, std::collections::BTreeSet<u16>)>> {
    use crate::pdf::layout::{LayoutPageResult, PROMPT_VERSION};
    let prompt: Option<(String, String, String)> = sqlx::query_as(
        "SELECT model, prompt_version, source_hash FROM paper_layouts WHERE paper_id = ?",
    )
    .bind(paper_id)
    .fetch_optional(db)
    .await?;
    if !prompt.is_some_and(|(model, version, hash)| {
        version == PROMPT_VERSION
            && crate::pdf::layout::layout_version_is_readable(&model, &hash)
    }) {
        return Ok(None);
    }
    let rows: Vec<(i64, String)> = sqlx::query_as(
        "SELECT page, page_json FROM paper_layout_pages WHERE paper_id = ? AND status = 'done' ORDER BY page",
    )
    .bind(paper_id)
    .fetch_all(db)
    .await?;
    let mut ordered: Vec<(u16, crate::pdf::layout::LayoutBlock)> = Vec::new();
    for (page, json) in rows {
        let Ok(result) = serde_json::from_str::<LayoutPageResult>(&json) else { continue };
        let mut blocks = result.blocks;
        blocks.sort_by_key(|b| b.order);
        for block in blocks {
            if block.visible
                && !block.source_text.trim().is_empty()
                && !matches!(block.kind.as_str(), "metadata" | "page-header" | "page-footer" | "figure")
            {
                ordered.push((page as u16, block));
            }
        }
    }
    if ordered.is_empty() { return Ok(None); }
    use std::collections::{BTreeMap, BTreeSet, HashMap};
    let mut parent: HashMap<String, String> = ordered.iter().map(|(_, b)| (b.id.clone(), b.id.clone())).collect();
    fn find(parent: &mut HashMap<String, String>, id: &str) -> String {
        let p = parent.get(id).cloned().unwrap_or_else(|| id.to_string());
        if p == id { return p; }
        let root = find(parent, &p);
        parent.insert(id.to_string(), root.clone());
        root
    }
    fn union(parent: &mut HashMap<String, String>, a: &str, b: &str) {
        let ra = find(parent, a);
        let rb = find(parent, b);
        if ra != rb { parent.insert(rb, ra); }
    }
    let by_id: HashMap<String, usize> = ordered.iter().enumerate().map(|(i, (_, b))| (b.id.clone(), i)).collect();
    let mut previous_by_page: BTreeMap<u16, String> = BTreeMap::new();
    for (page, block) in &ordered {
        if block.kind == "paragraph" { previous_by_page.insert(*page, block.id.clone()); }
    }
    for (_, block) in &ordered {
        if !matches!(block.kind.as_str(), "paragraph" | "abstract") { continue; }
        if let Some(flow) = block.flow_id.as_deref().filter(|f| !f.trim().is_empty()) {
            if let Some(first) = ordered.iter()
                .find(|(_, b)| matches!(b.kind.as_str(), "paragraph" | "abstract") && b.flow_id.as_deref() == Some(flow))
                .map(|(_, b)| b.id.clone())
            {
                union(&mut parent, &first, &block.id);
            }
        }
        if let Some(from) = block.continues_from.as_deref() {
            if let Some((_, target)) = ordered.iter().find(|(_, b)| b.id == from) {
                if matches!(target.kind.as_str(), "paragraph" | "abstract") {
                    union(&mut parent, from, &block.id);
                }
            }
        }
        if block.continues_previous {
            if let Some(prev) = previous_by_page.get(&block.page.saturating_sub(1)) {
                if by_id.contains_key(prev) { union(&mut parent, prev, &block.id); }
            }
        }
    }
    let mut groups: BTreeMap<String, Vec<(u16, crate::pdf::layout::LayoutBlock)>> = BTreeMap::new();
    for (page, block) in ordered {
        let root = find(&mut parent, &block.id);
        groups.entry(root).or_default().push((page, block));
    }
    let mut seen = BTreeSet::new();
    let mut pages = Vec::new();
    let mut grouped: Vec<Vec<(u16, crate::pdf::layout::LayoutBlock)>> = groups.into_values().collect();
    // BTreeMap is keyed by the union root id, which is not reading order.
    grouped.sort_by_key(|g| {
        let first = g.first().map(|(p, b)| (*p, b.order, b.id.clone()));
        first.unwrap_or((u16::MAX, i32::MAX, String::new()))
    });
    for group in grouped {
        if group.is_empty() { continue; }
        let page_start = group.iter().map(|(p, _)| *p).min().unwrap_or(1);
        let page_end = group.iter().map(|(p, _)| *p).max().unwrap_or(page_start);
        let mut text = String::new();
        for (_, block) in &group {
            let part = block.source_text.trim();
            if part.is_empty() { continue; }
            if text.is_empty() { text.push_str(part); }
            else if text.ends_with('-') && part.chars().next().is_some_and(char::is_lowercase) {
                text.pop();
                text.push_str(part);
            } else {
                text.push_str("\n\n");
                text.push_str(part);
            }
        }
        if text.is_empty() { continue; }
        for (page, _) in &group { seen.insert(*page); }
        pages.push(crate::pdf::extractor::PageText { page: page_start, page_end: Some(page_end), text });
    }
    if pages.is_empty() { return Ok(None); }
    Ok(Some((pages, seen)))
}

/// Anchored paragraphs (page + bbox + text) for the reader's dual-pane view.
/// Computed from the PDF on first request and cached in the device-local
/// paper_paragraphs table; reprocess_paper_index invalidates the cache, and
/// a version mismatch (extractor upgraded) forces recomputation.
#[instrument(skip(db))]
pub async fn get_paragraphs(
    db: &SqlitePool,
    app_data_dir: &Path,
    paper: &Paper,
) -> Result<Vec<crate::pdf::extractor::AnchoredParagraph>> {
    if let Some((layout_paragraphs, layout_pages)) = paragraphs_from_layout(db, &paper.id).await? {
        let complete = paper
            .page_count
            .map(|n| (1..=n.max(0) as u16).all(|p| layout_pages.contains(&p)))
            .unwrap_or(true);
        if complete {
            return Ok(layout_paragraphs);
        }
        let rel_path = paper
            .file_path
            .as_deref()
            .ok_or_else(|| SikuError::NotFound("该文献没有关联的 PDF 文件".into()))?;
        let path = file_store::resolve_blob_path(app_data_dir, rel_path);
        let fallback = pdf::extractor::extract_paragraphs(&path)?;
        let mut out = layout_paragraphs;
        out.extend(fallback.into_iter().filter(|p| !layout_pages.contains(&p.page)));
        out.sort_by_key(|p| p.page);
        return Ok(out);
    }
    if let Some((json, version)) = sqlx::query_as::<_, (String, i32)>(
        "SELECT paragraphs, version FROM paper_paragraphs WHERE paper_id = ?",
    )
    .bind(&paper.id)
    .fetch_optional(db)
    .await?
    {
        if version == PARAGRAPH_EXTRACTOR_VERSION {
            if let Ok(v) = serde_json::from_str(&json) {
                return Ok(v);
            }
        }
    }
    let rel_path = paper
        .file_path
        .as_deref()
        .ok_or_else(|| SikuError::NotFound("该文献没有关联的 PDF 文件".into()))?;
    let path = file_store::resolve_blob_path(app_data_dir, rel_path);
    if !path.exists() {
        return Err(SikuError::NotFound(format!("PDF 文件不存在: {path:?}")));
    }
    let paragraphs = pdf::extractor::extract_paragraphs(&path)?;
    let json = serde_json::to_string(&paragraphs)
        .map_err(|e| SikuError::PdfParse(format!("json: {e}")))?;
    sqlx::query(
        "INSERT OR REPLACE INTO paper_paragraphs (paper_id, paragraphs, version, created_at) VALUES (?, ?, ?, ?)",
    )
    .bind(&paper.id)
    .bind(&json)
    .bind(PARAGRAPH_EXTRACTOR_VERSION)
    .bind(now_iso())
    .execute(db)
    .await?;
    Ok(paragraphs)
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct MetadataEnrichmentResult {
    pub updated: bool,
    pub fields: Vec<String>,
}

async fn find_work_by_title(
    title: &str,
    proxy: Option<&str>,
) -> std::result::Result<Option<crate::ai::scraping::metadata::CrossrefWork>, String> {
    let results = crate::ai::scraping::metadata::search_works(title, 5, proxy).await?;
    Ok(results.into_iter().find(|work| {
        work.title
            .as_deref()
            .map(|candidate| title_similar(title, candidate))
            .unwrap_or(false)
    }))
}

fn fill_metadata_field(
    current: &Option<String>,
    incoming: &Option<String>,
    output: &mut Option<String>,
    key: &str,
    fields: &mut Vec<String>,
) {
    if !current.as_deref().unwrap_or("").trim().is_empty() {
        return;
    }
    if let Some(value) = incoming.as_ref().filter(|value| !value.trim().is_empty()) {
        *output = Some(value.clone());
        fields.push(key.to_string());
    }
}

fn merge_metadata_enrichment(
    paper: &Paper,
    work: &crate::ai::scraping::metadata::CrossrefWork,
) -> (PaperInput, MetadataEnrichmentResult) {
    let current_authors: Vec<String> = serde_json::from_str(&paper.authors).unwrap_or_default();
    let mut input = PaperInput {
        title: paper.title.clone(),
        authors: current_authors.clone(),
        year: paper.year,
        journal: paper.journal.clone(),
        doi: paper.doi.clone(),
        url: paper.url.clone(),
        abstract_text: paper.abstract_text.clone(),
        keywords: serde_json::from_str(&paper.keywords).unwrap_or_default(),
        item_type: paper.item_type.clone(),
        volume: paper.volume.clone(),
        issue: paper.issue.clone(),
        pages: paper.pages.clone(),
        conference_name: paper.conference_name.clone(),
        publisher: paper.publisher.clone(),
        place: paper.place.clone(),
        editor: serde_json::from_str(&paper.editor).unwrap_or_default(),
        series: paper.series.clone(),
        edition: paper.edition.clone(),
        isbn: paper.isbn.clone(),
        issn: paper.issn.clone(),
        language: paper.language.clone(),
        num_pages: paper.num_pages,
        archive_location: paper.archive_location.clone(),
        call_number: paper.call_number.clone(),
        rights: paper.rights.clone(),
    };
    let mut fields = Vec::new();

    if paper.title.trim().is_empty() {
        if let Some(title) = work.title.as_ref().filter(|title| !title.trim().is_empty()) {
            input.title = title.clone();
            fields.push("title".to_string());
        }
    }
    if current_authors
        .iter()
        .all(|author| author.trim().is_empty())
    {
        let authors: Vec<String> = work
            .authors
            .clone()
            .unwrap_or_default()
            .into_iter()
            .filter(|author| !author.trim().is_empty())
            .collect();
        if !authors.is_empty() {
            input.authors = authors;
            fields.push("authors".to_string());
        }
    }
    if paper.year.is_none() {
        if let Some(year) = work.year {
            input.year = Some(year);
            fields.push("year".to_string());
        }
    }

    fill_metadata_field(
        &paper.journal,
        &work.journal,
        &mut input.journal,
        "journal",
        &mut fields,
    );
    fill_metadata_field(&paper.doi, &work.doi, &mut input.doi, "doi", &mut fields);
    fill_metadata_field(&paper.url, &work.url, &mut input.url, "url", &mut fields);
    fill_metadata_field(
        &paper.abstract_text,
        &work.abstract_text,
        &mut input.abstract_text,
        "abstract_text",
        &mut fields,
    );
    fill_metadata_field(
        &paper.volume,
        &work.volume,
        &mut input.volume,
        "volume",
        &mut fields,
    );
    fill_metadata_field(
        &paper.issue,
        &work.issue,
        &mut input.issue,
        "issue",
        &mut fields,
    );
    fill_metadata_field(
        &paper.pages,
        &work.pages,
        &mut input.pages,
        "pages",
        &mut fields,
    );
    fill_metadata_field(
        &paper.publisher,
        &work.publisher,
        &mut input.publisher,
        "publisher",
        &mut fields,
    );
    fill_metadata_field(
        &paper.issn,
        &work.issn,
        &mut input.issn,
        "issn",
        &mut fields,
    );

    let result = MetadataEnrichmentResult {
        updated: !fields.is_empty(),
        fields,
    };
    (input, result)
}

/// Resolve a DOI (paper field → PDF Info/XMP/text), query CrossRef, and fill
/// blank metadata fields. A DOI lookup with no result falls back to title
/// search; request and parsing failures are returned to the caller.
#[instrument(skip(db))]
pub async fn enrich_paper_metadata(
    db: &SqlitePool,
    app_data_dir: &Path,
    paper_id: &str,
) -> std::result::Result<MetadataEnrichmentResult, String> {
    let paper = get_paper(db, paper_id).await?;
    let proxy = crate::core::settings_service::get_setting(db, "llm.proxy")
        .await
        .ok()
        .flatten();
    let doi = paper
        .doi
        .clone()
        .filter(|doi| !doi.trim().is_empty())
        .or_else(|| {
            paper.file_path.as_deref().and_then(|path| {
                crate::pdf::parser::extract_doi(&file_store::resolve_blob_path(app_data_dir, path))
            })
        });

    let work = if let Some(doi) = &doi {
        match crate::ai::scraping::metadata::fetch_by_doi(doi, proxy.as_deref()).await? {
            Some(work) => Some(work),
            None => find_work_by_title(&paper.title, proxy.as_deref()).await?,
        }
    } else {
        find_work_by_title(&paper.title, proxy.as_deref()).await?
    };

    let Some(work) = work else {
        return Ok(MetadataEnrichmentResult::default());
    };

    let latest_paper = get_paper(db, paper_id).await?;
    let (input, result) = merge_metadata_enrichment(&latest_paper, &work);
    if result.updated {
        update_paper(db, paper_id, input).await?;
    }
    Ok(result)
}

/// Loose title similarity: share ≥50% of significant tokens.
fn title_similar(a: &str, b: &str) -> bool {
    let norm = |s: &str| -> Vec<String> {
        s.to_lowercase()
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| w.len() > 2)
            .map(|w| w.to_string())
            .collect()
    };
    let ta = norm(a);
    let tb = norm(b);
    if ta.is_empty() || tb.is_empty() {
        return false;
    }
    let overlap = ta.iter().filter(|w| tb.contains(w)).count();
    overlap as f32 / ta.len().max(tb.len()) as f32 >= 0.5
}

/// List papers with optional search, filtering, sorting, and pagination.
#[instrument(skip(db))]
pub async fn list_papers(db: &SqlitePool, params: ListPapersParams) -> Result<Vec<Paper>> {
    let mut sql = String::from(
        "SELECT id, title, authors, year, journal, doi, url, abstract, keywords, \
         citation_key, bibtex, file_path, file_size, page_count, language, \
         item_type, volume, issue, pages, conference_name, publisher, place, editor, \
         series, edition, isbn, issn, num_pages, archive_location, call_number, rights, \
         deleted_at, is_favorite, read_status, last_read_at, created_at, updated_at, imported_at FROM papers WHERE 1=1",
    );

    let mut bind_values: Vec<String> = Vec::new();

    // Trash filter: normal lists exclude soft-deleted papers; the trash view
    // (include_deleted=true) shows only them.
    if params.include_deleted.unwrap_or(false) {
        sql.push_str(" AND deleted_at IS NOT NULL");
    } else {
        sql.push_str(" AND deleted_at IS NULL");
    }

    // Favorite / read-status filters.
    if params.is_favorite.unwrap_or(false) {
        sql.push_str(" AND is_favorite = 1");
    }
    if let Some(_status) = params.read_status.as_deref().filter(|s| !s.is_empty()) {
        sql.push_str(" AND read_status = ?");
    }
    // "Recently read" filter: only papers actually opened. Independent of
    // sort_by so sorting by last_read_at alone doesn't hide unread papers.
    if params.has_been_read.unwrap_or(false) {
        sql.push_str(" AND last_read_at IS NOT NULL");
    }

    // Year range filter (inclusive).
    if let Some(_y) = params.year_from {
        sql.push_str(" AND year >= ?");
    }
    if let Some(_y) = params.year_to {
        sql.push_str(" AND year <= ?");
    }

    // Journal filter (case-insensitive substring).
    if let Some(_j) = params.journal.as_deref().filter(|j| !j.is_empty()) {
        sql.push_str(" AND journal LIKE ?");
    }

    // Related-to filter: papers linked to the given paper id.
    if let Some(_id) = params.related_to.as_deref().filter(|i| !i.is_empty()) {
        sql.push_str(
            " AND id IN (SELECT paper_id FROM related_papers WHERE related_id = ?              UNION SELECT related_id FROM related_papers WHERE paper_id = ?)",
        );
    }

    // Search filter: metadata (title/authors) + PDF full text (chunks_fts).
    // chunks_fts uses the trigram tokenizer (CJK-friendly); terms shorter
    // than 3 chars are skipped, and a query with no qualifying terms must not
    // build an empty MATCH expression (FTS5 syntax error).
    let search_pattern: Option<String> = params
        .search
        .as_ref()
        .filter(|s| !s.is_empty())
        .map(|s| format!("%{}%", s));
    let fts_query = params
        .search
        .as_ref()
        .map(|s| {
            crate::core::fts::tokenize(s)
                .into_iter()
                .filter(|w| w.chars().count() >= 3)
                .map(|w| format!("\"{w}\"*"))
                .collect::<Vec<_>>()
                .join(" OR ")
        })
        .filter(|q| !q.is_empty());
    if search_pattern.is_some() {
        sql.push_str(" AND (title LIKE ? OR authors LIKE ?");
        if fts_query.is_some() {
            sql.push_str(
                " OR id IN (SELECT DISTINCT c.paper_id FROM chunks_fts fts \
                 JOIN chunks c ON fts.rowid = c.rowid \
                 WHERE chunks_fts MATCH ? LIMIT 300)",
            );
        }
        sql.push_str(")");
    }

    // Collection filter
    let collection_id_filter: Option<String> = params.collection_id.clone();
    if collection_id_filter.is_some() {
        sql.push_str(
            " AND id IN (SELECT paper_id FROM paper_collections WHERE collection_id = ?)",
        );
    }

    // Tag filter (multiple tags, AND/OR logic)
    let tag_ids: Vec<String> = params.tag_ids.clone().unwrap_or_default();
    let tag_logic = params.tag_logic.as_deref().unwrap_or("or");
    if !tag_ids.is_empty() {
        let placeholders = vec!["?"; tag_ids.len()].join(", ");
        if tag_logic.eq_ignore_ascii_case("and") {
            // Papers that have ALL selected tags.
            sql.push_str(&format!(
                " AND id IN (SELECT paper_id FROM paper_tags WHERE tag_id IN ({placeholders}) \
                 GROUP BY paper_id HAVING COUNT(DISTINCT tag_id) = {})",
                tag_ids.len()
            ));
        } else {
            // Papers that have ANY selected tag.
            sql.push_str(&format!(
                " AND id IN (SELECT paper_id FROM paper_tags WHERE tag_id IN ({placeholders}))"
            ));
        }
    }

    // Valid sort fields. Sorting by last_read_at keeps unread papers (NULLs
    // last) — hiding them is the has_been_read filter's job, done above.
    let sort_by = match params.sort_by.as_deref() {
        Some("title") => "title",
        Some("year") => "year",
        Some("last_read_at") => "last_read_at",
        Some("updated_at") => "updated_at",
        Some("imported_at") => "imported_at",
        _ => "imported_at",
    };
    let sort_order = match params.sort_order.as_deref() {
        Some("asc") => "ASC",
        _ => "DESC",
    };

    if sort_by == "last_read_at" {
        sql.push_str(&format!(" ORDER BY {} {} NULLS LAST", sort_by, sort_order));
    } else {
        sql.push_str(&format!(" ORDER BY {} {}", sort_by, sort_order));
    }

    if let Some(limit) = params.limit {
        sql.push_str(&format!(" LIMIT {}", limit));
    }
    if let Some(offset) = params.offset {
        sql.push_str(&format!(" OFFSET {}", offset));
    }

    // Bind values in the same order as placeholders appear in the SQL string:
    // read_status → year → journal → related → search (title/authors/fts) →
    // collection → tags. (The SQL clauses above are appended in that order;
    // a mismatch silently binds values to the wrong placeholder.)
    if let Some(status) = params.read_status.as_deref().filter(|s| !s.is_empty()) {
        bind_values.push(status.to_string());
    }
    if let Some(y) = params.year_from {
        bind_values.push(y.to_string());
    }
    if let Some(y) = params.year_to {
        bind_values.push(y.to_string());
    }
    if let Some(j) = params.journal.as_deref().filter(|j| !j.is_empty()) {
        bind_values.push(format!("%{}%", j));
    }
    if let Some(id) = params.related_to.as_deref().filter(|i| !i.is_empty()) {
        bind_values.push(id.to_string());
        bind_values.push(id.to_string());
    }
    if let Some(ref pattern) = search_pattern {
        bind_values.push(pattern.clone());
        bind_values.push(pattern.clone());
    }
    if let Some(ref fts) = fts_query {
        bind_values.push(fts.clone());
    }
    if let Some(ref coll_id) = collection_id_filter {
        bind_values.push(coll_id.clone());
    }
    for tid in &tag_ids {
        bind_values.push(tid.clone());
    }

    let mut q = sqlx::query_as::<_, Paper>(&sql);
    for v in &bind_values {
        q = q.bind(v);
    }

    let papers = q.fetch_all(db).await?;
    Ok(papers)
}

/// Get a single paper by ID.
#[instrument(skip(db))]
pub async fn get_paper(db: &SqlitePool, id: &str) -> Result<Paper> {
    let paper = sqlx::query_as::<_, Paper>(
        "SELECT id, title, authors, year, journal, doi, url, abstract, keywords, \
         citation_key, bibtex, file_path, file_size, page_count, language, \
         item_type, volume, issue, pages, conference_name, publisher, place, editor, \
         series, edition, isbn, issn, num_pages, archive_location, call_number, rights, \
         deleted_at, is_favorite, read_status, last_read_at, created_at, updated_at, imported_at FROM papers WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(db)
    .await?
    .ok_or_else(|| SikuError::NotFound(format!("paper {} not found", id)))?;

    Ok(paper)
}

/// Update paper metadata. Only overwrites fields present in the input.
#[instrument(skip(db))]
pub async fn update_paper(db: &SqlitePool, id: &str, input: PaperInput) -> Result<Paper> {
    // Verify paper exists
    get_paper(db, id).await?;

    let now = now_iso();
    let authors_json = serde_json::to_string(&input.authors).unwrap_or_else(|_| "[]".to_string());
    let keywords_json =
        serde_json::to_string(&input.keywords).unwrap_or_else(|_| "[]".to_string());
    let editor_json = serde_json::to_string(&input.editor).unwrap_or_else(|_| "[]".to_string());

    let paper: Paper = sqlx::query_as(
        r#"UPDATE papers SET
            title = ?, authors = ?, year = ?, journal = ?, doi = ?, url = ?,
            abstract = ?, keywords = ?, item_type = ?, volume = ?, issue = ?, pages = ?,
            conference_name = ?, publisher = ?, place = ?, editor = ?, series = ?, edition = ?,
            isbn = ?, issn = ?, language = ?, num_pages = ?, archive_location = ?,
            call_number = ?, rights = ?, updated_at = ?
        WHERE id = ?
        RETURNING id, title, authors, year, journal, doi, url, abstract, keywords,
            citation_key, bibtex, file_path, file_size, page_count, language,
            item_type, volume, issue, pages, conference_name, publisher, place, editor,
            series, edition, isbn, issn, num_pages, archive_location, call_number, rights,
            deleted_at, is_favorite, read_status, last_read_at, created_at, updated_at, imported_at"#,
    )
    .bind(&input.title)
    .bind(&authors_json)
    .bind(input.year)
    .bind(&input.journal)
    .bind(&input.doi)
    .bind(&input.url)
    .bind(&input.abstract_text)
    .bind(&keywords_json)
    .bind(&input.item_type)
    .bind(&input.volume)
    .bind(&input.issue)
    .bind(&input.pages)
    .bind(&input.conference_name)
    .bind(&input.publisher)
    .bind(&input.place)
    .bind(&editor_json)
    .bind(&input.series)
    .bind(&input.edition)
    .bind(&input.isbn)
    .bind(&input.issn)
    .bind(&input.language)
    .bind(input.num_pages)
    .bind(&input.archive_location)
    .bind(&input.call_number)
    .bind(&input.rights)
    .bind(&now)
    .bind(id)
    .fetch_one(db)
    .await?;

    info!(paper_id = %id, "paper updated");
    Ok(paper)
}

/// Move a paper to the trash (soft delete): set `deleted_at`, keep all rows
/// and files so it can be restored. Use [`purge_paper`] to permanently remove
/// the row and its unreferenced files.
#[instrument(skip(db, _app_data_dir))]
pub async fn delete_paper(db: &SqlitePool, _app_data_dir: &Path, id: &str) -> Result<()> {
    let n = sqlx::query("UPDATE papers SET deleted_at = ? WHERE id = ? AND deleted_at IS NULL")
        .bind(now_iso())
        .bind(id)
        .execute(db)
        .await?;
    if n.rows_affected() == 0 {
        return Err(SikuError::NotFound(format!("paper {id} not found")));
    }
    info!(paper_id = %id, "paper moved to trash");
    Ok(())
}

/// Restore a trashed paper (clear `deleted_at`).
#[instrument(skip(db))]
pub async fn restore_paper(db: &SqlitePool, id: &str) -> Result<()> {
    let n = sqlx::query("UPDATE papers SET deleted_at = NULL WHERE id = ?")
        .bind(id)
        .execute(db)
        .await?;
    if n.rows_affected() == 0 {
        return Err(SikuError::NotFound(format!("paper {id} not found")));
    }
    info!(paper_id = %id, "paper restored from trash");
    Ok(())
}

/// Permanently delete a paper and remove its managed files (cascades to
/// attachments, annotations, chunks; blob removed only when unreferenced).
#[instrument(skip(db, app_data_dir))]
pub async fn purge_paper(db: &SqlitePool, app_data_dir: &Path, id: &str) -> Result<()> {
    // Verify paper exists and capture its file path before deletion.
    let paper = get_paper(db, id).await?;

    // Clean up linked knowledge items
    let _ = crate::core::knowledge::remove_by_source(db, "paper", id).await;

    // Break import records to avoid foreign-key constraint errors while keeping import history.
    sqlx::query("UPDATE imports SET paper_id = NULL WHERE paper_id = ?")
        .bind(id)
        .execute(db)
        .await?;

    // Junction/org tables have no FK cascades (CR-SQLite forbids checked FKs
    // on CRRs) — delete children explicitly so the deletions are tracked as
    // CRDT changes and propagate to other devices. This also removes
    // annotations and attachments, which never had a cascade and were
    // previously orphaned.
    //
    // Capture attachment blob paths BEFORE deleting the rows: the blob
    // cleanup below only knew about `paper.file_path` (the main PDF), so
    // non-main attachment blobs were never removed from disk.
    let attachment_blob_paths: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT file_path FROM attachments WHERE paper_id = ? AND file_path != ''",
    )
    .bind(id)
    .fetch_all(db)
    .await?;
    sqlx::query("DELETE FROM paper_tags WHERE paper_id = ?")
        .bind(id)
        .execute(db)
        .await?;
    sqlx::query("DELETE FROM paper_collections WHERE paper_id = ?")
        .bind(id)
        .execute(db)
        .await?;
    sqlx::query("DELETE FROM related_papers WHERE paper_id = ? OR related_id = ?")
        .bind(id)
        .bind(id)
        .execute(db)
        .await?;
    sqlx::query("DELETE FROM annotations WHERE paper_id = ?")
        .bind(id)
        .execute(db)
        .await?;
    sqlx::query("DELETE FROM attachments WHERE paper_id = ?")
        .bind(id)
        .execute(db)
        .await?;
    // Device-local derived rows (no FK, no sync): paper_paragraphs is a lazy
    // cache that may be left to be replaced on re-index, but figure rows are
    // written eagerly at index time — purge them with the paper.
    sqlx::query("DELETE FROM paper_figures WHERE paper_id = ?")
        .bind(id)
        .execute(db)
        .await?;

    // Delete from database (cascades to chunks, creators, etc.)
    sqlx::query("DELETE FROM papers WHERE id = ?")
        .bind(id)
        .execute(db)
        .await?;

    // Try to clean up blobs (main PDF + attachment files) once no other paper
    // or attachment references them. Missing files only warn — same as before.
    let mut blob_paths = attachment_blob_paths;
    if let Some(rel_path) = paper.file_path.as_deref() {
        if !blob_paths.iter().any(|p| p == rel_path) {
            blob_paths.push(rel_path.to_string());
        }
    }
    for rel_path in blob_paths {
        let blob_path = file_store::resolve_blob_path(app_data_dir, &rel_path);
        if !blob_path.exists() {
            continue;
        }
        let count_papers: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM papers WHERE file_path = ? AND id != ?",
        )
        .bind(&rel_path)
        .bind(id)
        .fetch_one(db)
        .await
        .unwrap_or(0);
        let count_attachments: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM attachments WHERE file_path = ?",
        )
        .bind(&rel_path)
        .fetch_one(db)
        .await
        .unwrap_or(0);
        if count_papers == 0 && count_attachments == 0 {
            if let Err(e) = std::fs::remove_file(&blob_path) {
                warn!(
                    paper_id = %id,
                    path = %blob_path.display(),
                    error = %e,
                    "failed to remove unreferenced blob"
                );
            }
        }
    }

    info!(paper_id = %id, "paper permanently deleted");
    Ok(())
}

// ── Duplicate detection & merge ────────────────────────────────────────────

/// Normalize a title for duplicate comparison: keep only alphanumeric chars,
/// lowercase (CJK-safe). Makes "Attention Is All You Need." and
/// "attention is all you need" compare equal.
fn normalize_title_for_dedup(title: &str) -> String {
    title
        .chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(|c| c.to_lowercase())
        .collect()
}

/// A paper likely identical to the one being checked, plus why it matched.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DuplicateCandidate {
    pub id: String,
    pub title: String,
    pub year: Option<i32>,
    pub journal: Option<String>,
    pub doi: Option<String>,
    /// "doi" (exact match) or "title" (normalized equality).
    pub match_reason: String,
}

const PAPER_COLS: &str = "id, title, authors, year, journal, doi, url, abstract, keywords, \
     citation_key, bibtex, file_path, file_size, page_count, language, \
     item_type, volume, issue, pages, conference_name, publisher, place, editor, \
     series, edition, isbn, issn, num_pages, archive_location, call_number, rights, \
     deleted_at, is_favorite, read_status, last_read_at, created_at, updated_at, imported_at";

/// Find papers that are likely duplicates of `title`/`doi`, excluding
/// `exclude_id`. Exact (case/whitespace-insensitive) DOI match wins; when
/// there is no DOI match, normalized-title equality is used.
#[instrument(skip(db))]
pub async fn find_duplicate_papers(
    db: &SqlitePool,
    title: &str,
    doi: Option<&str>,
    exclude_id: &str,
) -> Result<Vec<DuplicateCandidate>> {
    let mut out = Vec::new();

    if let Some(doi) = doi.map(str::trim).filter(|d| !d.is_empty()) {
        let rows = sqlx::query_as::<_, Paper>(&format!(
            "SELECT {PAPER_COLS} FROM papers WHERE TRIM(LOWER(doi)) = LOWER(?) AND id != ?"
        ))
        .bind(doi)
        .bind(exclude_id)
        .fetch_all(db)
        .await
        ?;
        for p in rows {
            out.push(DuplicateCandidate {
                id: p.id,
                title: p.title,
                year: p.year,
                journal: p.journal,
                doi: p.doi,
                match_reason: "doi".into(),
            });
        }
        if !out.is_empty() {
            return Ok(out);
        }
    }

    let norm = normalize_title_for_dedup(title);
    if !norm.is_empty() {
        let all = sqlx::query_as::<_, Paper>(&format!(
            "SELECT {PAPER_COLS} FROM papers WHERE id != ?"
        ))
        .bind(exclude_id)
        .fetch_all(db)
        .await
        ?;
        for p in all {
            let pn = normalize_title_for_dedup(&p.title);
            if !pn.is_empty() && pn == norm {
                out.push(DuplicateCandidate {
                    id: p.id,
                    title: p.title,
                    year: p.year,
                    journal: p.journal,
                    doi: p.doi,
                    match_reason: "title".into(),
                });
            }
        }
    }
    Ok(out)
}

/// Merge `remove_id` into `keep_id`: fill empty metadata fields in `keep`
/// from `remove`, transfer all children (attachments, notes, annotations,
/// chunks, imports, tags, collections), then delete the removed paper.
/// Blob-aware: a PDF now shared with `keep` survives because `delete_paper`
/// only removes a blob when nothing references it anymore.
#[instrument(skip(db, app_data_dir))]
pub async fn merge_papers(
    db: &SqlitePool,
    app_data_dir: &Path,
    keep_id: &str,
    remove_id: &str,
) -> Result<()> {
    if keep_id == remove_id {
        return Ok(());
    }
    let keep = get_paper(db, keep_id).await?;
    let remove = get_paper(db, remove_id).await?;

    // Pick a non-empty field from `keep`, falling back to `remove`.
    fn pick<'a>(a: &'a Option<String>, b: &'a Option<String>) -> Option<&'a str> {
        a.as_deref()
            .filter(|s| !s.is_empty())
            .or_else(|| b.as_deref().filter(|s| !s.is_empty()))
    }

    let title = if keep.title.trim().is_empty() { &remove.title } else { &keep.title };
    let authors = if keep.authors.trim().is_empty() || keep.authors == "[]" {
        &remove.authors
    } else {
        &keep.authors
    };
    let editor = if keep.editor.trim().is_empty() || keep.editor == "[]" {
        &remove.editor
    } else {
        &keep.editor
    };
    let keywords = if keep.keywords.trim().is_empty() || keep.keywords == "[]" {
        &remove.keywords
    } else {
        &keep.keywords
    };

    sqlx::query(
        "UPDATE papers SET title=?, authors=?, year=?, journal=?, doi=?, url=?, abstract=?, \
         keywords=?, citation_key=?, bibtex=?, file_path=?, file_size=?, page_count=?, language=?, \
         item_type=?, volume=?, issue=?, pages=?, conference_name=?, publisher=?, place=?, editor=?, \
         series=?, edition=?, isbn=?, issn=?, num_pages=?, archive_location=?, call_number=?, rights=?, \
         updated_at=? WHERE id=?",
    )
    .bind(title)
    .bind(authors)
    .bind(keep.year.or(remove.year))
    .bind(pick(&keep.journal, &remove.journal))
    .bind(pick(&keep.doi, &remove.doi))
    .bind(pick(&keep.url, &remove.url))
    .bind(pick(&keep.abstract_text, &remove.abstract_text))
    .bind(keywords)
    .bind(pick(&keep.citation_key, &remove.citation_key))
    .bind(pick(&keep.bibtex, &remove.bibtex))
    .bind(pick(&keep.file_path, &remove.file_path))
    .bind(keep.file_size.or(remove.file_size))
    .bind(keep.page_count.or(remove.page_count))
    .bind(pick(&keep.language, &remove.language))
    .bind(pick(&keep.item_type, &remove.item_type))
    .bind(pick(&keep.volume, &remove.volume))
    .bind(pick(&keep.issue, &remove.issue))
    .bind(pick(&keep.pages, &remove.pages))
    .bind(pick(&keep.conference_name, &remove.conference_name))
    .bind(pick(&keep.publisher, &remove.publisher))
    .bind(pick(&keep.place, &remove.place))
    .bind(editor)
    .bind(pick(&keep.series, &remove.series))
    .bind(pick(&keep.edition, &remove.edition))
    .bind(pick(&keep.isbn, &remove.isbn))
    .bind(pick(&keep.issn, &remove.issn))
    .bind(keep.num_pages.or(remove.num_pages))
    .bind(pick(&keep.archive_location, &remove.archive_location))
    .bind(pick(&keep.call_number, &remove.call_number))
    .bind(pick(&keep.rights, &remove.rights))
    .bind(now_iso())
    .bind(keep_id)
    .execute(db)
    .await
    ?;

    // Transfer children inside one transaction.
    let mut tx = db.begin().await?;
    for table in ["attachments", "notes", "annotations", "chunks", "imports"] {
        let sql = format!("UPDATE {table} SET paper_id = ? WHERE paper_id = ?");
        sqlx::query(&sql)
            .bind(keep_id)
            .bind(remove_id)
            .execute(&mut *tx)
            .await
            ?;
    }
    sqlx::query(
        "INSERT OR IGNORE INTO paper_tags (paper_id, tag_id) \
         SELECT ?, tag_id FROM paper_tags WHERE paper_id = ?",
    )
    .bind(keep_id)
    .bind(remove_id)
    .execute(&mut *tx)
    .await
    ?;
    sqlx::query(
        "INSERT OR IGNORE INTO paper_collections (paper_id, collection_id) \
         SELECT ?, collection_id FROM paper_collections WHERE paper_id = ?",
    )
    .bind(keep_id)
    .bind(remove_id)
    .execute(&mut *tx)
    .await
    ?;
    tx.commit().await?;

    // Children were transferred above, so the removed paper is purged
    // permanently (not moved to trash) — nothing of it remains to restore.
    purge_paper(db, app_data_dir, remove_id).await?;
    info!(keep = %keep_id, removed = %remove_id, "papers merged");
    Ok(())
}

// ── Read status & favorites ────────────────────────────────────────────────

/// Set the favorite flag (1/0).
pub async fn set_paper_favorite(db: &SqlitePool, id: &str, favorite: bool) -> Result<()> {
    let n = sqlx::query("UPDATE papers SET is_favorite = ? WHERE id = ?")
        .bind(if favorite { 1 } else { 0 })
        .bind(id)
        .execute(db)
        .await?;
    if n.rows_affected() == 0 {
        return Err(SikuError::NotFound(format!("paper {id} not found")));
    }
    Ok(())
}

/// Set the read status: "unread" | "read" | "in_progress".
pub async fn set_paper_read_status(db: &SqlitePool, id: &str, status: &str) -> Result<()> {
    let n = sqlx::query("UPDATE papers SET read_status = ? WHERE id = ?")
        .bind(status)
        .bind(id)
        .execute(db)
        .await?;
    if n.rows_affected() == 0 {
        return Err(SikuError::NotFound(format!("paper {id} not found")));
    }
    Ok(())
}

/// Record that a paper was opened in the reader. Updates last_read_at and
/// promotes read_status from "unread" to "in_progress" without overwriting
/// an explicit "read" mark.
pub async fn record_paper_read(db: &SqlitePool, id: &str) -> Result<()> {
    let now = now_iso();
    let n = sqlx::query(
        "UPDATE papers SET last_read_at = ?, read_status = CASE \
         WHEN read_status = 'unread' THEN 'in_progress' ELSE read_status END \
         WHERE id = ?",
    )
    .bind(&now)
    .bind(id)
    .execute(db)
    .await?;
    if n.rows_affected() == 0 {
        return Err(SikuError::NotFound(format!("paper {id} not found")));
    }
    Ok(())
}

// ── Related papers ─────────────────────────────────────────────────────────

/// Link two papers (bidirectional; stored once, queried either direction).
pub async fn add_related_paper(
    db: &SqlitePool,
    paper_id: &str,
    related_id: &str,
) -> Result<()> {
    if paper_id == related_id {
        return Ok(());
    }
    sqlx::query(
        "INSERT OR IGNORE INTO related_papers (paper_id, related_id, created_at) VALUES (?, ?, ?)",
    )
    .bind(paper_id)
    .bind(related_id)
    .bind(now_iso())
    .execute(db)
    .await?;
    Ok(())
}

/// Remove the link between two papers (either direction).
pub async fn remove_related_paper(
    db: &SqlitePool,
    paper_id: &str,
    related_id: &str,
) -> Result<()> {
    sqlx::query(
        "DELETE FROM related_papers WHERE (paper_id = ? AND related_id = ?)          OR (paper_id = ? AND related_id = ?)",
    )
    .bind(paper_id)
    .bind(related_id)
    .bind(related_id)
    .bind(paper_id)
    .execute(db)
    .await?;
    Ok(())
}

/// List papers related to `paper_id` (either direction), ordered by recency.
pub async fn list_related_papers(db: &SqlitePool, paper_id: &str) -> Result<Vec<Paper>> {
    let rows = sqlx::query_as::<_, Paper>(&format!(
        "SELECT {PAPER_COLS} FROM papers WHERE id IN (         SELECT related_id FROM related_papers WHERE paper_id = ?          UNION SELECT paper_id FROM related_papers WHERE related_id = ?)          AND deleted_at IS NULL ORDER BY updated_at DESC"
    ))
    .bind(paper_id)
    .bind(paper_id)
    .fetch_all(db)
    .await?;
    Ok(rows)
}

// ── Saved searches (device-local) ──────────────────────────────────────────

/// List saved searches, newest first.
pub async fn list_saved_searches(db: &SqlitePool) -> Result<Vec<crate::core::models::SavedSearch>> {
    Ok(sqlx::query_as::<_, crate::core::models::SavedSearch>(
        "SELECT id, name, params_json, created_at FROM saved_searches ORDER BY created_at DESC",
    )
    .fetch_all(db)
    .await?)
}

/// Save the current search params under a name.
pub async fn create_saved_search(
    db: &SqlitePool,
    name: &str,
    params_json: &str,
) -> Result<crate::core::models::SavedSearch> {
    let id = Uuid::new_v4().to_string();
    sqlx::query(
        "INSERT INTO saved_searches (id, name, params_json, created_at) VALUES (?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(name)
    .bind(params_json)
    .bind(now_iso())
    .execute(db)
    .await?;
    Ok(crate::core::models::SavedSearch {
        id,
        name: name.to_string(),
        params_json: params_json.to_string(),
        created_at: now_iso(),
    })
}

/// Delete a saved search.
pub async fn delete_saved_search(db: &SqlitePool, id: &str) -> Result<()> {
    sqlx::query("DELETE FROM saved_searches WHERE id = ?")
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

// ── Structured creators ────────────────────────────────────────────────────

/// A structured creator (role + name), stored in the device-local `creators`
/// table. The legacy `authors`/`editor` JSON columns remain the sync
/// transport: every write here also regenerates them.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Creator {
    pub role: String,
    pub last_name: String,
    pub first_name: String,
    pub name: String,
}

/// Insert creators rows for one paper from its authors/editor JSON columns.
/// Caller owns the transaction and any prior cleanup of existing rows.
async fn insert_creators_from_json(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    paper_id: &str,
    authors_json: &str,
    editor_json: &str,
) -> Result<()> {
    let authors: Vec<String> = serde_json::from_str(authors_json).unwrap_or_default();
    let editors: Vec<String> = serde_json::from_str(editor_json).unwrap_or_default();
    let mut sort = 0i64;
    for name in authors.iter().chain(editors.iter()) {
        let role = if sort < authors.len() as i64 { "author" } else { "editor" };
        sqlx::query(
            "INSERT INTO creators (id, paper_id, role, last_name, first_name, name, sort_order) \
             VALUES (?, ?, ?, '', '', ?, ?)",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(paper_id)
        .bind(role)
        .bind(name)
        .bind(sort)
        .execute(&mut **tx)
        .await?;
        sort += 1;
    }
    Ok(())
}

/// Backfill `creators` rows from the legacy authors/editor JSON columns.
/// Names are kept whole (no last/first splitting) — parsing is deferred until
/// the structured editor actually edits them.
pub async fn backfill_creators(db: &SqlitePool) -> Result<()> {
    let papers = sqlx::query_as::<_, (String, String, String)>(
        "SELECT id, authors, editor FROM papers",
    )
    .fetch_all(db)
    .await?;
    let total = papers.len();
    let mut tx = db.begin().await?;
    for (id, authors_json, editor_json) in papers {
        insert_creators_from_json(&mut tx, &id, &authors_json, &editor_json).await?;
    }
    tx.commit().await?;
    info!("backfilled creators for {} papers", total);
    Ok(())
}

/// Rebuild `creators` rows for specific papers from the legacy authors/editor
/// JSON columns. `creators` is a device-local overlay that is NOT synced
/// itself; call this after sync applies papers rows so the overlay matches
/// the synced source of truth. `delete_ids` removes rows whose paper was
/// deleted by the changeset (FK cascades don't fire while FK enforcement is
/// disabled during apply).
pub async fn rebuild_creators_for_papers(
    db: &SqlitePool,
    upsert_ids: &[String],
    delete_ids: &[String],
) -> Result<()> {
    let mut tx = db.begin().await?;
    for id in delete_ids {
        sqlx::query("DELETE FROM creators WHERE paper_id = ?")
            .bind(id)
            .execute(&mut *tx)
            .await?;
    }
    for id in upsert_ids {
        let row: Option<(String, String)> =
            sqlx::query_as("SELECT authors, editor FROM papers WHERE id = ?")
                .bind(id)
                .fetch_optional(&mut *tx)
                .await?;
        let Some((authors_json, editor_json)) = row else {
            continue;
        };
        sqlx::query("DELETE FROM creators WHERE paper_id = ?")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        insert_creators_from_json(&mut tx, id, &authors_json, &editor_json).await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Fill `creators` for papers that have no rows yet (fresh arrivals from a
/// full snapshot). Existing rows are left untouched.
pub async fn rebuild_creators_where_missing(db: &SqlitePool) -> Result<()> {
    let papers = sqlx::query_as::<_, (String, String, String)>(
        "SELECT id, authors, editor FROM papers \
         WHERE id NOT IN (SELECT DISTINCT paper_id FROM creators)",
    )
    .fetch_all(db)
    .await?;
    if papers.is_empty() {
        return Ok(());
    }
    let total = papers.len();
    let mut tx = db.begin().await?;
    for (id, authors_json, editor_json) in papers {
        insert_creators_from_json(&mut tx, &id, &authors_json, &editor_json).await?;
    }
    tx.commit().await?;
    info!("rebuilt creators for {} synced papers", total);
    Ok(())
}

/// Get structured creators for a paper. Falls back to the legacy
/// authors/editor columns when no structured rows exist yet.
pub async fn get_creators(db: &SqlitePool, paper_id: &str) -> Result<Vec<Creator>> {
    let rows = sqlx::query_as::<_, (String, String, String, String, i64)>(
        "SELECT role, last_name, first_name, name, sort_order FROM creators \
         WHERE paper_id = ? ORDER BY sort_order",
    )
    .bind(paper_id)
    .fetch_all(db)
    .await?;
    if !rows.is_empty() {
        return Ok(rows
            .into_iter()
            .map(|(role, last_name, first_name, name, _)| Creator {
                role,
                last_name,
                first_name,
                name,
            })
            .collect());
    }
    // Fallback: derive from the legacy columns.
    let paper = get_paper(db, paper_id).await?;
    let mut out = Vec::new();
    for name in crate::core::citation_export::parse_authors(&paper.authors) {
        out.push(Creator { role: "author".into(), last_name: String::new(), first_name: String::new(), name });
    }
    for name in crate::core::citation_export::parse_authors(&paper.editor) {
        out.push(Creator { role: "editor".into(), last_name: String::new(), first_name: String::new(), name });
    }
    Ok(out)
}

/// Replace the structured creators of a paper and regenerate the legacy
/// authors/editor columns (the sync transport) from them.
pub async fn set_creators(
    db: &SqlitePool,
    paper_id: &str,
    creators: &[Creator],
) -> Result<()> {
    fn display_name(c: &Creator) -> String {
        if !c.name.is_empty() {
            return c.name.clone();
        }
        [c.first_name.as_str(), c.last_name.as_str()]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
    }
    let authors: Vec<String> = creators
        .iter()
        .filter(|c| c.role == "author")
        .map(display_name)
        .filter(|n| !n.is_empty())
        .collect();
    let editors: Vec<String> = creators
        .iter()
        .filter(|c| c.role == "editor")
        .map(display_name)
        .filter(|n| !n.is_empty())
        .collect();
    let authors_json = serde_json::to_string(&authors).unwrap_or_else(|_| "[]".to_string());
    let editors_json = serde_json::to_string(&editors).unwrap_or_else(|_| "[]".to_string());

    let mut tx = db.begin().await?;
    sqlx::query("DELETE FROM creators WHERE paper_id = ?")
        .bind(paper_id)
        .execute(&mut *tx)
        .await?;
    for (i, c) in creators.iter().enumerate() {
        sqlx::query(
            "INSERT INTO creators (id, paper_id, role, last_name, first_name, name, sort_order) \
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(paper_id)
        .bind(&c.role)
        .bind(&c.last_name)
        .bind(&c.first_name)
        .bind(&c.name)
        .bind(i as i64)
        .execute(&mut *tx)
        .await?;
    }
    sqlx::query("UPDATE papers SET authors = ?, editor = ?, updated_at = ? WHERE id = ?")
        .bind(&authors_json)
        .bind(&editors_json)
        .bind(now_iso())
        .bind(paper_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_paper() -> Paper {
        Paper {
            id: "paper-id".to_string(),
            title: "Existing title".to_string(),
            authors: "[]".to_string(),
            year: None,
            journal: None,
            doi: None,
            url: None,
            abstract_text: None,
            keywords: "[]".to_string(),
            citation_key: None,
            bibtex: None,
            file_path: None,
            file_exists: None,
            file_size: None,
            page_count: None,
            language: Some("en".to_string()),
            item_type: None,
            volume: None,
            issue: None,
            pages: None,
            conference_name: None,
            publisher: None,
            place: None,
            editor: "[]".to_string(),
            series: None,
            edition: None,
            isbn: None,
            issn: None,
            num_pages: None,
            archive_location: None,
            call_number: None,
            rights: None,
            deleted_at: None,
            is_favorite: 0,
            read_status: "unread".to_string(),
            last_read_at: None,
            created_at: String::new(),
            updated_at: String::new(),
            imported_at: String::new(),
        }
    }

    fn empty_work() -> crate::ai::scraping::metadata::CrossrefWork {
        crate::ai::scraping::metadata::CrossrefWork {
            title: None,
            authors: None,
            year: None,
            journal: None,
            doi: None,
            abstract_text: None,
            citation_count: None,
            volume: None,
            issue: None,
            pages: None,
            publisher: None,
            issn: None,
            url: None,
        }
    }

    #[test]
    fn metadata_enrichment_preserves_non_empty_fields() {
        let mut paper = test_paper();
        paper.authors = r#"["Existing Author"]"#.to_string();
        paper.year = Some(1999);
        paper.journal = Some("Existing Journal".to_string());
        paper.publisher = Some("Existing Publisher".to_string());
        let mut work = empty_work();
        work.authors = Some(vec!["Crossref Author".to_string()]);
        work.year = Some(2024);
        work.journal = Some("Crossref Journal".to_string());
        work.publisher = Some("Crossref Publisher".to_string());

        let (input, result) = merge_metadata_enrichment(&paper, &work);

        assert_eq!(input.authors, vec!["Existing Author".to_string()]);
        assert_eq!(input.year, Some(1999));
        assert_eq!(input.journal.as_deref(), Some("Existing Journal"));
        assert_eq!(input.publisher.as_deref(), Some("Existing Publisher"));
        assert!(!result.updated);
        assert!(result.fields.is_empty());
    }

    #[test]
    fn metadata_enrichment_treats_whitespace_as_missing() {
        let mut paper = test_paper();
        paper.authors = r#"["  "]"#.to_string();
        paper.journal = Some(" \t\n".to_string());
        paper.abstract_text = Some("  ".to_string());
        let mut work = empty_work();
        work.authors = Some(vec!["Crossref Author".to_string()]);
        work.journal = Some("Crossref Journal".to_string());
        work.abstract_text = Some("Crossref Abstract".to_string());
        work.issue = Some("   ".to_string());

        let (input, result) = merge_metadata_enrichment(&paper, &work);

        assert_eq!(input.authors, vec!["Crossref Author".to_string()]);
        assert_eq!(input.journal.as_deref(), Some("Crossref Journal"));
        assert_eq!(input.abstract_text.as_deref(), Some("Crossref Abstract"));
        assert_eq!(input.issue, None);
        assert_eq!(
            result.fields,
            ["authors", "journal", "abstract_text"].map(String::from)
        );
        assert!(result.updated);
    }

    #[test]
    fn metadata_enrichment_reports_publisher() {
        let paper = test_paper();
        let mut work = empty_work();
        work.publisher = Some("Crossref Publisher".to_string());

        let (input, result) = merge_metadata_enrichment(&paper, &work);

        assert_eq!(input.publisher.as_deref(), Some("Crossref Publisher"));
        assert!(result.updated);
        assert_eq!(result.fields, ["publisher"].map(String::from));
    }

    #[test]
    fn metadata_enrichment_lists_every_filled_field() {
        let mut paper = test_paper();
        paper.title = "  ".to_string();
        let work = crate::ai::scraping::metadata::CrossrefWork {
            title: Some("Crossref Title".to_string()),
            authors: Some(vec!["Crossref Author".to_string()]),
            year: Some(2024),
            journal: Some("Crossref Journal".to_string()),
            doi: Some("10.1000/example".to_string()),
            abstract_text: Some("Crossref Abstract".to_string()),
            citation_count: Some(10),
            volume: Some("12".to_string()),
            issue: Some("3".to_string()),
            pages: Some("10-20".to_string()),
            publisher: Some("Crossref Publisher".to_string()),
            issn: Some("1234-5678".to_string()),
            url: Some("https://example.com/work".to_string()),
        };

        let (input, result) = merge_metadata_enrichment(&paper, &work);
        let expected_fields = [
            "title",
            "authors",
            "year",
            "journal",
            "doi",
            "url",
            "abstract_text",
            "volume",
            "issue",
            "pages",
            "publisher",
            "issn",
        ];

        assert_eq!(input.title, "Crossref Title");
        assert_eq!(result.fields, expected_fields.map(String::from));
        assert!(result.updated);
        assert_eq!(
            serde_json::to_value(&result).unwrap(),
            serde_json::json!({ "updated": true, "fields": expected_fields })
        );
    }

    /// Papers indexed before the figure index existed have no `paper_figures`
    /// rows; `paper_snapshot(label=…)` then answered "no figure found" forever.
    /// The backfill must repair them once — and must not keep re-parsing a paper
    /// that genuinely has no figures.
    #[tokio::test]
    async fn figure_index_backfill_repairs_legacy_papers_once() -> anyhow::Result<()> {
        let demo = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../demo2.pdf");
        if !demo.exists() {
            return Ok(());
        }
        let dir = std::env::temp_dir().join(format!(
            "siku-figure-backfill-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        let db = crate::core::db::tests::connect_with_crsqlite(&dir.join("t.db")).await?;
        sqlx::query(crate::core::db::SCHEMA_INIT_SQL)
            .execute(&db)
            .await?;

        // Two legacy papers with a PDF and an index, but no figure rows.
        std::fs::write(dir.join("a.pdf"), std::fs::read(&demo)?)?;
        std::fs::write(dir.join("b.pdf"), std::fs::read(&demo)?)?;
        for (id, file) in [("legacy-a", "a.pdf"), ("legacy-b", "b.pdf")] {
            sqlx::query("INSERT INTO papers (id, title, file_path) VALUES (?, ?, ?)")
                .bind(id)
                .bind("Legacy")
                .bind(file)
                .execute(&db)
                .await?;
            sqlx::query(
                "INSERT INTO chunks (id, paper_id, content, search_text, block_type, is_tail, chunk_index, created_at)
                 VALUES (?, ?, 'text', 'text', 'prose', 0, 0, 't')",
            )
            .bind(format!("c-{id}"))
            .bind(id)
            .execute(&db)
            .await?;
        }
        // A paper with no PDF text index (never imported properly) stays alone.
        sqlx::query("INSERT INTO papers (id, title, file_path) VALUES ('no-index', 'X', 'a.pdf')")
            .execute(&db)
            .await?;

        let done = backfill_figure_index(&db, &dir, 10).await?;
        assert_eq!(done, 2, "both legacy papers should be repaired");

        let figures: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM paper_figures")
            .fetch_one(&db)
            .await?;
        assert!(figures >= 12, "figure rows missing: {figures}");
        // Roman-numbered tables are part of the index now.
        let roman: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM paper_figures WHERE label = 'Table III'",
        )
        .fetch_one(&db)
        .await?;
        assert_eq!(roman, 2);

        // Second launch: nothing left to do, and no endless re-parsing of a
        // caption-less paper (the scan marker covers that case).
        assert_eq!(backfill_figure_index(&db, &dir, 10).await?, 0);
        let scans: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM paper_figure_scans")
            .fetch_one(&db)
            .await?;
        assert_eq!(scans, 2);
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    /// purge_paper must delete the disk blobs of BOTH the main PDF
    /// (paper.file_path) and non-main attachments (attachments.file_path) —
    /// previously only the main PDF blob was removed. A missing blob file
    /// must not abort the purge.
    #[tokio::test]
    async fn purge_paper_removes_attachment_blobs() -> anyhow::Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "siku-purge-blobs-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        let db = crate::core::db::tests::connect_with_crsqlite(&dir.join("t.db")).await?;
        sqlx::query(crate::core::db::SCHEMA_INIT_SQL)
            .execute(&db)
            .await?;

        let blobs = crate::file_store::blob_dir(&dir);
        std::fs::create_dir_all(&blobs)?;
        std::fs::write(blobs.join("main.pdf"), b"main")?;
        std::fs::write(blobs.join("supp.pdf"), b"supp")?;

        sqlx::query(
            "INSERT INTO papers (id, title, file_path) VALUES ('p1', 'Paper', 'blobs/main.pdf')",
        )
        .execute(&db)
        .await?;
        // a1 shares the main-PDF blob; a2 is a non-main attachment blob;
        // a3's blob file is missing on disk.
        sqlx::query(
            "INSERT INTO attachments (id, paper_id, file_name, file_path, file_type, created_at) VALUES \
             ('a1', 'p1', 'main.pdf', 'blobs/main.pdf', 'pdf', '2026-01-01T00:00:00Z'), \
             ('a2', 'p1', 'supp.pdf', 'blobs/supp.pdf', 'pdf', '2026-01-01T00:00:00Z'), \
             ('a3', 'p1', 'gone.pdf', 'blobs/gone.pdf', 'pdf', '2026-01-01T00:00:00Z')",
        )
        .execute(&db)
        .await?;

        purge_paper(&db, &dir, "p1").await?;

        assert!(
            !blobs.join("main.pdf").exists(),
            "main PDF blob must be removed"
        );
        assert!(
            !blobs.join("supp.pdf").exists(),
            "attachment blob must be removed"
        );

        // The missing blob must not have aborted the purge.
        let (papers,): (i64,) =
            sqlx::query_as("SELECT count(*) FROM papers WHERE id = 'p1'")
                .fetch_one(&db)
                .await?;
        assert_eq!(papers, 0);
        let (attachments,): (i64,) =
            sqlx::query_as("SELECT count(*) FROM attachments WHERE paper_id = 'p1'")
                .fetch_one(&db)
                .await?;
        assert_eq!(attachments, 0);

        sqlx::query("SELECT crsql_finalize()").execute(&db).await?;
        db.close().await;
        Ok(())
    }

    /// Regression: bind values must align with SQL placeholder order. The
    /// search binds used to be pushed first while the `read_status`/`year`/
    /// `journal` placeholders come earlier in the SQL string, so combining
    /// search with any of those filters bound the pattern into the wrong
    /// slot and returned garbage (or nothing).
    #[tokio::test]
    async fn list_papers_search_combines_with_filters() -> anyhow::Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "siku-list-papers-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        let db = crate::core::db::tests::connect_with_crsqlite(&dir.join("t.db")).await?;
        sqlx::query(crate::core::db::SCHEMA_INIT_SQL)
            .execute(&db)
            .await?;

        sqlx::query(
            "INSERT INTO papers (id, title, year, journal, read_status) VALUES \
             ('p1', 'Preference-Aware Memory Update', 2024, 'NeurIPS', 'unread'), \
             ('p2', 'Unrelated Work', 2020, 'Nature', 'read')",
        )
        .execute(&db)
        .await?;

        let params = ListPapersParams {
            search: Some("preference-aware".to_string()),
            read_status: Some("unread".to_string()),
            year_from: Some(2023),
            year_to: Some(2025),
            journal: Some("neur".to_string()),
            collection_id: None,
            tag_ids: None,
            tag_logic: None,
            sort_by: None,
            sort_order: None,
            limit: None,
            offset: None,
            include_deleted: None,
            is_favorite: None,
            related_to: None,
            has_been_read: None,
        };
        let rows = list_papers(&db, params).await?;
        assert_eq!(rows.len(), 1, "search + filters must keep only p1");
        assert_eq!(rows[0].id, "p1");

        sqlx::query("SELECT crsql_finalize()").execute(&db).await?;
        db.close().await;
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}
