use async_trait::async_trait;
use sqlx::SqlitePool;
use crate::ai::agent::tool_registry::{Tool, ToolParameter};

pub struct NoteReadTool {
    db: SqlitePool,
}

impl NoteReadTool {
    pub fn new(db: SqlitePool) -> Self { Self { db } }
}

#[async_trait]
impl Tool for NoteReadTool {
    fn name(&self) -> &str { "note_read" }

    fn readonly(&self) -> bool { true }

    fn description(&self) -> &str {
        "Read a note by ID or search notes by title/content (full-text). With note_id, returns metadata and the note body; long notes are truncated with a continuation hint. Otherwise searches notes and returns id, title, folder/parent, paper, tags and updated_at; filter with parent_id, paper_id or tag, and page with offset/limit."
    }

    fn parameters(&self) -> Vec<ToolParameter> {
        vec![
            ToolParameter {
                name: "note_id".into(), param_type: "string".into(),
                description: "Optional UUID of a specific note to read".into(), required: false,
            },
            ToolParameter {
                name: "offset_chars".into(), param_type: "integer".into(),
                description: "Character offset into the note body when reading by note_id (default 0). Use the value from a truncation hint to continue reading a long note.".into(), required: false,
            },
            ToolParameter {
                name: "search".into(), param_type: "string".into(),
                description: "Search term to find notes (if note_id not provided)".into(), required: false,
            },
            ToolParameter {
                name: "parent_id".into(), param_type: "string".into(),
                description: "Only notes directly under this folder id".into(), required: false,
            },
            ToolParameter {
                name: "paper_id".into(), param_type: "string".into(),
                description: "Only notes linked to this paper id".into(), required: false,
            },
            ToolParameter {
                name: "tag".into(), param_type: "string".into(),
                description: "Only notes containing this tag (exact tag name)".into(), required: false,
            },
            ToolParameter {
                name: "limit".into(), param_type: "integer".into(),
                description: "Maximum results (default 10, max 50)".into(), required: false,
            },
            ToolParameter {
                name: "offset".into(), param_type: "integer".into(),
                description: "Number of results to skip (default 0)".into(), required: false,
            },
        ]
    }

