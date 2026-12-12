use async_trait::async_trait;
use sqlx::SqlitePool;

use crate::ai::agent::tool_registry::{Tool, ToolParameter};
use crate::core::note_service::{effective_locked_ids, not_in_clause};

/// List one level of the note tree. The agent needs folder ids before it can
/// use note_write(parent_id=…) or note_move; a full-text search is not a
/// directory browser. Kept read-only so it is auto-approved.
pub struct NoteListTool {
    db: SqlitePool,
}

impl NoteListTool {
    pub fn new(db: SqlitePool) -> Self {
        Self { db }
    }
}

fn one_line(s: &str) -> String {
    s.replace(['\n', '\r'], " ")
}

#[async_trait]
impl Tool for NoteListTool {
    fn name(&self) -> &str {
        "note_list"
    }

    fn description(&self) -> &str {
        "List direct children (folders and notes) of a note folder, or of the vault root when parent_id is omitted. Returns ids, parent_id, is_folder, updated_at, tags and paper_id — use it to discover folder ids for note_write(parent_id=…) and note_move. Read-only, auto-approved."
    }

    fn readonly(&self) -> bool {
        true
    }

    fn parameters(&self) -> Vec<ToolParameter> {
        vec![
            ToolParameter {
                name: "parent_id".into(),
                param_type: "string".into(),
                description: "Folder UUID whose direct children to list; omit for the vault root".into(),
                required: false,
            },
            ToolParameter {
                name: "include_folders".into(),
                param_type: "boolean".into(),
                description: "Include folder entries (default true); false lists only notes".into(),
                required: false,
            },
            ToolParameter {
                name: "limit".into(),
                param_type: "integer".into(),
                description: "Maximum entries (default 50, max 200)".into(),
                required: false,
            },
            ToolParameter {
                name: "offset".into(),
                param_type: "integer".into(),
                description: "Number of entries to skip (default 0)".into(),
                required: false,
            },
        ]
    }

    async fn execute(&self, args: serde_json::Value) -> Result<String, String> {
        let parent_id = args["parent_id"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let include_folders = args["include_folders"].as_bool().unwrap_or(true);
        let limit = args["limit"].as_u64().unwrap_or(50).clamp(1, 200) as i64;
        let offset = args["offset"].as_u64().unwrap_or(0) as i64;
        let vault_id = crate::core::vault_service::get_current_vault_id(&self.db).await?;

        if parent_id.is_some() {
            crate::core::note_service::validate_note_parent(
                &self.db,
                &vault_id,
                None,
                parent_id,
                true,
                true,
            )
            .await?;
        }
        let locked = effective_locked_ids(&self.db, &vault_id).await?;

        let mut where_sql = String::from(" WHERE vault_id = ?");
        if parent_id.is_some() {
            where_sql.push_str(" AND parent_id = ?");
        } else {
            where_sql.push_str(" AND parent_id IS NULL");
        }
        if !include_folders {
            where_sql.push_str(" AND is_folder = 0");
        }
        where_sql.push_str(&not_in_clause("notes", &locked));

        let count_sql = format!("SELECT COUNT(*) FROM notes{where_sql}");
        let mut count_q = sqlx::query_scalar::<_, i64>(&count_sql).bind(&vault_id);
        if let Some(parent_id) = parent_id {
            count_q = count_q.bind(parent_id);
        }
        for id in &locked {
            count_q = count_q.bind(id);
        }
        let total = count_q.fetch_one(&self.db).await.map_err(|e| format!("db: {e}"))?;

        let rows_sql = format!(
            "SELECT * FROM notes{where_sql} \
             ORDER BY is_folder DESC, sort_order ASC, title COLLATE NOCASE ASC LIMIT ? OFFSET ?"
        );
        let mut rows_q = sqlx::query_as::<_, crate::core::models::Note>(&rows_sql).bind(&vault_id);
        if let Some(parent_id) = parent_id {
            rows_q = rows_q.bind(parent_id);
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

        let scope = parent_id
            .map(|p| format!("folder {p}"))
            .unwrap_or_else(|| "vault root".to_string());
        if rows.is_empty() {
            return Ok(format!("No items under {scope} (total: {total})."));
        }

        let mut out = String::new();
        for note in &rows {
            let kind = if note.is_folder == 1 { "folder" } else { "note" };
            out.push_str(&format!(
                "- [{kind}] **{}** (id: {}) updated: {}",
                one_line(&note.title),
                note.id,
                note.updated_at
            ));
            if let Some(parent) = &note.parent_id {
                out.push_str(&format!(" parent_id: {parent}"));
            }
            if let Some(paper) = &note.paper_id {
                out.push_str(&format!(" paper_id: {paper}"));
            }
            if note.tags != "[]" && !note.tags.is_empty() {
                out.push_str(&format!(" tags: {}", one_line(&note.tags)));
            }
            out.push('\n');
        }
        let from = offset + 1;
        let to = offset + rows.len() as i64;
        out.push_str(&format!(
            "\nShowing {from}–{to} of {total} direct item(s) under {scope}."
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
    async fn lists_direct_children_and_folder_ids() {
        let (_dir, db) = test_db("note-list.db").await;
        let vault = crate::core::db::DEFAULT_VAULT_ID;
        let folder = crate::core::note_service::create_note(
            &db, "A-folder", "", None, None, vault, true,
        )
        .await
        .unwrap();
        let child = crate::core::note_service::create_note(
            &db, "B-child", "", None, Some(&folder.id), vault, false,
        )
        .await
        .unwrap();
        let root_note = crate::core::note_service::create_note(
            &db, "C-root-note", "", None, None, vault, false,
        )
        .await
        .unwrap();
        let tool = NoteListTool::new(db.clone());

        let root = tool.execute(serde_json::json!({})).await.unwrap();
        assert!(root.contains("A-folder"), "{root}");
        assert!(root.contains("C-root-note"), "{root}");
        assert!(!root.contains("B-child"), "child must only appear under its parent: {root}");

        let inside = tool
            .execute(serde_json::json!({ "parent_id": folder.id }))
            .await
            .unwrap();
        assert!(inside.contains("B-child"), "{inside}");
        assert!(!inside.contains("C-root-note"), "{inside}");

        let notes_only = tool
            .execute(serde_json::json!({ "include_folders": false }))
            .await
            .unwrap();
        assert!(!notes_only.contains("A-folder"), "{notes_only}");
        assert!(notes_only.contains("C-root-note"), "{notes_only}");
        assert!(notes_only.contains(&root_note.id));

        sqlx::query("SELECT crsql_finalize()").execute(&db).await.unwrap();
        db.close().await;
    }
}
