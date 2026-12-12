use async_trait::async_trait;
use sqlx::SqlitePool;
use tauri::Emitter;
use crate::ai::agent::tool_registry::{Tool, ToolParameter};
use crate::core::time;

#[derive(Clone, Copy, PartialEq, Eq)]
enum UpdateMode {
    Replace,
    Append,
    Patch,
}

const MODE_VALUES: &[&str] = &["replace", "append", "patch"];
const PARAM_ENUMS: &[(&str, &[&str])] = &[("mode", MODE_VALUES)];

fn resolve_mode(args: &serde_json::Value) -> Result<UpdateMode, String> {
    match args.get("mode") {
        None | Some(serde_json::Value::Null) => Ok(UpdateMode::Replace),
        Some(serde_json::Value::String(s)) => match s.trim() {
            "" | "replace" => Ok(UpdateMode::Replace),
            "append" => Ok(UpdateMode::Append),
            "patch" => Ok(UpdateMode::Patch),
            other => Err(format!("unknown mode '{other}' (expected replace, append or patch)")),
        },
        Some(other) => Err(format!("mode must be a string, got {other}")),
    }
}

pub struct NoteWriteTool {
    db: SqlitePool,
    /// 写入成功后向前端广播 `note:changed`,让打开的笔记编辑器即时刷新。
    app: Option<tauri::AppHandle>,
    /// Snapshot 截图绝对路径引用在入库前搬进 blob 存储（随笔记同步）。
    app_data_dir: std::path::PathBuf,
}

impl NoteWriteTool {
    pub fn new(db: SqlitePool, app: Option<tauri::AppHandle>, app_data_dir: std::path::PathBuf) -> Self {
        Self { db, app, app_data_dir }
    }

    fn emit_changed(&self, note_id: &str) {
        if let Some(app) = &self.app {
            let _ = app.emit("note:changed", serde_json::json!({ "id": note_id }));
        }
    }
}

#[async_trait]
impl Tool for NoteWriteTool {
    fn name(&self) -> &str { "note_write" }

    fn description(&self) -> &str {
        "Create or update a note. With note_id, updates that note; title/content are optional and omitted fields keep their current values. mode=replace (default) replaces the body; mode=append appends content; mode=patch replaces a unique old_string (use replace_all for all). Passing parent_id on update is rejected — use note_move. Without note_id, creates a new note and requires title; parent_id places it under an existing folder. Requires approval."
    }

