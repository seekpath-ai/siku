use std::path::PathBuf;
use async_trait::async_trait;
use sqlx::SqlitePool;
use crate::ai::agent::tool_registry::{Tool, ToolParameter};
use crate::core::{bibtex, collection_service};

pub struct PaperImportTool {
    db: SqlitePool,
    app_data_dir: PathBuf,
}

impl PaperImportTool {
    pub fn new(db: SqlitePool, app_data_dir: PathBuf) -> Self { Self { db, app_data_dir } }
}

#[async_trait]
impl Tool for PaperImportTool {
    fn name(&self) -> &str { "paper_import" }

    fn description(&self) -> &str {
        "Import a paper from a local PDF path. Optionally apply metadata from a standard BibTeX file and add the paper to one or more library collections (missing collections are created). Requires approval."
    }

    fn parameters(&self) -> Vec<ToolParameter> {
        vec![
            ToolParameter {
                name: "file_path".into(),
                param_type: "string".into(),
                description: "Absolute path to the PDF file on the local filesystem".into(),
                required: true,
            },
            ToolParameter {
                name: "metadata_path".into(),
                param_type: "string".into(),
                description: "Optional absolute path to a standard .bib BibTeX file. Its fields override PDF-extracted metadata; missing fields keep the extracted values.".into(),
                required: false,
            },
            ToolParameter {
                name: "metadata_key".into(),
                param_type: "string".into(),
                description: "BibTeX citation key to select when metadata_path contains multiple entries. Required for multi-entry files; ignored for single-entry files.".into(),
                required: false,
            },
            ToolParameter {
                name: "collect".into(),
                param_type: "array".into(),
                description: "Optional collection name(s). Each is matched case-insensitively at the top level and created if missing, then the paper is added to it. A single string is also accepted.".into(),
                required: false,
            },
        ]
    }

    async fn execute(&self, args: serde_json::Value) -> Result<String, String> {
        let file_path = args["file_path"].as_str().ok_or("file_path required")?;
        let normalized = super::path::normalize_msys_drive(file_path);
        let path = std::path::Path::new(normalized.as_ref());
        if !path.exists() {
            return Ok(format!("File not found: {file_path}"));
        }

        let metadata_key = args["metadata_key"].as_str().map(str::trim).filter(|s| !s.is_empty());
        let mut selected_entry: Option<bibtex::BibtexEntry> = None;
        let mut metadata_text: Option<String> = None;
        if let Some(metadata_path) = args["metadata_path"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
            let metadata_norm = super::path::normalize_msys_drive(metadata_path);
            let metadata_file = std::path::Path::new(metadata_norm.as_ref());
            if !metadata_file.is_file() {
                return Err(format!("metadata file not found: {metadata_path}"));
            }
            let meta = std::fs::metadata(metadata_file).map_err(|e| format!("metadata stat failed: {e}"))?;
            if meta.len() > 1024 * 1024 {
                return Err("metadata file is larger than 1 MB".to_string());
            }
            let text = std::fs::read_to_string(metadata_file)
                .map_err(|e| format!("metadata read failed: {e}"))?;
            let entries = bibtex::parse_bibtex(&text);
            if entries.is_empty() {
                return Err("no valid BibTeX entry found".to_string());
            }
            let entry = if let Some(key) = metadata_key {
                let found = entries.into_iter().find(|e| e.cite_key == key);
                found.ok_or_else(|| format!("metadata_key not found in BibTeX file: {key}"))?
            } else if entries.len() == 1 {
                entries.into_iter().next().unwrap()
            } else {
                let keys = entries.iter().map(|e| e.cite_key.as_str()).collect::<Vec<_>>().join(", ");
                return Err(format!(
                    "BibTeX file has {} entries; pass metadata_key to choose one ({keys})",
                    entries.len()
                ));
            };
            selected_entry = Some(entry);
            metadata_text = Some(text);
        } else if metadata_key.is_some() {
            return Err("metadata_key requires metadata_path".to_string());
        }

        let mut paper = crate::core::paper_service::import_paper(
            &self.db, &self.app_data_dir, path,
        ).await.map_err(|e| format!("Failed to import paper: {e}"))?;

        let mut metadata_applied = false;
        if let Some(entry) = &selected_entry {
            let input = bibtex::to_paper_input(entry, &paper);
            paper = crate::core::paper_service::update_paper(&self.db, &paper.id, input)
                .await.map_err(|e| format!("paper imported, but BibTeX metadata update failed: {e}"))?;
            let now = crate::core::time::now_iso();
            sqlx::query(
                "UPDATE papers SET citation_key = ?, bibtex = ?, updated_at = ? WHERE id = ?",
            )
            .bind(&entry.cite_key)
            .bind(metadata_text.as_deref().unwrap_or(""))
            .bind(&now)
            .bind(&paper.id)
            .execute(&self.db)
            .await
            .map_err(|e| format!("paper imported, but BibTeX metadata persistence failed: {e}"))?;
            paper = crate::core::paper_service::get_paper(&self.db, &paper.id)
                .await.map_err(|e| e.to_string())?;
            metadata_applied = true;
        }

        let collect = collect_names(args.get("collect"));
        let mut collections: Vec<String> = Vec::new();
        let mut collection_errors: Vec<String> = Vec::new();
        for name in collect {
            match collection_service::find_or_create_collection(&self.db, &name, None).await {
                Ok(collection) => {
                    match collection_service::add_papers_to_collection(
                        &self.db, &collection.id, &[paper.id.clone()],
                    ).await {
                        Ok(()) => collections.push(collection.name),
                        Err(e) => collection_errors.push(format!("{name}: {e}")),
                    }
                }
                Err(e) => collection_errors.push(format!("{name}: {e}")),
            }
        }

        let mut out = format!(
            "Successfully imported: **{}** ({})\nAuthors: {}\nPages: {}\nPaper ID: {}",
            paper.title,
            paper.year.unwrap_or(0),
            paper.authors,
            paper.page_count.unwrap_or(0),
            paper.id,
        );
        if metadata_applied {
            let key = selected_entry.as_ref().map(|e| e.cite_key.as_str()).unwrap_or("");
            out.push_str(&format!("\nBibTeX metadata applied (citation key: {key})"));
        }
        if !collections.is_empty() {
            out.push_str(&format!("\nCollections: {}", collections.join(", ")));
        }
        if !collection_errors.is_empty() {
            out.push_str(&format!("\nCollection warnings: {}", collection_errors.join("; ")));
        }
        Ok(out)
    }
}

fn collect_names(value: Option<&serde_json::Value>) -> Vec<String> {
    match value {
        Some(serde_json::Value::String(s)) => {
            let s = s.trim();
            if s.is_empty() { Vec::new() } else { vec![s.to_string()] }
        }
        Some(serde_json::Value::Array(items)) => items.iter()
            .filter_map(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect(),
        _ => Vec::new(),
    }
}
