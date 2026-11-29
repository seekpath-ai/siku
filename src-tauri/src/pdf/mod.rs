//! PDF 栈分工（2026-11 减法评审结论，职责固定）：
//! - **pdfium**（bindings，三平台随包分发于 `bin/`）：正文/段落/渲染主引擎；
//!   进程级全局锁 `pdfium_guard`，非线程安全。
//! - **lopdf**（仅 parser.rs）：元数据（title/author/XMP）提取，容忍 pdfium
//!   无法打开的畸形 PDF。
//!
//! PDFium 是必需引擎；加载失败会明确报错，不再静默降级为纯文本模式。

pub mod bindings;
pub mod chunker;
pub mod extractor;
pub mod layout;
pub mod figure_layout;
pub mod figures;
pub mod paragraphs;
pub mod parser;
pub mod renderer;

/// Corpus-level regression checks (skipped when the demo PDFs are absent).
#[cfg(test)]
mod corpus_regression;