    async fn execute(&self, args: serde_json::Value) -> Result<String, String> {
        if let Some(id) = args["note_id"].as_str() {
            // Privacy lock: the agent must never read locked notes (the lock
            // is a UI gate, but the agent context would leak the content).
            // Returned as a normal tool result so the agent loop keeps going.
            if crate::core::note_service::is_note_effectively_locked(&self.db, id).await? {
                return Ok("该笔记已锁定，无法读取".to_string());
            }
            let note = sqlx::query_as::<_, crate::core::models::Note>(
                "SELECT * FROM notes WHERE id = ?"
            ).bind(id).fetch_optional(&self.db).await
                .map_err(|e| format!("db error: {e}"))?
                .ok_or("note not found")?;

            // Reading by id returns the note body itself, not a search
            // preview — floor the cap at 8000 chars so the (small) search
            // preview setting can't cut off legitimate full-content reads.
            // Long notes stay fully reachable via offset_chars pagination.
            let limit = (crate::core::settings_service::cached_settings()
                .tool_note_read_max_chars
                .max(1) as usize)
                .max(8000);
            let offset = (args["offset_chars"].as_u64().unwrap_or(0) as usize)
                .min(note.content.chars().count());
            let total = note.content.chars().count();
            let body: String = note.content.chars().skip(offset).take(limit).collect();
            let end = offset + body.chars().count();
            let mut out = format!(
                "**{}**\n\n- id: {}\n- parent_id: {}\n- paper_id: {}\n- vault_id: {}\n- updated_at: {}\n- tags: {}\n- aliases: {}\n\n",
                note.title,
                note.id,
                note.parent_id.as_deref().unwrap_or("(root)"),
                note.paper_id.as_deref().unwrap_or("—"),
                note.vault_id,
                note.updated_at,
                note.tags,
                note.aliases,
            );
            if offset > 0 {
                out.push_str(&format!("(from char {offset})\n"));
            }
            out.push_str(&body);
            if end < total {
                out.push_str(&format!(
                    "\n(truncated at char {end} of {total} — call again with offset_chars={end} to continue reading)"
                ));
            }
            return Ok(out);
        }

        // Search (full-text, LIKE fallback). Metadata filters apply to both
        // branches; the count query makes offset/has_more honest.
        let search = args["search"].as_str().unwrap_or("");
        let parent_id = args["parent_id"].as_str().filter(|s| !s.trim().is_empty());
        let paper_id = args["paper_id"].as_str().filter(|s| !s.trim().is_empty());
        let tag = args["tag"].as_str().filter(|s| !s.trim().is_empty());
        let limit = args["limit"].as_u64().unwrap_or(10).min(50) as i64;
        let offset = args["offset"].as_u64().unwrap_or(0) as i64;

        // Locked notes never reach the agent (no unlocked_ids concept here).
        let vault_id = crate::core::vault_service::get_current_vault_id(&self.db).await?;
        let locked = crate::core::note_service::effective_locked_ids(&self.db, &vault_id).await?;

        let mut filter_sql = String::new();
        let mut filter_params: Vec<String> = Vec::new();
        if let Some(parent_id) = parent_id {
            filter_sql.push_str(" AND n.parent_id = ?");
            filter_params.push(parent_id.to_string());
        }
        if let Some(paper_id) = paper_id {
            filter_sql.push_str(" AND n.paper_id = ?");
            filter_params.push(paper_id.to_string());
        }
        if let Some(tag) = tag {
            filter_sql.push_str(" AND n.tags LIKE ?");
            filter_params.push(format!("%\"{}\"%", tag.replace('"', "\\\"")));
        }
        let lock_sql = crate::core::note_service::not_in_clause("n", &locked);

        let (notes, total): (Vec<crate::core::models::Note>, i64) =
            if search.trim().is_empty() {
                let where_sql = format!(" WHERE 1=1{filter_sql}{lock_sql}");
                let count_sql = format!("SELECT COUNT(*) FROM notes n{where_sql}");
                let mut count_q = sqlx::query_scalar::<_, i64>(&count_sql);
                for p in &filter_params {
                    count_q = count_q.bind(p);
                }
                for id in &locked {
                    count_q = count_q.bind(id);
                }
                let total = count_q.fetch_one(&self.db).await.map_err(|e| format!("db: {e}"))?;

                let rows_sql = format!(
                    "SELECT n.* FROM notes n{where_sql} ORDER BY n.updated_at DESC LIMIT ? OFFSET ?"
                );
                let mut rows_q = sqlx::query_as::<_, crate::core::models::Note>(&rows_sql);
                for p in &filter_params {
                    rows_q = rows_q.bind(p);
                }
                for id in &locked {
                    rows_q = rows_q.bind(id);
                }
                let rows = rows_q
                    .bind(limit)
                    .bind(offset)
                    .fetch_all(&self.db)
                    .await
                    .map_err(|e| format!("db: {e}"))?;
                (rows, total)
            } else {
                let match_expr = crate::core::fts::prefix_match_expr(search, " ");
                let where_sql = format!(" WHERE notes_fts MATCH ?{filter_sql}{lock_sql}");
                let count_sql = format!(
                    "SELECT COUNT(*) FROM notes_fts f JOIN notes n ON n.rowid = f.rowid{where_sql}"
                );
                let rows_sql = format!(
                    "SELECT n.* FROM notes_fts f JOIN notes n ON n.rowid = f.rowid{where_sql} \
                     ORDER BY bm25(notes_fts) LIMIT ? OFFSET ?"
                );

                let fts_count = async {
                    let mut q = sqlx::query_scalar::<_, i64>(&count_sql).bind(&match_expr);
                    for p in &filter_params {
                        q = q.bind(p);
                    }
                    for id in &locked {
                        q = q.bind(id);
                    }
                    q.fetch_one(&self.db).await
                }
                .await;
                let fts_rows = async {
                    let mut q = sqlx::query_as::<_, crate::core::models::Note>(&rows_sql)
                        .bind(&match_expr);
                    for p in &filter_params {
                        q = q.bind(p);
                    }
                    for id in &locked {
                        q = q.bind(id);
                    }
                    q.bind(limit).bind(offset).fetch_all(&self.db).await
                }
                .await;

                match (fts_count, fts_rows) {
                    (Ok(total), Ok(rows)) => (rows, total),
                    _ => {
                        let pattern = format!("%{}%", search);
                        let where_like = format!(
                            " WHERE (n.title LIKE ? OR n.content_plain LIKE ?){filter_sql}{lock_sql}"
                        );
                        let count_sql = format!("SELECT COUNT(*) FROM notes n{where_like}");
                        let mut count_q = sqlx::query_scalar::<_, i64>(&count_sql)
                            .bind(&pattern)
                            .bind(&pattern);
                        for p in &filter_params {
                            count_q = count_q.bind(p);
                        }
                        for id in &locked {
                            count_q = count_q.bind(id);
                        }
                        let total = count_q.fetch_one(&self.db).await.map_err(|e| format!("db: {e}"))?;

                        let rows_sql = format!(
                            "SELECT n.* FROM notes n{where_like} ORDER BY n.updated_at DESC LIMIT ? OFFSET ?"
                        );
                        let mut rows_q = sqlx::query_as::<_, crate::core::models::Note>(&rows_sql)
                            .bind(&pattern)
                            .bind(&pattern);
                        for p in &filter_params {
                            rows_q = rows_q.bind(p);
                        }
                        for id in &locked {
                            rows_q = rows_q.bind(id);
                        }
                        let rows = rows_q
                            .bind(limit)
                            .bind(offset)
                            .fetch_all(&self.db)
                            .await
                            .map_err(|e| format!("db: {e}"))?;
                        (rows, total)
                    }
                }
            };

        if total == 0 {
            return Ok("No notes found.".to_string());
        }
        if notes.is_empty() {
            return Ok(format!(
                "No notes at offset {offset}; total matches: {total}."
            ));
        }

        let preview_limit = crate::core::settings_service::cached_settings()
            .tool_note_read_max_chars
            .max(1) as usize;
        let from = offset + 1;
        let to = offset + notes.len() as i64;
        let mut out = notes
            .iter()
            .map(|note| {
                let kind = if note.is_folder == 1 { "folder" } else { "note" };
                let mut meta = format!(
                    "- **{}** (id: {}, {kind}, updated: {})",
                    note.title.replace(['\n', '\r'], " "),
                    note.id,
                    note.updated_at
                );
                if let Some(parent) = &note.parent_id {
                    meta.push_str(&format!(", parent_id: {parent}"));
                }
                if let Some(paper) = &note.paper_id {
                    meta.push_str(&format!(", paper_id: {paper}"));
                }
                if note.tags != "[]" && !note.tags.is_empty() {
                    meta.push_str(&format!(", tags: {}", note.tags.replace(['\n', '\r'], " ")));
                }
                meta.push_str("\n  ");
                meta.push_str(&note.content_plain.chars().take(preview_limit).collect::<String>());
                meta
            })
            .collect::<Vec<_>>()
            .join("\n\n");
        out.push_str(&format!(
            "\n\nShowing {from}–{to} of {total} matching note(s)."
        ));
        if to < total {
            out.push_str(&format!(" Use offset={to} to see more."));
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn test_db(name: &str) -> (tempfile::TempDir, sqlx::SqlitePool) {
        let dir = tempfile::tempdir().unwrap();
        let db = crate::core::db::tests::connect_with_crsqlite(&dir.path().join(name))
            .await
            .unwrap();
        sqlx::query(crate::core::db::SCHEMA_INIT_SQL)
            .execute(&db)
            .await
            .unwrap();
        crate::core::db::register_crr_tables(&db, crate::core::db::CORE_SYNC_TABLES)
            .await
            .unwrap();
        (dir, db)
    }

    #[tokio::test]
    async fn read_metadata_and_search_filters() {
        let (_dir, db) = test_db("note-read.db").await;
        let vault = crate::core::db::DEFAULT_VAULT_ID;
        let folder = crate::core::note_service::create_note(
            &db, "Folder", "", None, None, vault, true,
        )
        .await
        .unwrap();
        let child = crate::core::note_service::create_note(
            &db, "Child", "child body", None, Some(&folder.id), vault, false,
        )
        .await
        .unwrap();
        sqlx::query("UPDATE notes SET tags = '[\"alpha\"]' WHERE id = ?")
            .bind(&child.id)
            .execute(&db)
            .await
            .unwrap();
        let root = crate::core::note_service::create_note(
            &db, "Root", "root body", None, None, vault, false,
        )
        .await
        .unwrap();
        let tool = NoteReadTool::new(db.clone());

        let by_id = tool
            .execute(serde_json::json!({ "note_id": child.id }))
            .await
            .unwrap();
        assert!(by_id.contains(&child.id), "{by_id}");
        assert!(by_id.contains(&folder.id), "{by_id}");
        assert!(by_id.contains("alpha"), "{by_id}");

        let under_folder = tool
            .execute(serde_json::json!({ "parent_id": folder.id }))
            .await
            .unwrap();
        assert!(under_folder.contains("Child"), "{under_folder}");
        assert!(!under_folder.contains(&root.id), "{under_folder}");

        let by_tag = tool
            .execute(serde_json::json!({ "tag": "alpha" }))
            .await
            .unwrap();
        assert!(by_tag.contains(&child.id), "{by_tag}");
        assert!(!by_tag.contains(&root.id), "{by_tag}");

        let page = tool
            .execute(serde_json::json!({ "search": "body", "limit": 1, "offset": 0 }))
            .await
            .unwrap();
        assert!(page.contains("of 2 matching note(s)"), "{page}");
        assert!(page.contains("Use offset=1"), "{page}");

        sqlx::query("SELECT crsql_finalize()").execute(&db).await.unwrap();
        db.close().await;
    }
}