    fn param_enums(&self) -> &'static [(&'static str, &'static [&'static str])] {
        PARAM_ENUMS
    }

    fn parameters(&self) -> Vec<ToolParameter> {
        vec![
            ToolParameter {
                name: "title".into(), param_type: "string".into(),
                description: "Title. Required when creating; optional when updating (keeps the current title if omitted).".into(), required: false,
            },
            ToolParameter {
                name: "content".into(), param_type: "string".into(),
                description: "Note content in Markdown. Optional when updating (keeps the current content if omitted).".into(), required: false,
            },
            ToolParameter {
                name: "note_id".into(), param_type: "string".into(),
                description: "Optional UUID of an existing note to update".into(), required: false,
            },
            ToolParameter {
                name: "paper_id".into(), param_type: "string".into(),
                description: "Optional UUID of a paper to link this note to (create or update)".into(), required: false,
            },
            ToolParameter {
                name: "parent_id".into(), param_type: "string".into(),
                description: "Create only: UUID of an existing folder to place the note under. Use note_move to move an existing note.".into(), required: false,
            },
            ToolParameter {
                name: "mode".into(), param_type: "string".into(),
                description: "Update mode: replace (default), append, or patch. Only valid with note_id.".into(), required: false,
            },
            ToolParameter {
                name: "old_string".into(), param_type: "string".into(),
                description: "Patch mode: exact text to replace; must be unique unless replace_all is true".into(), required: false,
            },
            ToolParameter {
                name: "new_string".into(), param_type: "string".into(),
                description: "Patch mode: replacement text".into(), required: false,
            },
            ToolParameter {
                name: "replace_all".into(), param_type: "boolean".into(),
                description: "Patch mode: replace every occurrence of old_string".into(), required: false,
            },
        ]
    }

    async fn execute(&self, args: serde_json::Value) -> Result<String, String> {
        let now = time::now_iso();
        let note_id = args["note_id"].as_str().filter(|s| !s.trim().is_empty());
        let raw_title = args["title"].as_str();
        let raw_content = args["content"].as_str();
        let parent_id = args["parent_id"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let paper_arg = args["paper_id"].as_str().filter(|s| !s.trim().is_empty());

        if let Some(note_id) = note_id {
            let mode = resolve_mode(&args)?;
            if parent_id.is_some() {
                return Err("更新已有笔记不能传 parent_id，请使用 note_move".to_string());
            }
            // Privacy lock: the agent must not modify locked notes.
            if crate::core::note_service::is_note_effectively_locked(&self.db, note_id).await? {
                return Err("该笔记已锁定，无法修改".to_string());
            }
            let existing = crate::core::note_service::get_note(&self.db, note_id).await?;
            if existing.is_folder == 1 {
                return Err("目标是一个文件夹，不能用 note_write 修改；请使用 note_create_folder / note_move".to_string());
            }
            if let Some(title) = raw_title {
                if title.trim().is_empty() {
                    return Err("title 不能为空".to_string());
                }
            }

            let content_update: Option<String> = match mode {
                UpdateMode::Replace => {
                    if let Some(raw) = raw_content {
                        let default_paper =
                            paper_arg.map(|s| s.to_string()).or(existing.paper_id.clone());
                        let converted = crate::core::evidence_note::convert(
                            &self.db,
                            raw,
                            default_paper.as_deref(),
                        )
                        .await
                        .map_err(|e| format!("引用格式转换失败: {e}"))?;
                        let (converted, new_blobs) = crate::file_store::ingest_snapshot_image_refs(
                            converted.as_str(),
                            &self.app_data_dir,
                        );
                        crate::sync::attachments::mark_blobs_pending_push(
                            &self.db,
                            &self.app_data_dir,
                            &new_blobs,
                        )
                        .await;
                        Some(converted)
                    } else {
                        None
                    }
                }
                UpdateMode::Append => {
                    let raw = raw_content.ok_or("mode=append 需要 content")?;
                    let (raw, new_blobs) = crate::file_store::ingest_snapshot_image_refs(
                        raw,
                        &self.app_data_dir,
                    );
                    crate::sync::attachments::mark_blobs_pending_push(
                        &self.db,
                        &self.app_data_dir,
                        &new_blobs,
                    )
                    .await;
                    let separator = if existing.content.is_empty() {
                        ""
                    } else if existing.content.ends_with('\n') {
                        "\n"
                    } else {
                        "\n\n"
                    };
                    Some(format!("{}{}{}", existing.content, separator, raw))
                }
                UpdateMode::Patch => {
                    if raw_content.is_some() {
                        return Err("mode=patch 不能同时传 content；请用 old_string/new_string".to_string());
                    }
                    let old_string = args["old_string"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .ok_or("mode=patch 需要非空 old_string")?;
                    let new_string = args["new_string"].as_str().ok_or("mode=patch 需要 new_string")?;
                    let replace_all = args["replace_all"].as_bool().unwrap_or(false);
                    let count = existing.content.matches(old_string).count();
                    if count == 0 {
                        return Err("old_string 未在笔记中找到".to_string());
                    }
                    if !replace_all && count > 1 {
                        return Err(format!(
                            "old_string 匹配了 {count} 次；设置 replace_all=true 或提供更精确的片段"
                        ));
                    }
                    let updated = if replace_all {
                        existing.content.replace(old_string, new_string)
                    } else {
                        existing.content.replacen(old_string, new_string, 1)
                    };
                    Some(updated)
                }
            };

            if raw_title.is_none() && content_update.is_none() {
                return Err("更新笔记至少要提供 title 或内容变更".to_string());
            }

            // Snapshot the current content before the AI edit (version history).
            sqlx::query(
                "INSERT INTO note_versions (id, note_id, title, content, edited_by, created_at) VALUES (?, ?, ?, ?, 'agent', ?)"
            )
            .bind(uuid::Uuid::new_v4().to_string())
            .bind(note_id)
            .bind(&existing.title)
            .bind(&existing.content)
            .bind(&now)
            .execute(&self.db)
            .await
            .map_err(|e| format!("db error: {e}"))?;

            let updated = crate::core::note_service::update_note(
                &self.db,
                note_id,
                raw_title,
                content_update.as_deref(),
                paper_arg,
                None,
                None,
                None,
            )
            .await?;
            sqlx::query(
                "UPDATE notes SET agent_edited_at = ?, agent_edit_count = agent_edit_count + 1 WHERE id = ?",
            )
            .bind(&now)
            .bind(note_id)
            .execute(&self.db)
            .await
            .map_err(|e| format!("db error: {e}"))?;
            self.emit_changed(note_id);
            return Ok(format!("Note '{}' updated (id: {})", updated.title, note_id));
        }

        // Create path.
        if resolve_mode(&args)? != UpdateMode::Replace {
            return Err("mode=append/patch 只能用于更新已有笔记".to_string());
        }
        let title = raw_title.ok_or("新建笔记必须提供 title")?;
        if title.trim().is_empty() {
            return Err("title 不能为空".to_string());
        }
        if parent_id.is_some() && paper_arg.is_some() {
            return Err("parent_id 和 paper_id 不能同时使用".to_string());
        }
        let vault_id = crate::core::vault_service::get_current_vault_id(&self.db).await?;
        if let Some(parent_id) = parent_id {
            crate::core::note_service::validate_note_parent(
                &self.db,
                &vault_id,
                None,
                Some(parent_id),
                true,
                true,
            )
            .await?;
        }

        let raw = raw_content.unwrap_or("");
        let default_paper = paper_arg.map(|s| s.to_string());
        let converted = crate::core::evidence_note::convert(
            &self.db,
            raw,
            default_paper.as_deref(),
        )
        .await
        .map_err(|e| format!("引用格式转换失败: {e}"))?;
        let (converted, new_blobs) =
            crate::file_store::ingest_snapshot_image_refs(converted.as_str(), &self.app_data_dir);
        crate::sync::attachments::mark_blobs_pending_push(
            &self.db,
            &self.app_data_dir,
            &new_blobs,
        )
        .await;

        let note = if let Some(paper_id) = paper_arg {
            crate::core::note_service::create_note_under_paper(
                &self.db,
                paper_id,
                title,
                &converted,
                &vault_id,
            )
            .await?
        } else {
            crate::core::note_service::create_note(
                &self.db,
                title,
                &converted,
                None,
                parent_id,
                &vault_id,
                false,
            )
            .await?
        };
        sqlx::query(
            "UPDATE notes SET agent_edited_at = ?, agent_edit_count = 1, updated_at = ? WHERE id = ?",
        )
        .bind(&now)
        .bind(&now)
        .bind(&note.id)
        .execute(&self.db)
        .await
        .map_err(|e| format!("db error: {e}"))?;
        self.emit_changed(&note.id);
        Ok(format!("Note '{}' created (id: {})", note.title, note.id))
    }

}

#[cfg(test)]
mod tests {
    use super::*;

    async fn test_db(name: &str) -> (tempfile::TempDir, sqlx::SqlitePool, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let app_data = dir.path().join("app-data");
        std::fs::create_dir_all(&app_data).unwrap();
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
        (dir, db, app_data)
    }

    #[tokio::test]
    async fn update_preserves_omitted_title_and_content() {
        let (_dir, db, app_data) = test_db("note-write-update.db").await;
        let vault = crate::core::db::DEFAULT_VAULT_ID;
        let note = crate::core::note_service::create_note(
            &db, "原标题", "原正文", None, None, vault, false,
        )
        .await
        .unwrap();
        let tool = NoteWriteTool::new(db.clone(), None, app_data);

        tool.execute(serde_json::json!({
            "note_id": note.id,
            "content": "新正文",
        }))
        .await
        .unwrap();
        let after = crate::core::note_service::get_note(&db, &note.id).await.unwrap();
        assert_eq!(after.title, "原标题", "content-only update must preserve title");
        assert_eq!(after.content, "新正文");

        tool.execute(serde_json::json!({
            "note_id": after.id,
            "title": "新标题",
        }))
        .await
        .unwrap();
        let after = crate::core::note_service::get_note(&db, &after.id).await.unwrap();
        assert_eq!(after.title, "新标题");
        assert_eq!(after.content, "新正文", "title-only update must preserve content");

        let err = tool
            .execute(serde_json::json!({ "note_id": after.id }))
            .await
            .unwrap_err();
        assert!(err.contains("至少"), "{err}");

        let err = tool
            .execute(serde_json::json!({
                "note_id": after.id,
                "parent_id": "somewhere",
            }))
            .await
            .unwrap_err();
        assert!(err.contains("note_move"), "{err}");

        tool.execute(serde_json::json!({
            "note_id": after.id,
            "mode": "append",
            "content": "追加段",
        }))
        .await
        .unwrap();
        let after = crate::core::note_service::get_note(&db, &after.id).await.unwrap();
        assert!(after.content.contains("新正文"));
        assert!(after.content.ends_with("追加段"));

        tool.execute(serde_json::json!({
            "note_id": after.id,
            "mode": "patch",
            "old_string": "追加段",
            "new_string": "补丁段",
        }))
        .await
        .unwrap();
        let after = crate::core::note_service::get_note(&db, &after.id).await.unwrap();
        assert!(after.content.contains("补丁段"));
        assert!(!after.content.contains("追加段"));

        sqlx::query("SELECT crsql_finalize()").execute(&db).await.unwrap();
        db.close().await;
    }
}
