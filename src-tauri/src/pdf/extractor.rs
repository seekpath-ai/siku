use std::path::Path;

use crate::core::error::{Result, SikuError};

/// Bump whenever line extraction / bbox semantics change. Every derived cache
/// (paragraphs, AI layout source hash, chunks on rebuild) must use this.
pub const PDF_EXTRACT_VERSION: u32 = 2;

/// Extracted text from a single page of a PDF.
#[derive(Debug, Clone)]
pub struct PageText {
    pub page: u16,
    /// Last page represented by this text. None means `page`.
    pub page_end: Option<u16>,
    pub text: String,
}

/// One paragraph anchored to its page region — the dual-pane (PDF ↔
/// Markdown) view renders these and hit-tests clicks against `bbox`.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct AnchoredParagraph {
    pub page: u16,
    /// [x0, y0(bottom), x1, y1(top)] in PDF points (y grows upward from the
    /// bottom-left page corner).
    pub bbox: Option<[f32; 4]>,
    pub text: String,
}

/// One visual line for the AI layout pipeline. Unlike `AnchoredParagraph`,
/// this preserves the line granularity needed to split over-merged paragraphs.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct LayoutLine {
    pub page: u16,
    /// [x0, y0(bottom), x1, y1(top)] in display-frame PDF points (y-up).
    pub bbox: [f32; 4],
    pub text: String,
    pub font_size: f32,
}

/// One PDF page with line-level text and page dimensions for a vision model.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct LayoutPage {
    pub page: u16,
    pub width: f32,
    pub height: f32,
    pub lines: Vec<LayoutLine>,
    /// Placement boxes of raster images on this page (display-frame, y-up).
    #[serde(default)]
    pub images: Vec<[f32; 4]>,
    /// Placement boxes of vector paths/shading/XObject forms (display-frame).
    #[serde(default)]
    pub vectors: Vec<[f32; 4]>,
}

/// One line of the canonical per-page line source. All higher-level views
/// (text, paragraphs, AI layout, figures) derive from this so a PDF is loaded
/// and its characters traversed once per paper.
#[derive(Debug, Clone)]
pub struct SourceLine {
    pub text: String,
    pub bbox: [f32; 4],
    pub font_size: f32,
    pub x_start: f32,
    pub x_end: f32,
    pub baseline_y: f32,
}

#[derive(Debug, Clone)]
pub struct PageLineSource {
    pub page: u16,
    pub width: f32,
    pub height: f32,
    pub lines: Vec<SourceLine>,
    pub images: Vec<[f32; 4]>,
    pub vectors: Vec<[f32; 4]>,
}

/// Small process-local cache. A reader session calls extract_text,
/// extract_paragraphs and extract_layout_pages close together; without this
/// each call re-opened the PDF and re-walked every character (while holding
/// the process-wide PDFium lock). Bounded so a large library cannot pin all
/// line sources in memory.
fn line_cache() -> &'static std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, CachedLines>> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, CachedLines>>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

struct CachedLines {
    size: u64,
    modified: Option<std::time::SystemTime>,
    pages: std::sync::Arc<Vec<PageLineSource>>,
}

pub(crate) fn line_to_geo(line: &SourceLine) -> crate::pdf::paragraphs::GeoLine {
    crate::pdf::paragraphs::GeoLine {
        text: line.text.clone(),
        x_start: line.x_start,
        x_end: line.x_end,
        baseline_y: line.baseline_y,
        font_size: line.font_size,
    }
}

