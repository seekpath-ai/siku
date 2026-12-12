//! Optional AI layout pipeline: line-level PDF source + a vision model.
//!
//! This module is intentionally separate from `extractor`/`compare`. It never
//! becomes the source of truth for text: the model only groups/classifies the
//! lines extracted by pdfium, and the reconciler keeps `source_text`.

use std::path::Path;

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tracing::{info, warn};
use tokio_util::sync::CancellationToken;

use crate::core::error::{Result, SikuError};
use crate::pdf::extractor::{extract_layout_pages, LayoutLine, LayoutPage};

pub const PROMPT_VERSION: &str = "layout-v10";

fn default_complete() -> bool { false }

#[derive(Debug, Clone)]
pub struct LayoutConfig {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub dpi: i32,
    pub max_tokens: i32,
    pub proxy: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LayoutBlock {
    pub id: String,
    pub page: u16,
    #[serde(rename = "type")]
    pub kind: String,
    pub order: i32,
    pub level: Option<i32>,
    /// PDF points, y-up. Empty for metadata/page furniture.
    pub bbox: [f32; 4],
    #[serde(default)]
    pub parts: Vec<[f32; 4]>,
    /// Page for each entry in `parts`; empty means all parts are on `page`.
    #[serde(default)]
    pub part_pages: Vec<u16>,
    /// Physical page column: left/right/full/spanning/unknown.
    #[serde(default)]
    pub column: Option<String>,
    #[serde(default)]
    pub merged_from: Vec<MergedBlockMember>,
    #[serde(default)]
    pub merged_into: Option<String>,
    #[serde(default)]
    pub flow_id: Option<String>,
    #[serde(default)]
    pub continues_from: Option<String>,
    #[serde(default)]
    pub continuation: Option<String>,
    #[serde(default)]
    pub continues_previous: bool,
    pub source_ids: Vec<String>,
    pub source_text: String,
    pub markdown: String,
    pub visible: bool,
    pub field: Option<String>,
    pub confidence: Option<f32>,
    pub asset: Option<String>,
    /// pdf-crop | pasted. Missing assets are only re-cropped for pdf-crop.
    #[serde(default)]
    pub asset_origin: Option<String>,
    /// Set when the user manually edits this block.
    #[serde(default)]
    pub edited: bool,
    /// Split provenance: fragments share a group and can be joined again.
    #[serde(default)]
    pub split_group_id: Option<String>,
    #[serde(default)]
    pub split_parent: Option<String>,
    #[serde(default)]
    pub split_order: Option<i32>,
    /// Group of the fragment that was split again; enables nested undo.
    #[serde(default)]
    pub split_parent_group: Option<String>,
    /// Ancestor split groups, nearest first. Enables arbitrary-depth undo.
    #[serde(default)]
    pub split_ancestors: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MergedBlockMember {
    pub block: LayoutBlock,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct LayoutDiagnostic {
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub elapsed_ms: u64,
    #[serde(default)]
    pub http_status: Option<u16>,
    #[serde(default)]
    pub finish_reason: Option<String>,
    #[serde(default)]
    pub prompt_tokens: Option<i64>,
    #[serde(default)]
    pub completion_tokens: Option<i64>,
    #[serde(default)]
    pub total_tokens: Option<i64>,
    /// Provider reasoning channel, if the endpoint returns one. Never mixed
    /// into the Markdown body.
    #[serde(default)]
    pub reasoning: Option<String>,
    /// Raw final assistant content (the JSON stream), kept for diagnostics.
    #[serde(default)]
    pub response_text: Option<String>,
    /// Path to the saved request artifact (prompts + image metadata).
    #[serde(default)]
    pub request_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LayoutPageError {
    /// render | request | http | parse | cancelled | reconcile
    pub stage: String,
    pub message: String,
    #[serde(default)]
    pub http_status: Option<u16>,
    #[serde(default)]
    pub retryable: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LayoutPageResult {
    pub page: u16,
    pub width: f32,
    pub height: f32,
    pub blocks: Vec<LayoutBlock>,
    #[serde(default)]
    pub diagnostics: Option<LayoutDiagnostic>,
    #[serde(default)]
    pub error: Option<LayoutPageError>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PaperLayout {
    pub paper_id: String,
    pub model: String,
    pub prompt_version: String,
    pub frontmatter: Value,
    pub pages: Vec<LayoutPageResult>,
    #[serde(default = "default_complete")]
    pub complete: bool,
}

/// Emitted once before the first page request, so the UI can show model and
/// progress even while the first (slow) page is still in flight.
#[derive(Debug, Clone, Serialize)]
pub struct LayoutStartEvent {
    pub paper_id: String,
    #[serde(default)]
    pub title: String,
    pub model: String,
    pub prompt_version: String,
    pub total: usize,
    /// Pages already present in a resumed partial layout.
    pub done: usize,
}

/// One page emitted while the full layout is still being generated.
#[derive(Debug, Clone, Serialize)]
pub struct LayoutStreamEvent {
    pub paper_id: String,
    pub page: u16,
    /// page-start | reasoning-delta | content-delta | heartbeat
    pub kind: String,
    pub delta: String,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct LayoutEndEvent {
    pub paper_id: String,
    pub model: String,
    pub status: String,
    pub total: usize,
    pub done: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct LayoutPageEvent {
    pub paper_id: String,
    pub page: u16,
    pub total: usize,
    pub done: usize,
    pub model: String,
    pub prompt_version: String,
    pub frontmatter: Value,
    pub layout: LayoutPageResult,
}

fn line_id(page: u16, index: usize) -> String {
    format!("p{page}-l{}", index + 1)
}

fn norm_to_pdf(bbox: &[f64], width: f32, height: f32) -> [f32; 4] {
    // Model coordinates are normalized top-left; app bboxes are PDF y-up.
    let x0 = (bbox[0] / 1000.0 * width as f64) as f32;
    let x1 = (bbox[2] / 1000.0 * width as f64) as f32;
    let y0 = ((1000.0 - bbox[3]) / 1000.0 * height as f64) as f32;
    let y1 = ((1000.0 - bbox[1]) / 1000.0 * height as f64) as f32;
    [x0, y0, x1, y1]
}

fn union_bbox(lines: &[&LayoutLine]) -> [f32; 4] {
    let x0 = lines.iter().map(|l| l.bbox[0]).fold(f32::MAX, f32::min);
    let y0 = lines.iter().map(|l| l.bbox[1]).fold(f32::MAX, f32::min);
    let x1 = lines.iter().map(|l| l.bbox[2]).fold(f32::MIN, f32::max);
    let y1 = lines.iter().map(|l| l.bbox[3]).fold(f32::MIN, f32::max);
    [x0, y0, x1, y1]
}

fn chapter_line<'a>(page: &'a LayoutPage, id: &str) -> Option<&'a LayoutLine> {
    let n = id.rsplit_once('l')?.1.parse::<usize>().ok()?;
    if n == 0 { return None; }
    page.lines.get(n - 1)
}

fn lines_bbox(page: &LayoutPage, ids: &[String]) -> [f32; 4] {
    let refs: Vec<&LayoutLine> = ids.iter().filter_map(|id| chapter_line(page, id)).collect();
    if refs.is_empty() {
        [0.0, 0.0, 0.0, 0.0]
    } else {
        union_bbox(&refs)
    }
}

fn is_cjk_char(c: char) -> bool {
    matches!(c,
        '\u{4e00}'..='\u{9fff}' | '\u{3000}'..='\u{303f}' | '\u{ff00}'..='\u{ffef}'
        | '\u{3400}'..='\u{4dbf}' | '\u{f900}'..='\u{faff}')
}

/// Join source lines for a layout block. Unlike a plain `join(" ")`, this
/// removes a soft line-final hyphen when the next line starts lowercase and
/// avoids inserting spaces at CJK seams.
pub(crate) fn join_source_text(page: &LayoutPage, ids: &[String], newline: bool) -> String {
    let mut out = String::new();
    for line in ids.iter().filter_map(|id| chapter_line(page, id)) {
        let raw = line.text.trim();
        if raw.is_empty() { continue; }
        if out.is_empty() {
            out.push_str(raw);
            continue;
        }
        if newline {
            out.push('\n');
            out.push_str(raw);
        } else if out.ends_with('-') && raw.chars().next().is_some_and(char::is_lowercase) {
            out.pop();
            out.push_str(raw);
        } else if out.chars().last().is_some_and(is_cjk_char)
            && raw.chars().next().is_some_and(is_cjk_char)
        {
            out.push_str(raw);
        } else {
            out.push(' ');
            out.push_str(raw);
        }
    }
    out
}

/// Group source-line bboxes into visual column parts. A same-column paragraph
/// yields one part; a paragraph crossing a column gutter yields one per
/// column, so PDF highlight does not paint the gutter as text.
fn column_parts(page: &LayoutPage, ids: &[String]) -> Vec<[f32; 4]> {
    let mut groups: Vec<[f32; 4]> = Vec::new();
    for b in ids.iter().filter_map(|id| chapter_line(page, id)).map(|l| l.bbox) {
        let mut merged = false;
        for g in groups.iter_mut() {
            let overlap = (g[2].min(b[2]) - g[0].max(b[0])).max(0.0);
            let min_width = (g[2] - g[0]).min(b[2] - b[0]).max(1.0);
            if overlap / min_width > 0.25 {
                g[0] = g[0].min(b[0]);
                g[1] = g[1].min(b[1]);
                g[2] = g[2].max(b[2]);
                g[3] = g[3].max(b[3]);
                merged = true;
                break;
            }
        }
        if !merged { groups.push(b); }
    }
    groups
}

/// VLM output sometimes contains both a visual figure block and paragraph
/// blocks for its axis labels/legend. The visual-only figure has no source_ids,
/// so the `used` set cannot deduplicate those labels. Hide text blocks whose
/// bbox is overwhelmingly inside a figure/table/formula block.
fn hide_text_inside_visual_blocks(blocks: &mut [LayoutBlock], page_width: f32, page_height: f32) {
    let page_area = (page_width * page_height).max(1.0);
    let visual: Vec<[f32; 4]> = blocks.iter()
        .filter(|b| b.visible && matches!(b.kind.as_str(), "figure" | "table" | "formula"))
        .map(|b| b.bbox)
        .filter(|b| (b[2] - b[0]) > 0.0 && (b[3] - b[1]) > 0.0)
        // A full-page visual is usually a mis-sized overlay; do not let it
        // swallow real body paragraphs.
        .filter(|b| ((b[2] - b[0]) * (b[3] - b[1])) / page_area < 0.6)
        .collect();
    if visual.is_empty() { return; }
    for block in blocks.iter_mut() {
        if !block.visible || block.source_ids.is_empty() { continue; }
        if matches!(block.kind.as_str(), "figure" | "table" | "formula" | "caption" | "table-note" | "figure-note" | "footnote") { continue; }
        let [x0, y0, x1, y1] = block.bbox;
        let area = ((x1 - x0) * (y1 - y0)).max(1.0);
        let contained = visual.iter().any(|[vx0, vy0, vx1, vy1]| {
            let overlap = (x1.min(*vx1) - x0.max(*vx0)).max(0.0)
                * (y1.min(*vy1) - y0.max(*vy0)).max(0.0);
            overlap / area > 0.8
        });
        if contained { block.visible = false; }
    }
}

/// Assign a physical column to every block. This is a geometry pass, not an
/// LLM judgment: merged/edited `parts` are authoritative.
pub(crate) fn compute_columns(width: f32, blocks: &mut [LayoutBlock]) {
    if width <= 0.0 { return; }
    let body: Vec<&LayoutBlock> = blocks.iter()
        .filter(|b| b.visible && !b.source_text.trim().is_empty())
        .collect();
    let mut left = 0usize;
    let mut right = 0usize;
    for b in &body {
        let boxes = if b.parts.is_empty() { vec![b.bbox] } else { b.parts.clone() };
        for r in boxes {
            if (r[2] - r[0]) / width >= 0.55 { continue; }
            let cx = (r[0] + r[2]) / 2.0 / width;
            if cx < 0.45 { left += 1; } else if cx > 0.55 { right += 1; }
        }
    }
    let two_col = left >= 2 && right >= 2;
    for b in blocks.iter_mut() {
        if b.bbox[2] <= b.bbox[0] || b.bbox[3] <= b.bbox[1] {
            b.column = Some("unknown".into());
            continue;
        }
        let boxes = if b.parts.is_empty() { vec![b.bbox] } else { b.parts.clone() };
        let mut has_left = false;
        let mut has_right = false;
        for r in &boxes {
            if (r[2] - r[0]) / width >= 0.55 { continue; }
            let cx = (r[0] + r[2]) / 2.0 / width;
            if cx < 0.45 { has_left = true; }
            if cx > 0.55 { has_right = true; }
        }
        let width_ratio = (b.bbox[2] - b.bbox[0]) / width;
        let center = (b.bbox[0] + b.bbox[2]) / 2.0 / width;
        let visual = matches!(b.kind.as_str(), "figure" | "table" | "formula");
        // A full-width visual is one continuous object (e.g. Figure 8), not a
        // text paragraph split across the gutter. Do not label it spanning
        // merely because its sub-panels touch both columns.
        let full_threshold = if visual { 0.65 } else { 0.55 };
        b.column = Some(if !two_col {
            "full".into()
        } else if has_left && has_right && !visual {
            "spanning".into()
        } else if width_ratio >= full_threshold {
            "full".into()
        } else if center < 0.45 {
            "left".into()
        } else if center > 0.55 {
            "right".into()
        } else {
            "full".into()
        });
    }
}

fn auto_merge_same_page_flows(page: &LayoutPage, blocks: &mut Vec<LayoutBlock>) {
    // Only model-declared flows are merged automatically. No geometry or
    // lowercase heuristics are used. Cross-page/figure cases stay manual.
    let mut groups: std::collections::BTreeMap<String, Vec<usize>> = std::collections::BTreeMap::new();
    for (i, block) in blocks.iter().enumerate() {
        if block.kind == "paragraph" && block.visible && block.merged_from.is_empty() {
            if let Some(flow) = block.flow_id.as_deref().filter(|f| !f.trim().is_empty()) {
                groups.entry(flow.to_string()).or_default().push(i);
            }
        }
    }
    let mut remove = std::collections::BTreeSet::new();
    for indices in groups.into_values() {
        if indices.len() < 2 { continue; }
        // Auto-merge only contiguous paragraphs. A figure/heading between
        // two model blocks is a manual-merge decision, not an automatic one.
        if indices.windows(2).any(|w| w[1] != w[0] + 1) { continue; }
        let survivor = *indices.last().unwrap();
        let b_original = blocks[survivor].clone();
        let mut merged = b_original.clone();
        let mut source_ids = Vec::new();
        let mut parts = Vec::new();
        let mut snapshots = vec![crate::pdf::layout::MergedBlockMember { block: b_original }];
        for &index in &indices {
            if index != survivor {
                // Snapshot before hiding A, otherwise unmerge would restore a
                // hidden block with merged_into still set.
                snapshots.push(crate::pdf::layout::MergedBlockMember { block: blocks[index].clone() });
                blocks[index].visible = false;
                blocks[index].merged_into = Some(merged.id.clone());
                remove.insert(index);
            }
            source_ids.extend(blocks[index].source_ids.iter().cloned());
            parts.extend(blocks[index].parts.iter().copied());
        }
        merged.source_ids = source_ids;
        merged.parts = parts;
        merged.part_pages = Vec::new();
        merged.source_text = join_source_text(page, &merged.source_ids, false);
        merged.markdown = merged.source_text.clone();
        merged.merged_from = snapshots;
        merged.visible = true;
        merged.edited = false;
        blocks[survivor] = merged;
    }
    if !remove.is_empty() {
        let mut i = 0;
        blocks.retain(|_| { let keep = !remove.contains(&i); i += 1; keep });
    }
}

fn crop_asset(page_png: &Path, out_dir: &Path, id: &str, bbox: [f32; 4], width: f32, height: f32) -> Option<String> {
    let img = image::open(page_png).ok()?;
    let (w, h) = (img.width() as f32, img.height() as f32);
    let x0 = (bbox[0] / width * w).max(0.0) as u32;
    let x1 = (bbox[2] / width * w).min(w) as u32;
    let top = ((1.0 - bbox[3] / height) * h).max(0.0) as u32;
    let bottom = ((1.0 - bbox[1] / height) * h).min(h) as u32;
    if x1.saturating_sub(x0) < 8 || bottom.saturating_sub(top) < 8 {
        return None;
    }
    let path = out_dir.join(format!("asset-{id}.png"));
    img.crop_imm(x0, top, x1 - x0, bottom - top).save(&path).ok()?;
    Some(path.to_string_lossy().to_string())
}

pub fn recrop_asset(
    page_png: &Path,
    out_dir: &Path,
    id: &str,
    bbox: [f32; 4],
    width: f32,
    height: f32,
) -> Result<String> {
    crop_asset(page_png, out_dir, id, bbox, width, height)
        .ok_or_else(|| SikuError::PdfParse("框选区域太小，无法截图".into()))
}

fn normalize_formula_markdown(md: &str) -> String {
    let trimmed = md.trim();
    if trimmed.starts_with("$$") && trimmed.ends_with("$$") && trimmed.len() > 4 {
        let inner = &trimmed[2..trimmed.len() - 2];
        if !inner.contains('\n') {
            return format!("$$\n{}\n$$", inner.trim());
        }
    }
    md.to_string()
}

fn prompt(page: &LayoutPage, previous_tail: Option<&str>) -> (String, String) {
    let system = "You are a PDF layout analyzer. You receive one rendered page image and \
line-level text extracted from it. Do NOT transcribe or rewrite the text. Group lines into \
real paragraphs/headings, classify blocks, and separate document frontmatter from body. \
Return ONLY valid JSON, no Markdown fence, no prose.";
    let lines: Vec<Value> = page
        .lines
        .iter()
        .enumerate()
        .map(|(i, l)| {
            json!({
                "id": line_id(page.page, i),
                "bbox": l.bbox.iter().map(|v| (v * 10.0).round() / 10.0).collect::<Vec<_>>(),
                "text": l.text.chars().take(900).collect::<String>(),
                "font_size": (l.font_size * 10.0).round() / 10.0,
            })
        })
        .collect();
    let tail = previous_tail
        .filter(|t| !t.trim().is_empty())
        .map(|t| format!("Previous page tail (context only; do not duplicate):\n{t}\n\n"))
        .unwrap_or_default();
    let user = format!(
        "Page {}; page size {:.1} x {:.1} PDF points.\n\n{}Source lines (authoritative; each id is one visual line):\n{}\n\nReturn this JSON shape:\n{{\"page\":{},\"frontmatter\":{{\"title\":{{\"source_ids\":[],\"raw\":\"\",\"confidence\":0.0}},\"authors\":{{\"source_ids\":[],\"raw\":\"\",\"values\":[]}},\"affiliations\":{{\"source_ids\":[],\"raw\":\"\"}},\"corresponding\":{{\"source_ids\":[],\"raw\":\"\"}},\"keywords\":{{\"source_ids\":[],\"raw\":\"\",\"values\":[]}},\"venue\":{{\"source_ids\":[],\"raw\":\"\"}},\"doi\":{{\"source_ids\":[],\"raw\":\"\"}},\"dates\":{{\"source_ids\":[],\"raw\":\"\"}},\"license\":{{\"source_ids\":[],\"raw\":\"\"}}}},\"blocks\":[{{\"source_ids\":[\"p{}-l1\"],\"type\":\"heading|paragraph|list|code|table|figure|formula|caption|abstract|footnote|table-note|figure-note|reference|metadata|page-header|page-footer|other\",\"field\":null,\"order\":1,\"level\":null,\"bbox\":[0,0,1000,1000],\"visible\":true,\"markdown\":null,\"confidence\":0.0,\"contained_source_ids\":[],\"flow_id\":null,\"continues_from\":null,\"continuation\":null,\"continues_previous\":false}}]}}\n\nRules:\n- Each source id is one visual line and appears exactly once across frontmatter + blocks; group consecutive lines into real paragraphs/headings.\n- If one natural paragraph continues from one column to the next on the same page, put both columns' source_ids in ONE paragraph block, in reading order. Do not split merely because x changes or a column gutter is crossed.\n- flow_id is optional and only for a genuinely continued paragraph; blocks with the same flow_id are merged locally. Never give separate paragraphs the same flow_id. Do not guess a continuation from lowercase text alone.\n- If the first paragraph on this page is the continuation of the previous page's last paragraph, set continues_previous: true (or continues_from when the previous block id is visible). Use the context only to decide continuity; do not duplicate context lines as blocks.\n- Do not invent text. Leave markdown null except for a confident formula ($$...$$) or table (Markdown table).\n- A figure/table/formula with no extracted text may use source_ids: [] and a visual bbox.\n- Text inside figures is not body text; keep the visual block and do not emit its labels as paragraphs.\n- Code listings are type \"code\", not figure.\n- Page headers, footers, copyright lines and corresponding-author furniture are metadata/page-header/page-footer and visible=false.\n- Notes immediately below a table or figure that define superscripts, sources, abbreviations, or table/figure-specific conditions are type \"table-note\" or \"figure-note\", not \"footnote\". Keep them immediately after their table/figure in reading order.\n- A footnote is a page-level annotation not attached to a specific table or figure. It is a page-bottom annotation that is semantically outside the main reading flow: it is usually separated from body text, often uses a smaller font, and is tied to a marker or note rather than continuing the current paragraph. It may or may not contain a URL; never classify a line as a footnote solely because it is a URL.\n- The type \"reference\" is only for bibliography/reference-list entries under a References/Bibliography heading.\n- bbox is normalized 0..1000 relative to the page.\n- order is top-to-bottom reading order; level is 1..3 for headings.\n",        page.page, page.width, page.height, tail, serde_json::to_string(&lines).unwrap_or_default(), page.page, page.page
    );
    (system.to_string(), user)
}

#[derive(Debug)]
struct ModelResponse {
    json: Value,
    http_status: u16,
    finish_reason: Option<String>,
    prompt_tokens: Option<i64>,
    completion_tokens: Option<i64>,
    total_tokens: Option<i64>,
    reasoning: Option<String>,
    raw_content: String,
}

#[derive(Debug)]
struct ModelCallError {
    stage: &'static str,
    message: String,
    http_status: Option<u16>,
}

async fn call_model(
    client: &reqwest::Client,
    cfg: &LayoutConfig,
    image: &Path,
    system: &str,
    user: &str,
    page: u16,
    cancel: &CancellationToken,
    on_stream: &mut (dyn FnMut(u16, &str, &str, u64) + Send),
) -> std::result::Result<ModelResponse, ModelCallError> {
    let started = std::time::Instant::now();
    let image_bytes = std::fs::read(image).map_err(|e| ModelCallError {
        stage: "render",
        message: format!("layout page image read failed: {e}"),
        http_status: None,
    })?;
    let b64 = base64::engine::general_purpose::STANDARD.encode(image_bytes);
    let payload = json!({
        "model": cfg.model,
        "messages": [
            {"role": "system", "content": system},
            {"role": "user", "content": [
                {"type": "text", "text": user},
                {"type": "image_url", "image_url": {"url": format!("data:image/png;base64,{b64}")}}
            ]}
        ],
        "temperature": 0.0,
        "max_tokens": cfg.max_tokens,
        "stream": true
    });
    let resp = client
        .post(format!("{}/chat/completions", cfg.base_url.trim_end_matches('/')))
        .bearer_auth(&cfg.api_key)
        .json(&payload)
        .send()
        .await
        .map_err(|e| ModelCallError {
            stage: "request",
            message: format!("layout model request failed: {e}"),
            http_status: None,
        })?;
    let status = resp.status();
    if !status.is_success() {
        let text = resp.text().await.unwrap_or_default();
        return Err(ModelCallError {
            stage: "http",
            message: format!(
                "layout model HTTP {status}: {}",
                text.chars().take(1600).collect::<String>()
            ),
            http_status: Some(status.as_u16()),
        });
    }

    use futures::StreamExt as _;
    let mut stream = resp.bytes_stream();
    let mut buffer = String::new();
    let mut content = String::new();
    let mut reasoning = String::new();
    let mut finish_reason = None;
    let mut prompt_tokens = None;
    let mut completion_tokens = None;
    let mut total_tokens = None;
    let mut heartbeat = tokio::time::interval_at(
        tokio::time::Instant::now() + std::time::Duration::from_secs(5),
        std::time::Duration::from_secs(5),
    );
    loop {
        tokio::select! {
            _ = cancel.cancelled() => {
                return Err(ModelCallError {
                    stage: "cancelled",
                    message: "layout generation cancelled".into(),
                    http_status: None,
                });
            }
            _ = heartbeat.tick() => {
                on_stream(page, "heartbeat", "", started.elapsed().as_millis() as u64);
            }
            chunk = stream.next() => {
                let Some(chunk) = chunk else { break; };
                let bytes = chunk.map_err(|e| ModelCallError {
                    stage: "request",
                    message: format!("layout stream failed: {e}"),
                    http_status: Some(status.as_u16()),
                })?;
                buffer.push_str(&String::from_utf8_lossy(&bytes));
                while let Some(pos) = buffer.find('\n') {
                    let line = buffer[..pos].trim_end_matches('\r').to_string();
                    buffer.drain(..=pos);
                    if let Some(data) = line.strip_prefix("data:") {
                        let data = data.trim();
                        if data == "[DONE]" { continue; }
                        let Ok(value) = serde_json::from_str::<Value>(data) else { continue };
                        if let Some(usage) = value.get("usage") {
                            if let Some(v) = usage["prompt_tokens"].as_i64() { prompt_tokens = Some(v); }
                            if let Some(v) = usage["completion_tokens"].as_i64() { completion_tokens = Some(v); }
                            if let Some(v) = usage["total_tokens"].as_i64() { total_tokens = Some(v); }
                        }
                        let choice = &value["choices"][0];
                        if let Some(fr) = choice["finish_reason"].as_str() { finish_reason = Some(fr.to_string()); }
                        let delta = &choice["delta"];
                        if let Some(r) = delta["reasoning_content"].as_str().or_else(|| delta["reasoning"].as_str()) {
                            reasoning.push_str(r);
                            on_stream(page, "reasoning-delta", r, started.elapsed().as_millis() as u64);
                        }
                        if let Some(c) = delta["content"].as_str() {
                            content.push_str(c);
                            on_stream(page, "content-delta", c, started.elapsed().as_millis() as u64);
                        }
                    }
                }
            }
        }
    }
    let content = if content.is_empty() {
        // Some OpenAI-compatible endpoints ignore stream=true and return a
        // normal message. Fall back to a non-streaming second request.
        return call_model_non_streaming(client, cfg, image, system, user, page).await;
    } else {
        content
    };
    let trimmed = content.trim();
    let json_text = if let Some(stripped) = trimmed.strip_prefix("```json").and_then(|s| s.strip_suffix("```")) {
        stripped.trim()
    } else if let Some(stripped) = trimmed.strip_prefix("```").and_then(|s| s.strip_suffix("```")) {
        stripped.trim()
    } else {
        trimmed
    };
    let parsed: Value = serde_json::from_str(json_text).map_err(|e| ModelCallError {
        stage: "parse",
        message: format!("layout JSON invalid: {e}; tail={}", json_text.chars().rev().take(600).collect::<String>()),
        http_status: Some(status.as_u16()),
    })?;
    Ok(ModelResponse {
        json: parsed,
        http_status: status.as_u16(),
        finish_reason,
        prompt_tokens,
        completion_tokens,
        total_tokens,
        reasoning: if reasoning.is_empty() { None } else { Some(reasoning) },
        raw_content: content,
    })
}

async fn call_model_non_streaming(
    client: &reqwest::Client,
    cfg: &LayoutConfig,
    image: &Path,
    system: &str,
    user: &str,
    page: u16,
) -> std::result::Result<ModelResponse, ModelCallError> {
    let _ = page;
    let image_bytes = std::fs::read(image).map_err(|e| ModelCallError {
        stage: "render",
        message: format!("layout page image read failed: {e}"),
        http_status: None,
    })?;
    let b64 = base64::engine::general_purpose::STANDARD.encode(image_bytes);
    let payload = json!({
        "model": cfg.model,
        "messages": [
            {"role": "system", "content": system},
            {"role": "user", "content": [
                {"type": "text", "text": user},
                {"type": "image_url", "image_url": {"url": format!("data:image/png;base64,{b64}")}}
            ]}
        ],
        "temperature": 0.0,
        "max_tokens": cfg.max_tokens
    });
    let resp = client
        .post(format!("{}/chat/completions", cfg.base_url.trim_end_matches('/')))
        .bearer_auth(&cfg.api_key)
        .json(&payload)
        .send()
        .await
        .map_err(|e| ModelCallError {
            stage: "request",
            message: format!("layout model request failed: {e}"),
            http_status: None,
        })?;
    let status = resp.status();
    let body: Value = resp.json().await.map_err(|e| ModelCallError {
        stage: "request",
        message: format!("layout model response decode: {e}"),
        http_status: Some(status.as_u16()),
    })?;
    if !status.is_success() {
        return Err(ModelCallError {
            stage: "http",
            message: format!("layout model HTTP {status}: {}", body.to_string().chars().take(1600).collect::<String>()),
            http_status: Some(status.as_u16()),
        });
    }
    let content = body["choices"][0]["message"]["content"].as_str().unwrap_or("");
    let reasoning = body["choices"][0]["message"]["reasoning_content"]
        .as_str()
        .or_else(|| body["choices"][0]["message"]["reasoning"].as_str())
        .map(|s| s.chars().take(12000).collect::<String>());
    let trimmed = content.trim();
    let json_text = if let Some(stripped) = trimmed.strip_prefix("```json").and_then(|s| s.strip_suffix("```")) {
        stripped.trim()
    } else if let Some(stripped) = trimmed.strip_prefix("```").and_then(|s| s.strip_suffix("```")) {
        stripped.trim()
    } else {
        trimmed
    };
    let parsed: Value = serde_json::from_str(json_text).map_err(|e| ModelCallError {
        stage: "parse",
        message: format!("layout JSON invalid: {e}; tail={}", json_text.chars().rev().take(600).collect::<String>()),
        http_status: Some(status.as_u16()),
    })?;
    Ok(ModelResponse {
        json: parsed,
        http_status: status.as_u16(),
        finish_reason: body["choices"][0]["finish_reason"].as_str().map(str::to_string),
        prompt_tokens: body["usage"]["prompt_tokens"].as_i64(),
        completion_tokens: body["usage"]["completion_tokens"].as_i64(),
        total_tokens: body["usage"]["total_tokens"].as_i64(),
        reasoning,
        raw_content: content.to_string(),
    })
}

fn normalized_match_text(text: &str) -> String {
    text.to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn infer_field_ids(page: &LayoutPage, raw: &str) -> Vec<String> {
    if raw.trim().len() < 4 { return Vec::new(); }
    let raw_norm = normalized_match_text(raw);
    page.lines
        .iter()
        .enumerate()
        .filter_map(|(i, line)| {
            let line_norm = normalized_match_text(&line.text);
            if line_norm.len() >= 3 && raw_norm.contains(&line_norm) {
                Some(line_id(page.page, i))
            } else {
                None
            }
        })
        .collect()
}

fn first_source_index(_page: &LayoutPage, ids: &[String]) -> Option<usize> {
    ids.iter().filter_map(|id| {
        let n = id.rsplit_once('l')?.1.parse::<usize>().ok()?;
        (n > 0).then_some(n - 1)
    }).min()
}

/// External imports used to be written with an empty `source_hash`, so the
/// current extractor-version suffix must not make them invisible. Local model
/// layouts still need the real hash; an empty one there means a stale cache.
pub fn layout_version_is_readable(model: &str, source_hash: &str) -> bool {
    source_hash.ends_with(&format!(":v{}", crate::pdf::extractor::PDF_EXTRACT_VERSION))
        || (model == "external-import" && source_hash.is_empty())
}

fn field_is_empty(field: &Value) -> bool {
    let empty_raw = field["raw"].as_str().map(str::trim).map(str::is_empty).unwrap_or(true);
    let empty_values = field["values"].as_array().map(|v| v.is_empty()).unwrap_or(true);
    empty_raw && empty_values
}

/// Whether any document-level frontmatter field still needs the model's
/// page-1 output. This is deliberately field-based: a persisted blank
/// frontmatter object has all keys present, so `Value::is_empty()` is false.
/// Merge a page response's frontmatter without erasing fields already learned
/// from another page. Page 2 usually returns blank title/authors; importing it
/// must not wipe page 1's real metadata.
pub(crate) fn merge_missing_frontmatter(target: &mut Value, incoming: &Value) {
    let Some(source) = incoming.as_object() else { return; };
    if !target.is_object() {
        *target = serde_json::json!({});
    }
    for (key, value) in source {
        if field_is_empty(&target[key]) {
            target[key] = value.clone();
        }
    }
}

pub(crate) fn frontmatter_needs_repair(fm: &Value) -> bool {
    ["title", "authors", "affiliations", "keywords", "venue", "doi", "dates"]
        .iter()
        .any(|key| field_is_empty(&fm[*key]))
}

fn parse_field(page: &LayoutPage, spec: &Value) -> Option<Value> {
    let mut ids: Vec<String> = spec["source_ids"]
        .as_array()
        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    let mut raw = if ids.is_empty() {
        spec["raw"].as_str().unwrap_or("").trim().to_string()
    } else {
        ids.iter()
            .filter_map(|id| chapter_line(page, id))
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join(" ")
    };
    if ids.is_empty() && !raw.is_empty() {
        // The model often returns a correct `raw` for emails/affiliations but
        // no source IDs. Claim the matching visual lines back so they cannot
        // fall through into a visible fallback paragraph at the end of the page.
        ids = infer_field_ids(page, &raw);
        if !ids.is_empty() {
            raw = ids.iter()
                .filter_map(|id| chapter_line(page, id))
                .map(|l| l.text.as_str())
                .collect::<Vec<_>>()
                .join(" ");
        }
    }
    if raw.is_empty() && spec["values"].as_array().map(|a| a.is_empty()).unwrap_or(true) {
        return None;
    }
    let bbox = if ids.is_empty() { None } else { Some(lines_bbox(page, &ids)) };
    Some(json!({
        "source_ids": ids,
        "bbox": bbox,
        "raw": raw,
        "values": spec["values"].clone(),
        "confidence": spec["confidence"].clone(),
    }))
}

fn list_markdown(text: &str) -> String {
    let mut items: Vec<String> = Vec::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        let marker = line.starts_with('-')
            || line.starts_with('*')
            || line.starts_with('•')
            || line.starts_with('–');
        let content = line
            .trim_start_matches(['-', '*', '•', '–', ' '])
            .trim()
            .to_string();
        if marker || items.is_empty() {
            items.push(content);
        } else if let Some(last) = items.last_mut() {
            last.push(' ');
            last.push_str(&content);
        }
    }
    items
        .into_iter()
        .filter(|s| !s.is_empty())
        .map(|s| format!("- {s}"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn merge_adjacent_lists(blocks: Vec<LayoutBlock>) -> Vec<LayoutBlock> {
    let mut out: Vec<LayoutBlock> = Vec::new();
    for block in blocks {
        let merge = matches!(out.last(), Some(prev) if prev.kind == "list" && block.kind == "list" && prev.visible == block.visible);
        if !merge {
            out.push(block);
            continue;
        }
        let prev = out.last_mut().unwrap();
        prev.source_ids.extend(block.source_ids);
        prev.source_text = format!("{}\n{}", prev.source_text.trim_end(), block.source_text.trim_start());
        prev.markdown = list_markdown(&prev.source_text);
        prev.parts.extend(block.parts);
        prev.bbox = [
            prev.bbox[0].min(block.bbox[0]),
            prev.bbox[1].min(block.bbox[1]),
            prev.bbox[2].max(block.bbox[2]),
            prev.bbox[3].max(block.bbox[3]),
        ];
    }
    out
}

fn normalize_label(text: &str) -> String {
    text.chars().filter(|c| c.is_ascii_alphabetic()).collect::<String>().to_lowercase()
}


fn bbox_area(b: [f32; 4]) -> f32 {
    ((b[2] - b[0]).max(0.0) * (b[3] - b[1]).max(0.0)).max(0.0)
}

fn bbox_intersection(a: [f32; 4], b: [f32; 4]) -> f32 {
    ((a[2].min(b[2]) - a[0].max(b[0])).max(0.0)
        * (a[3].min(b[3]) - a[1].max(b[1])).max(0.0)).max(0.0)
}

fn bbox_union(a: [f32; 4], b: [f32; 4]) -> [f32; 4] {
    [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])]
}

fn center_inside(inner: [f32; 4], outer: [f32; 4]) -> bool {
    let x = (inner[0] + inner[2]) / 2.0;
    let y = (inner[1] + inner[3]) / 2.0;
    x >= outer[0] && x <= outer[2] && y >= outer[1] && y <= outer[3]
}

/// Remove a figure caption strip that the object-union deliberately or
/// accidentally absorbed. The caption has its own LayoutBlock; leaving it in
/// the image makes it render twice.
fn trim_caption_region(region: [f32; 4], captions: &[[f32; 4]]) -> [f32; 4] {
    let mut out = region;
    let height = (out[3] - out[1]).max(1.0);
    for c in captions {
        let horizontal = (out[2].min(c[2]) - out[0].max(c[0])).max(0.0)
            / (c[2] - c[0]).max(1.0);
        if horizontal < 0.25 { continue; }
        // Caption below the figure body: cut the bottom strip.
        if c[3] > out[1] && c[1] < out[1] + height * 0.5 {
            out[1] = c[3].max(out[1]);
        } else if c[1] < out[3] && c[3] > out[3] - height * 0.5 {
            // Caption above the figure body: cut the top strip.
            out[3] = c[1].min(out[3]);
        }
    }
    if out[2] - out[0] > 8.0 && out[3] - out[1] > 8.0 { out } else { region }
}

/// Resolve a figure's visual region from PDF page objects. PDF has no
/// semantic "figure" object, so the model's box is only a seed: find the
/// Image/Path/Form objects containing or intersecting it, then union objects
/// inside that region. The returned rect is the exact PDF page region used
/// for rendering; no padding or guessed expansion is added.
fn resolve_figure_region(page: &LayoutPage, seed: [f32; 4]) -> [f32; 4] {
    let page_area = (page.width * page.height).max(1.0);
    let boxes: Vec<[f32; 4]> = page.images.iter().chain(page.vectors.iter())
        .copied()
        .filter(|b| {
            let a = bbox_area(*b);
            a > 0.0 && a / page_area < 0.85
        })
        .collect();
    if boxes.is_empty() { return seed; }

    let seed_area = bbox_area(seed).max(1.0);
    let mut region = seed;
    // Seed selection: the model box may sit inside a large image/Form (only a
    // caption strip was returned), or may contain a small object.
    for b in &boxes {
        let area = bbox_area(*b);
        let overlap = bbox_intersection(seed, *b);
        if center_inside(*b, seed)
            || center_inside(seed, *b)
            || overlap / seed_area > 0.35
            || overlap / area.max(1.0) > 0.65
        {
            region = bbox_union(region, *b);
        }
    }

    // Grow through objects inside the selected figure region. This keeps
    // vector overlays, columns, and subfigures together, while object boxes
    // (not text lines) bound the region and keep body text out.
    for _ in 0..2 {
        let region_area = bbox_area(region).max(1.0);
        let before = region;
        for b in &boxes {
            let area = bbox_area(*b);
            let overlap = bbox_intersection(region, *b);
            if center_inside(*b, region)
                || overlap / region_area > 0.55
                || overlap / area.max(1.0) > 0.75
            {
                region = bbox_union(region, *b);
            }
        }
        if region == before { break; }
    }

    [
        region[0].max(0.0),
        region[1].max(0.0),
        region[2].min(page.width),
        region[3].min(page.height),
    ]
}

fn reconcile_page(
    page: &LayoutPage,
    data: &Value,
    page_png: &Path,
    out_dir: &Path,
) -> LayoutPageResult {
    let mut used: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut frontmatter = serde_json::Map::new();
    if let Some(fm) = data["frontmatter"].as_object() {
        for field in ["title", "authors", "affiliations", "corresponding", "keywords", "venue", "doi", "dates", "license"] {
            if let Some(spec) = fm.get(field) {
                if let Some(parsed) = parse_field(page, spec) {
                    if let Some(ids) = parsed["source_ids"].as_array() {
                        for id in ids.iter().filter_map(|v| v.as_str()) { used.insert(id.to_string()); }
                    }
                    frontmatter.insert(field.to_string(), parsed);
                }
            }
        }
    }
    let mut blocks: Vec<LayoutBlock> = Vec::new();
    let mut abstract_seen = false;
    let caption_boxes: Vec<[f32; 4]> = data["blocks"].as_array().map(|arr| {
        arr.iter().filter(|b| b["type"].as_str() == Some("caption"))
            .filter_map(|b| b["bbox"].as_array())
            .filter(|a| a.len() == 4)
            .filter_map(|a| {
                let vals: Vec<f64> = a.iter().filter_map(|v| v.as_f64()).collect();
                (vals.len() == 4).then(|| norm_to_pdf(&vals, page.width, page.height))
            })
            .collect()
    }).unwrap_or_default();
    if let Some(arr) = data["blocks"].as_array() {
        for (i, rb) in arr.iter().enumerate() {
            let mut ids: Vec<String> = rb["source_ids"]
                .as_array()
                .map(|a| a.iter().filter_map(|v| v.as_str()).filter(|id| !used.contains(*id)).map(str::to_string).collect())
                .unwrap_or_default();
            ids.retain(|id| id.starts_with(&format!("p{}-l", page.page)));
            // A visual block can declare the source lines it contains
            // (`contained_source_ids`) without claiming them as its own text.
            // Those lines must still count as used, otherwise reconcile's
            // fallback re-emits every chart label as a paragraph block.
            let mut contained: Vec<String> = rb["contained_source_ids"]
                .as_array()
                .map(|a| a.iter().filter_map(|v| v.as_str()).map(str::to_string).collect())
                .unwrap_or_default();
            contained.retain(|id| id.starts_with(&format!("p{}-l", page.page)));
            contained.retain(|id| !used.contains(id));
            let kind = rb["type"].as_str().unwrap_or("paragraph");
            let kind = match kind {
                "heading" | "paragraph" | "list" | "code" | "table" | "figure" | "formula" | "caption" | "abstract" | "footnote" | "table-note" | "figure-note" | "reference" | "metadata" | "page-header" | "page-footer" | "other" => kind,
                _ => "paragraph",
            };
            let visual_only = ids.is_empty() && matches!(kind, "figure" | "table" | "formula");
            let bbox_raw = rb["bbox"].as_array().map(|a| a.iter().filter_map(|v| v.as_f64()).collect::<Vec<_>>()).unwrap_or_default();
            // Text blocks: the extracted source lines are the truth for the
            // highlight. A model bbox can be off on a single page (observed on
            // page 2 of a 4-page PDF); only visual-only blocks (no source IDs)
            // use the model bbox.
            let model_bbox = if bbox_raw.len() == 4 {
                Some(norm_to_pdf(&bbox_raw, page.width, page.height))
            } else {
                None
            };
            let line_bbox = if !ids.is_empty() {
                Some(lines_bbox(page, &ids))
            } else {
                None
            };
            let source_bbox = match line_bbox.or(model_bbox) { Some(b) => b, None => continue };
            if visual_only && bbox_raw.len() != 4 { continue; }
            if !visual_only && ids.is_empty() { continue; }
            let bbox = if kind == "figure" {
                // A figure often lists only its internal label ids in
                // source_ids. Their line bbox is just the label strip, while
                // the model bbox covers the whole figure. Use the union as the
                // seed so the object resolver can recover the full figure.
                let seed = match (line_bbox, model_bbox) {
                    (Some(line), Some(model)) => bbox_union(line, model),
                    (Some(line), None) => line,
                    (None, Some(model)) => model,
                    (None, None) => source_bbox,
                };
                trim_caption_region(resolve_figure_region(page, seed), &caption_boxes)
            } else {
                source_bbox
            };
            used.extend(ids.iter().cloned());
            used.extend(contained.iter().cloned());
            let source_text = join_source_text(
                page,
                &ids,
                matches!(kind, "code" | "list"),
            );
            // A figure's source_ids are its internal labels; their line bboxes
            // would highlight only the label strip. Use the resolved figure
            // region for the PDF highlight as well.
            let parts = if kind == "figure" || ids.is_empty() { vec![bbox] } else { column_parts(page, &ids) };
            let level = rb["level"].as_i64().filter(|v| (1..=3).contains(v)).map(|v| v as i32);
            let visible = rb["visible"].as_bool().unwrap_or(!matches!(kind, "metadata" | "page-header" | "page-footer"));
            let visible = visible && !matches!(kind, "metadata" | "page-header" | "page-footer");
            let block_id = format!("p{}-r{}", page.page, i + 1);
            let asset = if matches!(kind, "figure" | "table" | "formula") {
                crop_asset(page_png, out_dir, &block_id, bbox, page.width, page.height)
            } else { None };
            let markdown = match kind {
                "heading" => format!("{} {}", "#".repeat(level.unwrap_or(1) as usize), source_text),
                "list" => list_markdown(&source_text),
                "code" => format!("```\n{source_text}\n```"),
                "abstract" => {
                    if abstract_seen {
                        source_text.clone()
                    } else {
                        abstract_seen = true;
                        format!("## Abstract\n\n{source_text}")
                    }
                }
                "caption" => format!("*{source_text}*"),
                "figure" => asset.as_ref().map(|a| format!("![]({a})")).unwrap_or(source_text.clone()),
                "table" => {
                    let md = rb["markdown"].as_str().unwrap_or("");
                    if md.contains('|') { md.to_string() } else { asset.as_ref().map(|a| format!("![]({a})")).unwrap_or(source_text.clone()) }
                }
                "formula" => {
                    let md = normalize_formula_markdown(rb["markdown"].as_str().unwrap_or(""));
                    if md.contains('$') { md } else { asset.as_ref().map(|a| format!("![]({a})")).unwrap_or(source_text.clone()) }
                }
                "metadata" | "page-header" | "page-footer" | "footnote" | "table-note" | "figure-note" | "reference" => source_text.clone(),
                _ => source_text.clone(),
            };
            blocks.push(LayoutBlock {
                id: block_id,
                page: page.page,
                kind: kind.to_string(),
                order: rb["order"].as_i64().unwrap_or((i + 1) as i64) as i32,
                level,
                bbox,
                parts,
                part_pages: Vec::new(),
                column: None,
                merged_from: Vec::new(),
                merged_into: None,
                flow_id: rb["flow_id"].as_str().filter(|s| !s.trim().is_empty()).map(str::to_string),
                continues_from: rb["continues_from"].as_str().filter(|s| !s.trim().is_empty()).map(str::to_string),
                continuation: rb["continuation"].as_str().filter(|s| !s.trim().is_empty()).map(str::to_string),
                continues_previous: rb["continues_previous"].as_bool().unwrap_or(false),
                source_ids: ids,
                source_text,
                markdown,
                visible,
                field: rb["field"].as_str().map(str::to_string),
                confidence: rb["confidence"].as_f64().map(|v| v as f32),
                asset,
                asset_origin: Some("pdf-crop".into()),
                edited: false,
                split_group_id: None,
                split_parent: None,
                split_order: None,
                split_parent_group: None,
                split_ancestors: Vec::new(),
            });
        }
    }
    blocks.sort_by_key(|b| (b.order, b.id.clone()));
    let abstract_idx = blocks
        .iter()
        .filter(|b| b.kind == "abstract" || (b.kind == "heading" && normalize_label(&b.source_text) == "abstract"))
        .filter_map(|b| first_source_index(page, &b.source_ids))
        .min();

    // On page 1, unused lines above Abstract are page furniture (emails,
    // affiliations, corresponding author). Keep them out of the body entirely.
    let mut top_meta: Vec<LayoutBlock> = Vec::new();
    for (i, line) in page.lines.iter().enumerate() {
        let id = line_id(page.page, i);
        if used.contains(&id) { continue; }
        if page.page == 1 && abstract_idx.is_some_and(|idx| i < idx) {
            top_meta.push(LayoutBlock {
                id: format!("p{}-topmeta-{i}", page.page),
                page: page.page,
                kind: "metadata".into(),
                order: 0,
                level: None,
                bbox: line.bbox,
                parts: vec![line.bbox],
                part_pages: Vec::new(),
                column: None,
                merged_from: Vec::new(),
                merged_into: None,
                flow_id: None,
                continues_from: None,
                continuation: None,
                continues_previous: false,
                source_ids: vec![id],
                source_text: line.text.clone(),
                markdown: String::new(),
                visible: false,
                field: None,
                confidence: None,
                asset: None,
                asset_origin: None,
                edited: false,
                split_group_id: None,
                split_parent: None,
                split_order: None,
                split_parent_group: None,
                split_ancestors: Vec::new(),
            });
            continue;
        }
        let fallback = LayoutBlock {
            id: format!("p{}-fallback-{i}", page.page),
            page: page.page,
            kind: "paragraph".into(),
            order: 0,
            level: None,
            bbox: line.bbox,
            parts: vec![line.bbox],
            part_pages: Vec::new(),
            column: None,
            merged_from: Vec::new(),
            merged_into: None,
            flow_id: None,
            continues_from: None,
            continuation: None,
            continues_previous: false,
            source_ids: vec![id],
            source_text: line.text.clone(),
            markdown: line.text.clone(),
            visible: true,
            field: None,
            confidence: None,
            asset: None,
            asset_origin: None,
            edited: false,
            split_group_id: None,
            split_parent: None,
            split_order: None,
            split_parent_group: None,
            split_ancestors: Vec::new(),
        };
        // Insert at the source line's reading position instead of appending
        // every omitted line after all model blocks.
        let pos = blocks
            .iter()
            .position(|b| first_source_index(page, &b.source_ids).is_some_and(|j| j > i))
            .unwrap_or(blocks.len());
        blocks.insert(pos, fallback);
    }
    if !top_meta.is_empty() {
        blocks.splice(0..0, top_meta);
    }
    for (i, block) in blocks.iter_mut().enumerate() {
        block.order = (i + 1) as i32;
    }
    blocks.sort_by_key(|b| (b.order, b.id.clone()));
    let mut blocks = merge_adjacent_lists(blocks);
    hide_text_inside_visual_blocks(&mut blocks, page.width, page.height);
    auto_merge_same_page_flows(page, &mut blocks);
    compute_columns(page.width, &mut blocks);
    let has_abstract_heading = blocks
        .iter()
        .any(|b| b.kind == "heading" && normalize_label(&b.source_text) == "abstract");
    if has_abstract_heading {
        for block in blocks.iter_mut().filter(|b| b.kind == "abstract") {
            if let Some(rest) = block.markdown.strip_prefix("## Abstract") {
                block.markdown = rest.trim_start().to_string();
            }
        }
    }
    LayoutPageResult {
        page: page.page,
        width: page.width,
        height: page.height,
        blocks,
        diagnostics: None,
        error: None,
    }
}

fn extract_page_emails(page: &LayoutPage) -> Option<Value> {
    if page.page != 1 { return None; }
    let abstract_idx = page.lines.iter().position(|line| {
        let normalized = line.text.chars().filter(|c| c.is_ascii_alphabetic()).collect::<String>().to_lowercase();
        normalized == "abstract"
    });
    let limit = abstract_idx.unwrap_or(page.lines.len());
    let mut ids = Vec::new();
    let mut values = Vec::new();
    for (i, line) in page.lines.iter().enumerate().take(limit) {
        if !line.text.contains('@') { continue; }
        ids.push(line_id(page.page, i));
        for token in line.text.split(|c: char| c == ',' || c == ';' || c.is_whitespace()) {
            let token = token.trim();
            if token.contains('@') { values.push(token.to_string()); }
        }
    }
    if ids.is_empty() { return None; }
    let raw = ids.iter()
        .filter_map(|id| chapter_line(page, id))
        .map(|line| line.text.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    Some(json!({
        "source_ids": ids,
        "bbox": lines_bbox(page, &ids),
        "raw": raw,
        "values": values,
    }))
}

/// Resolve the page-level continuation boolean into an explicit block id.
/// The model often sets `continues_previous` but cannot know the previous
/// page's final block id (concurrent generation + reconcile-assigned ids).
pub(crate) fn resolve_cross_page_links(pages: &mut [LayoutPageResult]) {
    pages.sort_by_key(|p| p.page);
    for i in 1..pages.len() {
        let prev = pages[i - 1].blocks.iter()
            .filter(|b| b.visible && matches!(b.kind.as_str(), "paragraph" | "abstract"))
            .max_by_key(|b| b.order)
            .map(|b| b.id.clone());
        let Some(prev_id) = prev else { continue };
        if let Some(block) = pages[i].blocks.iter_mut()
            .filter(|b| b.visible && matches!(b.kind.as_str(), "paragraph" | "abstract"))
            .find(|b| b.continues_previous)
        {
            if block.continues_from.is_none() {
                block.continues_from = Some(prev_id);
            }
        }
    }
}

/// Generate a full layout. Page rendering and model requests are sequential;
/// callers should run this in a background turn and show progress.
pub async fn generate_layout(
    pdf_path: &Path,
    paper_id: &str,
    cfg: &LayoutConfig,
    out_dir: &Path,
    existing: Option<&PaperLayout>,
    target_pages: Option<&std::collections::HashSet<u16>>,
    strict: bool,
    concurrency: usize,
    cancel: &CancellationToken,
    on_page: &mut (dyn FnMut(LayoutPageResult, usize, usize, Value) + Send),
    on_stream: &mut (dyn FnMut(u16, &str, &str, u64) + Send),
) -> Result<PaperLayout> {
    let pages = extract_layout_pages(pdf_path)?;
    std::fs::create_dir_all(out_dir)?;
    let mut builder = reqwest::Client::builder().timeout(std::time::Duration::from_secs(900));
    if let Some(proxy) = cfg.proxy.as_deref().filter(|p| !p.trim().is_empty()) {
        builder = builder.proxy(
            reqwest::Proxy::all(proxy)
                .map_err(|e| SikuError::PdfParse(format!("layout proxy: {e}")))?,
        );
    }
    let client = builder
        .build()
        .map_err(|e| SikuError::PdfParse(format!("layout http client: {e}")))?;
    let mut result_pages: Vec<LayoutPageResult> = existing
        .map(|l| l.pages.clone())
        .unwrap_or_default();
    result_pages.sort_by_key(|p| p.page);
    let mut frontmatter = existing
        .and_then(|l| l.frontmatter.as_object().cloned())
        .unwrap_or_default();
    let in_scope = |page: u16| target_pages.map_or(true, |target| target.contains(&page));
    let scope_total = target_pages.map(|t| t.len()).unwrap_or(pages.len());
    let mut scope_done = result_pages
        .iter()
        .filter(|p| p.error.is_none() && in_scope(p.page))
        .count();
    if !strict && concurrency > 1 {
        return generate_layout_parallel(
            pdf_path, paper_id, cfg, out_dir, &pages, result_pages, target_pages,
            existing.and_then(|l| l.frontmatter.as_object().cloned()).unwrap_or_default(),
            concurrency, cancel, on_page, on_stream,
        ).await;
    }
    for page in &pages {
        if !in_scope(page.page) {
            continue;
        }
        if let Some(pos) = result_pages.iter().position(|p| p.page == page.page) {
            if result_pages[pos].error.is_none() {
                continue;
            }
            // A cached failed page is retried; a successful one is reused.
            result_pages.remove(pos);
        }
        if cancel.is_cancelled() {
            return Err(SikuError::PdfParse("layout generation cancelled".into()));
        }
        on_stream(page.page, "page-start", "", 0);
        let started = std::time::Instant::now();
        let page_png = out_dir.join(format!("page-{:03}.png", page.page));
        if let Err(e) = crate::pdf::renderer::render_page_png(
            pdf_path,
            (page.page - 1) as u16,
            cfg.dpi as f32,
            &page_png,
        ) {
            let error = LayoutPageError {
                stage: "render".into(),
                message: e.to_string(),
                http_status: None,
                retryable: true,
            };
            warn!(paper_id, page = page.page, stage = "render", error = %error.message, "layout page failed");
            let failed = LayoutPageResult {
                page: page.page,
                width: page.width,
                height: page.height,
                blocks: Vec::new(),
                diagnostics: Some(LayoutDiagnostic {
                    model: cfg.model.clone(),
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    ..Default::default()
                }),
                error: Some(error),
            };
            result_pages.push(failed.clone());
            scope_done += 1;
            on_page(failed, scope_done, scope_total, Value::Object(frontmatter.clone()));
            continue;
        }
        // Prefer the already-reconciled previous page. Raw lines include
        // page numbers, arXiv sidebars, and footer furniture; using the last
        // visible body block keeps the continuation context clean.
        let previous = result_pages.iter().find(|p| p.page + 1 == page.page);
        if strict && page.page > 1 && previous.is_none_or(|p| p.error.is_some()) {
            // Strict mode is a dependency chain: never silently fall back to
            // raw lines when the previous page failed or is unavailable.
            let failed = LayoutPageResult {
                page: page.page,
                width: page.width,
                height: page.height,
                blocks: Vec::new(),
                diagnostics: None,
                error: Some(LayoutPageError {
                    stage: "strict-dependency".into(),
                    message: format!(
                        "严格模式：第 {} 页没有可用版式，已跳过第 {} 页",
                        page.page - 1,
                        page.page
                    ),
                    http_status: None,
                    retryable: false,
                }),
            };
            result_pages.push(failed.clone());
            scope_done += 1;
            on_page(failed, scope_done, scope_total, Value::Object(frontmatter.clone()));
            continue;
        }
        let previous_tail = if strict {
            previous.and_then(|p| {
                let mut blocks = p.blocks.clone();
                blocks.sort_by_key(|b| b.order);
                blocks.into_iter().rev()
                    .find(|b| b.visible && matches!(b.kind.as_str(), "paragraph" | "abstract"))
                    .map(|b| {
                        let t = b.source_text.trim();
                        t.chars().rev().take(600).collect::<String>().chars().rev().collect::<String>()
                    })
            }).unwrap_or_default()
        } else {
            previous.and_then(|p| {
                let mut blocks = p.blocks.clone();
                blocks.sort_by_key(|b| b.order);
                blocks.into_iter().rev()
                    .find(|b| b.visible && matches!(b.kind.as_str(), "paragraph" | "abstract"))
                    .map(|b| {
                        let t = b.source_text.trim();
                        t.chars().rev().take(600).collect::<String>().chars().rev().collect::<String>()
                    })
            }).unwrap_or_else(|| {
                // No reconciled previous page (first page, or previous page
                // outside the selected scope): retain the old fallback.
                pages.iter()
                    .find(|p| p.page + 1 == page.page)
                    .map(|p| p.lines.iter().rev().take(4).map(|l| l.text.as_str()).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join(" "))
                    .unwrap_or_default()
            })
        };
        let (system, user) = prompt(page, Some(&previous_tail));
        let image_size = image::image_dimensions(&page_png).ok();
        let request_artifact = json!({
            "page": page.page,
            "model": cfg.model,
            "base_url": cfg.base_url,
            "dpi": cfg.dpi,
            "image_path": page_png.to_string_lossy(),
            "image_width": image_size.map(|(w, _)| w),
            "image_height": image_size.map(|(_, h)| h),
            "page_width": page.width,
            "page_height": page.height,
            "system_prompt": system,
            "user_prompt": user,
        });
        let request_path = out_dir.join(format!("request-{:03}.json", page.page));
        let _ = std::fs::write(&request_path, serde_json::to_string_pretty(&request_artifact).unwrap_or_default());
        let response = call_model(
            &client,
            cfg,
            &page_png,
            &system,
            &user,
            page.page,
            cancel,
            on_stream,
        )
        .await;
        let response = match response {
            Ok(r) => r,
            Err(e) => {
                let error = LayoutPageError {
                    stage: e.stage.into(),
                    message: e.message,
                    http_status: e.http_status,
                    retryable: true,
                };
                warn!(
                    paper_id,
                    page = page.page,
                    stage = %error.stage,
                    status = ?error.http_status,
                    error = %error.message,
                    "layout page failed"
                );
                let failed = LayoutPageResult {
                    page: page.page,
                    width: page.width,
                    height: page.height,
                    blocks: Vec::new(),
                    diagnostics: Some(LayoutDiagnostic {
                        model: cfg.model.clone(),
                        elapsed_ms: started.elapsed().as_millis() as u64,
                        http_status: error.http_status,
                        ..Default::default()
                    }),
                    error: Some(error),
                };
                result_pages.push(failed.clone());
                scope_done += 1;
                on_page(failed, scope_done, scope_total, Value::Object(frontmatter.clone()));
                continue;
            }
        };
        let data = &response.json;
        let elapsed_ms = started.elapsed().as_millis() as u64;
        let mut page_result = reconcile_page(page, data, &page_png, out_dir);
        page_result.diagnostics = Some(LayoutDiagnostic {
            model: cfg.model.clone(),
            elapsed_ms,
            http_status: Some(response.http_status),
            finish_reason: response.finish_reason.clone(),
            prompt_tokens: response.prompt_tokens,
            completion_tokens: response.completion_tokens,
            total_tokens: response.total_tokens,
            reasoning: response.reasoning.clone(),
            response_text: Some(response.raw_content.clone()),
            request_path: Some(request_path.to_string_lossy().to_string()),
        });
        let _ = std::fs::write(
            out_dir.join(format!("response-{:03}.txt", page.page)),
            &response.raw_content,
        );
        if let Some(reasoning) = &response.reasoning {
            let _ = std::fs::write(
                out_dir.join(format!("reasoning-{:03}.txt", page.page)),
                reasoning,
            );
        }
        // Page 1 carries document frontmatter. Do not gate this on the whole
        // object being empty: a partially generated layout already has the
        // frontmatter *shape* (all fields blank), so `is_empty()` is false and
        // a resumed page 1 used to leave title/authors permanently missing.
        if frontmatter_needs_repair(&Value::Object(frontmatter.clone())) {
            if let Some(fm) = data["frontmatter"].as_object() {
                for (k, v) in fm {
                    if let Some(parsed) = parse_field(page, v) {
                        frontmatter.insert(k.clone(), parsed);
                    }
                }
            }
        }
        if page.page == 1 {
            if let Some(emails) = extract_page_emails(page) {
                frontmatter.insert("emails".to_string(), emails);
            }
            let metadata_raw = page_result
                .blocks
                .iter()
                .filter(|b| b.kind == "metadata" && !b.visible)
                .flat_map(|b| b.source_text.lines())
                .map(str::trim)
                .filter(|line| !line.is_empty() && !line.contains('@'))
                .collect::<Vec<_>>()
                .join("\n");
            if !metadata_raw.is_empty() {
                frontmatter.insert(
                    "page_metadata".to_string(),
                    json!({ "raw": metadata_raw, "source_ids": [] }),
                );
            }
        }
        info!(
            paper_id,
            page = page.page,
            elapsed_ms,
            status = response.http_status,
            finish_reason = ?response.finish_reason,
            prompt_tokens = ?response.prompt_tokens,
            completion_tokens = ?response.completion_tokens,
            "layout page generated"
        );
        result_pages.push(page_result.clone());
        scope_done += 1;
        on_page(
            page_result,
            scope_done,
            scope_total,
            Value::Object(frontmatter.clone()),
        );
    }
    resolve_cross_page_links(&mut result_pages);
    let complete = result_pages.len() == pages.len() && result_pages.iter().all(|p| p.error.is_none());
    Ok(PaperLayout {
        paper_id: paper_id.to_string(),
        model: cfg.model.clone(),
        prompt_version: PROMPT_VERSION.to_string(),
        frontmatter: Value::Object(frontmatter),
        pages: result_pages,
        complete,
    })
}

/// Normal-mode page-level concurrency. The coordinator owns the aggregate
/// frontmatter/progress; individual page workers never update paper_layouts.
async fn generate_layout_parallel(
    pdf_path: &Path,
    paper_id: &str,
    cfg: &LayoutConfig,
    out_dir: &Path,
    pages: &[LayoutPage],
    existing_pages: Vec<LayoutPageResult>,
    target_pages: Option<&std::collections::HashSet<u16>>,
    mut frontmatter: serde_json::Map<String, Value>,
    concurrency: usize,
    cancel: &CancellationToken,
    on_page: &mut (dyn FnMut(LayoutPageResult, usize, usize, Value) + Send),
    on_stream: &mut (dyn FnMut(u16, &str, &str, u64) + Send),
) -> Result<PaperLayout> {
    let in_scope = |page: u16| target_pages.map_or(true, |t| t.contains(&page));
    let scope_total = target_pages.map(|t| t.len()).unwrap_or(pages.len());
    let mut result_pages = existing_pages;
    result_pages.sort_by_key(|p| p.page);
    let mut scope_done = result_pages.iter().filter(|p| p.error.is_none() && in_scope(p.page)).count();
    let mut pending: Vec<(LayoutPage, String)> = Vec::new();
    for page in pages.iter().filter(|p| in_scope(p.page)) {
        if result_pages.iter().any(|p| p.page == page.page && p.error.is_none()) { continue; }
        result_pages.retain(|p| p.page != page.page);
        let tail = pages.iter()
            .find(|p| p.page + 1 == page.page)
            .map(|p| p.lines.iter().rev().take(4).map(|l| l.text.as_str()).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join(" "))
            .unwrap_or_default();
        pending.push((page.clone(), tail));
    }

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(900))
        .build()
        .map_err(|e| SikuError::PdfParse(format!("layout http client: {e}")))?;
    let (stream_tx, mut stream_rx) = tokio::sync::mpsc::unbounded_channel::<(u16, String, String, u64)>();
    let mut tasks = tokio::task::JoinSet::new();
    let mut next = 0usize;
    let spawn = |tasks: &mut tokio::task::JoinSet<(LayoutPageResult, Value)>,
                 item: (LayoutPage, String)| {
        let client = client.clone();
        let cfg = cfg.clone();
        let pdf = pdf_path.to_path_buf();
        let out = out_dir.to_path_buf();
        let cancel = cancel.clone();
        let stream_tx = stream_tx.clone();
        tasks.spawn(async move {
            let (page, tail) = item;
            if cancel.is_cancelled() {
                return (LayoutPageResult { page: page.page, width: page.width, height: page.height, blocks: Vec::new(), diagnostics: None, error: Some(LayoutPageError { stage: "cancelled".into(), message: "cancelled".into(), http_status: None, retryable: true }) }, Value::Null);
            }
            let page_png = out.join(format!("page-{:03}.png", page.page));
            if let Err(e) = crate::pdf::renderer::render_page_png(&pdf, (page.page - 1) as u16, cfg.dpi as f32, &page_png) {
                return (LayoutPageResult { page: page.page, width: page.width, height: page.height, blocks: Vec::new(), diagnostics: None, error: Some(LayoutPageError { stage: "render".into(), message: e.to_string(), http_status: None, retryable: true }) }, Value::Null);
            }
            let (system, user) = prompt(&page, Some(&tail));
            let image_size = image::image_dimensions(&page_png).ok();
            let request_artifact = json!({
                "page": page.page,
                "model": cfg.model,
                "base_url": cfg.base_url,
                "dpi": cfg.dpi,
                "image_path": page_png.to_string_lossy(),
                "image_width": image_size.map(|(w, _)| w),
                "image_height": image_size.map(|(_, h)| h),
                "page_width": page.width,
                "page_height": page.height,
                "system_prompt": system,
                "user_prompt": user,
            });
            let request_path = out.join(format!("request-{:03}.json", page.page));
            let _ = std::fs::write(&request_path, serde_json::to_string_pretty(&request_artifact).unwrap_or_default());
            let started = std::time::Instant::now();
            let mut emit_stream = |page: u16, kind: &str, content: &str, elapsed: u64| {
                let _ = stream_tx.send((page, kind.to_string(), content.to_string(), elapsed));
            };
            let response = match call_model(&client, &cfg, &page_png, &system, &user, page.page, &cancel, &mut emit_stream).await {
                Ok(r) => r,
                Err(e) => return (LayoutPageResult {
                    page: page.page, width: page.width, height: page.height, blocks: Vec::new(),
                    diagnostics: Some(LayoutDiagnostic { model: cfg.model.clone(), elapsed_ms: started.elapsed().as_millis() as u64, http_status: e.http_status, ..Default::default() }),
                    error: Some(LayoutPageError { stage: e.stage.into(), message: e.message, http_status: e.http_status, retryable: true }),
                }, Value::Null),
            };
            let mut page_result = reconcile_page(&page, &response.json, &page_png, &out);
            page_result.diagnostics = Some(LayoutDiagnostic {
                model: cfg.model.clone(), elapsed_ms: started.elapsed().as_millis() as u64,
                http_status: Some(response.http_status), finish_reason: response.finish_reason.clone(),
                prompt_tokens: response.prompt_tokens, completion_tokens: response.completion_tokens,
                total_tokens: response.total_tokens, reasoning: response.reasoning.clone(),
                response_text: Some(response.raw_content.clone()),
                request_path: Some(request_path.to_string_lossy().to_string()),
            });
            let _ = std::fs::write(out.join(format!("response-{:03}.txt", page.page)), &response.raw_content);
            let mut fm = serde_json::Map::new();
            if let Some(obj) = response.json["frontmatter"].as_object() {
                for (k, v) in obj {
                    if let Some(parsed) = parse_field(&page, v) { fm.insert(k.clone(), parsed); }
                }
            }
            if page.page == 1 {
                if let Some(emails) = extract_page_emails(&page) { fm.insert("emails".into(), emails); }
                let metadata_raw = page_result.blocks.iter()
                    .filter(|b| b.kind == "metadata" && !b.visible)
                    .flat_map(|b| b.source_text.lines()).map(str::trim)
                    .filter(|line| !line.is_empty() && !line.contains('@'))
                    .collect::<Vec<_>>().join("\n");
                if !metadata_raw.is_empty() {
                    fm.insert("page_metadata".into(), json!({ "raw": metadata_raw, "source_ids": [] }));
                }
            }
            (page_result, Value::Object(fm))
        });
    };
    while next < pending.len() && tasks.len() < concurrency.clamp(1, 50) {
        spawn(&mut tasks, pending[next].clone()); next += 1;
    }
    loop {
        if tasks.is_empty() && next >= pending.len() { break; }
        tokio::select! {
            Some(joined) = tasks.join_next(), if !tasks.is_empty() => {
                let (result, fm) = joined.map_err(|e| SikuError::PdfParse(format!("layout page task failed: {e}")))?;
                if let Some(obj) = fm.as_object() {
                    for (k, v) in obj {
                        let empty = frontmatter.get(k).map(|x| x.is_null()).unwrap_or(true);
                        if empty { frontmatter.insert(k.clone(), v.clone()); }
                    }
                }
                if result.error.is_none() { scope_done += 1; }
                result_pages.retain(|p| p.page != result.page);
                result_pages.push(result.clone());
                on_page(result, scope_done, scope_total, Value::Object(frontmatter.clone()));
                while next < pending.len() && tasks.len() < concurrency.clamp(1, 50) {
                    spawn(&mut tasks, pending[next].clone()); next += 1;
                }
            }
            Some((page, kind, content, elapsed)) = stream_rx.recv() => {
                on_stream(page, &kind, &content, elapsed);
            }
        }
    }
    while let Ok((page, kind, content, elapsed)) = stream_rx.try_recv() {
        on_stream(page, &kind, &content, elapsed);
    }
    result_pages.sort_by_key(|p| p.page);
    resolve_cross_page_links(&mut result_pages);
    let complete = result_pages.len() == pages.len() && result_pages.iter().all(|p| p.error.is_none());
    Ok(PaperLayout {
        paper_id: paper_id.to_string(), model: cfg.model.clone(),
        prompt_version: PROMPT_VERSION.to_string(), frontmatter: Value::Object(frontmatter),
        pages: result_pages, complete,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blank_frontmatter_shape_still_needs_repair() {
        let blank = serde_json::json!({
            "title": {"raw": "", "source_ids": []},
            "authors": {"raw": "", "source_ids": [], "values": []},
            "affiliations": {"raw": "", "source_ids": []},
            "keywords": {"raw": "", "source_ids": [], "values": []},
            "venue": {"raw": "", "source_ids": []},
            "doi": {"raw": "", "source_ids": []},
            "dates": {"raw": "", "source_ids": []},
        });
        assert!(frontmatter_needs_repair(&blank));
        let filled = serde_json::json!({
            "title": {"raw": "A title", "source_ids": ["p1-l1"]},
            "authors": {"raw": "A", "source_ids": [], "values": ["A"]},
            "affiliations": {"raw": "Uni", "source_ids": []},
            "keywords": {"raw": "k", "source_ids": [], "values": ["k"]},
            "venue": {"raw": "V", "source_ids": []},
            "doi": {"raw": "10/x", "source_ids": []},
            "dates": {"raw": "2026", "source_ids": []},
        });
        assert!(!frontmatter_needs_repair(&filled));
    }

    #[tokio::test]
    #[ignore = "requires LAYOUT_VLM_* env and network"]
    async fn demo_one_page_model_call() {
        let base_url = std::env::var("LAYOUT_VLM_BASE_URL").expect("LAYOUT_VLM_BASE_URL");
        let api_key = std::env::var("LAYOUT_VLM_API_KEY").expect("LAYOUT_VLM_API_KEY");
        let model = std::env::var("LAYOUT_VLM_MODEL").expect("LAYOUT_VLM_MODEL");
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..");
        let pdf = dir.join("demo0.pdf");
        if !pdf.exists() { return; }
        let pages = extract_layout_pages(&pdf).expect("layout pages");
        let page = &pages[0];
        let out = std::env::temp_dir().join("siku-layout-test");
        std::fs::create_dir_all(&out).unwrap();
        let png = out.join("page-001.png");
        crate::pdf::renderer::render_page_png(&pdf, 0, 150.0, &png).unwrap();
        let cfg = LayoutConfig { base_url, api_key, model, dpi: 150, max_tokens: 20000, proxy: None };
        let client = reqwest::Client::builder().timeout(std::time::Duration::from_secs(900)).build().unwrap();
        let (system, user) = prompt(page, None);
        let cancel = CancellationToken::new();
        let response = call_model(
            &client, &cfg, &png, &system, &user, 1, &cancel, &mut |_, _, _, _| {}
        ).await.expect("model");
        let result = reconcile_page(page, &response.json, &png, &out);
        assert!(!result.blocks.is_empty());
        assert!(result.blocks.iter().any(|b| b.visible));
        eprintln!("page blocks: {}", result.blocks.len());
    }
}

/// Prepare the per-page request bundle for an external chat model.
/// The page image, prompts and line source are written into `dest/page-XXX/`.
pub fn prepare_structure_input(
    pdf_path: &Path,
    pages: &[u16],
    parent: &Path,
    folder_name: &str,
    model_label: &str,
    strict_tails: Option<&std::collections::BTreeMap<u16, String>>,
) -> Result<(std::path::PathBuf, Vec<u16>)> {
    let all_pages = extract_layout_pages(pdf_path)?;
    let dest = parent.join(folder_name);
    std::fs::create_dir_all(&dest)?;
    let mut written = Vec::new();
    for page_num in pages {
        let Some(page) = all_pages.iter().find(|p| p.page == *page_num) else { continue };
        let dir = dest.join(format!("page-{:03}", page.page));
        std::fs::create_dir_all(&dir)?;
        let image = dir.join("page.png");
        crate::pdf::renderer::render_page_png(pdf_path, page.page - 1, 150.0, &image)?;
        let previous_tail = if let Some(tails) = strict_tails {
            tails.get(&page.page).cloned().unwrap_or_default()
        } else {
            all_pages.iter()
                .find(|p| p.page + 1 == page.page)
                .map(|p| p.lines.iter().rev().take(4).map(|l| l.text.as_str()).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join(" "))
                .unwrap_or_default()
        };
        let (system, user) = prompt(page, Some(&previous_tail));
        std::fs::write(
            dir.join("prompt.txt"),
            format!("=== SYSTEM PROMPT ===\n{system}\n\n=== USER PROMPT ===\n{user}\n"),
        )?;
        written.push(page.page);
    }
    let readme = format!(
        "识别请求使用说明\n\n1. 打开外部对话模型。\n2. 上传某一页目录中的 page.png。\n3. 打开同目录 prompt.txt，复制全部内容发送。\n4. 保存模型返回的 JSON。\n5. 回到思库，使用「导入识别结果」。\n\n注意：\n- 只需要 page.png 和 prompt.txt。\n- 一次建议一页，页数多时请分批，避免外部模型上下文不足。\n- 本次导出了 {} 页：{}。\n- 模型：{}\n- 页面图：150 DPI。\n",
        written.len(),
        written.iter().map(|p| format!("page-{p:03}")).collect::<Vec<_>>().join(", "),
        model_label,
    );
    std::fs::write(dest.join("README.txt"), readme)?;
    Ok((dest, written))
}
/// Reconcile one externally produced page response against the local source
/// lines. The external model never gets to replace local text truth.
pub fn import_structure_page(
    pdf_path: &Path,
    page_num: u16,
    data: &Value,
    out_dir: &Path,
) -> Result<LayoutPageResult> {
    let pages = extract_layout_pages(pdf_path)?;
    let page = pages.iter().find(|p| p.page == page_num)
        .ok_or_else(|| SikuError::PdfParse(format!("page {page_num} not found")))?;
    let image = out_dir.join(format!("page-{page_num:03}.png"));
    crate::pdf::renderer::render_page_png(pdf_path, page_num - 1, 150.0, &image)?;
    Ok(reconcile_page(page, data, &image, out_dir))
}