/// Canonical per-page line extraction. This is the only function that loads
/// the PDF for text/layout work; callers derive their projections from it.
pub fn extract_line_sources(path: &Path) -> Result<std::sync::Arc<Vec<PageLineSource>>> {
    let meta = std::fs::metadata(path)
        .map_err(|e| SikuError::Io(e))?;
    let size = meta.len();
    let modified = meta.modified().ok();
    let key = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if let Ok(cache) = line_cache().lock() {
        if let Some(hit) = cache.get(&key) {
            if hit.size == size && hit.modified == modified {
                return Ok(hit.pages.clone());
            }
        }
    }

    let _pdfium = crate::pdf::bindings::pdfium_guard();
    let pdfium = crate::pdf::bindings::pdfium().map_err(|e| {
        SikuError::PdfParse(format!("PDF 引擎不可用（pdfium 加载失败）: {e}"))
    })?;
    let doc = pdfium
        .load_pdf_from_file(path, None)
        .map_err(|e| SikuError::PdfParse(format!("failed to load PDF: {e}")))?;
    let mut pages = Vec::new();
    for (index, page) in doc.pages().iter().enumerate() {
        let page_no = (index + 1) as u16;
        let width = page.width().value;
        let height = page.height().value;
        let Ok(text_page) = page.text() else { continue };
        let rotation = crate::pdf::paragraphs::PageRotation::from_pdfium(
            page.rotation()
                .unwrap_or(pdfium_render::prelude::PdfPageRenderRotation::None),
        );
        let (images, vectors) = crate::pdf::figures::page_object_boxes(
            &page, width, height, rotation,
        );
        let lines: Vec<SourceLine> = crate::pdf::paragraphs::pdfium_lines(&text_page, width, height, rotation)
            .into_iter()
            .filter_map(|line| {
                let text = line.text.trim().to_string();
                if text.is_empty() {
                    return None;
                }
                Some(SourceLine {
                    bbox: line_bbox(&line),
                    text,
                    font_size: line.font_size,
                    x_start: line.x_start,
                    x_end: line.x_end,
                    baseline_y: line.baseline_y,
                })
            })
            .collect();
        let max_line_width = lines
            .iter()
            .map(|line| line.bbox[2] - line.bbox[0])
            .fold(0.0f32, f32::max);
        let wide_lines = lines
            .iter()
            .filter(|line| line.bbox[2] - line.bbox[0] > width * 0.6)
            .count();
        tracing::debug!(
            page = page_no,
            page_width = width,
            lines = lines.len(),
            wide_lines,
            max_line_width,
            images = images.len(),
            vectors = vectors.len(),
            "line source extracted"
        );
        pages.push(PageLineSource { page: page_no, width, height, lines, images, vectors });
    }
    let pages = std::sync::Arc::new(pages);
    if let Ok(mut cache) = line_cache().lock() {
        if cache.len() >= 6 {
            if let Some(first) = cache.keys().next().cloned() { cache.remove(&first); }
        }
        cache.insert(key, CachedLines { size, modified, pages: pages.clone() });
    }
    Ok(pages)
}

fn text_from_sources(pages: &[PageLineSource]) -> Vec<PageText> {
    pages.iter().filter_map(|page| {
        let groups = crate::pdf::paragraphs::group_paragraphs(
            &page.lines.iter().map(line_to_geo).collect::<Vec<_>>(),
        );
        let text = groups.iter()
            .map(|group| crate::pdf::paragraphs::line_segments(group).0)
            .collect::<Vec<_>>()
            .join("\n\n");
        let text = text.trim().to_string();
        (!text.is_empty()).then_some(PageText { page: page.page, page_end: None, text })
    }).collect()
}

fn paragraphs_from_sources(pages: &[PageLineSource]) -> Vec<AnchoredParagraph> {
    let mut out = Vec::new();
    for page in pages {
        let geo: Vec<_> = page.lines.iter().map(line_to_geo).collect();
        for group in crate::pdf::paragraphs::group_paragraphs(&geo) {
            if let Some(paragraph) = anchor_paragraph(page.page, &group) {
                out.push(paragraph);
            }
        }
    }
    out
}

fn layout_pages_from_sources(pages: &[PageLineSource]) -> Vec<LayoutPage> {
    pages.iter().filter_map(|page| {
        let lines = page.lines.iter().map(|line| LayoutLine {
            page: page.page,
            bbox: line.bbox,
            text: line.text.clone(),
            font_size: line.font_size,
        }).collect::<Vec<_>>();
        (!lines.is_empty()).then_some(LayoutPage {
            page: page.page,
            width: page.width,
            height: page.height,
            lines,
            images: page.images.clone(),
            vectors: page.vectors.clone(),
        })
    }).collect()
}

/// Bbox of one geometric line, in display-frame PDF points (y-up). Same padding
/// the paragraph box uses, so a line box never sticks out of its paragraph.
pub fn line_bbox(line: &crate::pdf::paragraphs::GeoLine) -> [f32; 4] {
    [
        line.x_start,
        line.baseline_y - line.font_size * 0.35,
        line.x_end,
        line.baseline_y + line.font_size * 1.1,
    ]
}

/// Anchor one paragraph (its lines) for the dual-pane view. `None` when the
/// paragraph has no visible text. Also used by `figures` to anchor captions.
pub(crate) fn anchor_paragraph(
    page: u16,
    para: &[crate::pdf::paragraphs::GeoLine],
) -> Option<AnchoredParagraph> {
    // The paragraph's own text: its lines joined with the word-space and
    // de-hyphenation rules (see `line_segments`). Line structure is not exposed
    // — the dual-pane view compares paragraphs, and the chunker only needs the
    // paragraph breaks.
    let (text, _lengths) = crate::pdf::paragraphs::line_segments(para);
    if text.trim().is_empty() {
        return None;
    }
    let boxes: Vec<[f32; 4]> = para.iter().map(line_bbox).collect();
    let x0 = boxes.iter().map(|b| b[0]).fold(f32::MAX, f32::min);
    let x1 = boxes.iter().map(|b| b[2]).fold(0.0f32, f32::max);
    let y0 = boxes.iter().map(|b| b[1]).fold(f32::MAX, f32::min);
    let y1 = boxes.iter().map(|b| b[3]).fold(0.0f32, f32::max);
    Some(AnchoredParagraph {
        page,
        bbox: Some([x0, y0, x1, y1]),
        text,
    })
}

/// Extract anchored paragraphs for the dual-pane view.
pub fn extract_paragraphs(path: &Path) -> Result<Vec<AnchoredParagraph>> {
    Ok(paragraphs_from_sources(&extract_line_sources(path)?))
}

/// Extract line-level layout data for the AI layout pipeline.
pub fn extract_layout_pages(path: &Path) -> Result<Vec<LayoutPage>> {
    let pages = layout_pages_from_sources(&extract_line_sources(path)?);
    if pages.is_empty() {
        return Err(SikuError::PdfParse(
            "no line-level text extracted from PDF".to_string(),
        ));
    }
    Ok(pages)
}

/// Extract text from all pages of a PDF file.
pub fn extract_text(path: &Path) -> Result<Vec<PageText>> {
    Ok(text_from_sources(&extract_line_sources(path)?))
}

#[cfg(test)]
mod layout_tests {
    use super::extract_layout_pages;

    #[test]
    fn demo_layout_lines_are_anchored() {
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..");
        let pdf = dir.join("demo0.pdf");
        if !pdf.exists() {
            println!("[layout] SKIPPED: demo0.pdf not found");
            return;
        }
        let pages = extract_layout_pages(&pdf).expect("line layout");
        assert_eq!(pages.len(), 17, "demo0 page count");
        let first = &pages[0];
        assert_eq!(first.page, 1);
        assert!(first.width > 0.0 && first.height > 0.0);
        assert!(!first.lines.is_empty(), "page 1 should have text lines");
        assert!(first.lines.iter().all(|line| line.bbox[2] >= line.bbox[0]));
        assert!(first.lines.iter().any(|line| line.text.contains("Introduction")));
    }
}
