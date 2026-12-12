use async_trait::async_trait;
use sqlx::SqlitePool;
use tauri::Emitter;

use crate::ai::agent::tool_registry::{Tool, ToolParameter};

/// Create an empty folder under the current vault (or an existing folder).
/// Kept separate from `note_write` so folders never inherit note-content
/// semantics, and so the approval card says exactly what is being created.
pub struct NoteCreateFolderTool {
    db: SqlitePool,
    app: Option<tauri::AppHandle>,
}

impl NoteCreateFolderTool {
    pub fn new(db: SqlitePool, app: Option<tauri::AppHandle>) -> Self {
        Self { db, app }
    }

    fn emit_changed(&self, note_id: &str) {
        if let Some(app) = &self.app {
            let _ = app.emit("note:changed", serde_json::json!({ "id": note_id }));
        }
    }
}

#[async_trait]
impl Tool for NoteCreateFolderTool {
    fn name(&self) -> &str {
        "note_create_folder"
    }

    fn description(&self) -> &str {
        "Create a folder in the current note vault, optionally under an existing folder. Use this before note_write with parent_id. Requires approval."
    }

    fn parameters(&self) -> Vec<ToolParameter> {
        vec![
            ToolParameter {
                name: "title".into(),
                param_type: "string".into(),
                description: "Folder name".into(),
                required: true,
            },
            ToolParameter {
                name: "parent_id".into(),
                param_type: "string".into(),
                description: "Optional UUID of an existing parent folder; omit for the vault root".into(),
                required: false,
            },
        ]
    }

    async fn execute(&self, args: serde_json::Value) -> Result<String, String> {
        let title = args["title"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or("title required")?;
        if title == crate::core::note_service::SYSTEM_LIBRARY_NAME {
            return Err(format!("「{}」为系统保留名称，不能创建同名目录", title));
        }
        let parent_id = args["parent_id"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let vault_id = crate::core::vault_service::get_current_vault_id(&self.db).await?;
        crate::core::note_service::validate_note_parent(
            &self.db,
            &vault_id,
            None,
            parent_id,
            true,
            true,
        )
        .await?;

        let folder = crate::core::note_service::create_note(
            &self.db,
            title,
            "",
            None,
            parent_id,
            &vault_id,
            true,
        )
        .await?;
        self.emit_changed(&folder.id);
        Ok(format!(
            "Folder '{}' created (id: {}{})",
            folder.title,
            folder.id,
            folder
                .parent_id
                .as_deref()
                .map(|p| format!(", parent_id: {p}"))
                .unwrap_or_default()
        ))
    }
}

/// Move a note or folder to another folder (or the vault root). Separate from
/// note_write so moving is an explicit, reviewable operation.
pub struct NoteMoveTool {
    db: SqlitePool,
    app: Option<tauri::AppHandle>,
}

impl NoteMoveTool {
    pub fn new(db: SqlitePool, app: Option<tauri::AppHandle>) -> Self {
        Self { db, app }
    }

    fn emit_changed(&self, note_id: &str) {
        if let Some(app) = &self.app {
            let _ = app.emit("note:changed", serde_json::json!({ "id": note_id }));
        }
    }
}

#[async_trait]
impl Tool for NoteMoveTool {
    fn name(&self) -> &str {
        "note_move"
    }

    fn description(&self) -> &str {
        "Move a note or folder to an existing folder, or to the vault root by omitting parent_id. Rejects cycles and locked/system items. Requires approval."
    }

    fn parameters(&self) -> Vec<ToolParameter> {
        vec![
            ToolParameter {
                name: "note_id".into(),
                param_type: "string".into(),
                description: "UUID of the note or folder to move".into(),
                required: true,
            },
            ToolParameter {
                name: "parent_id".into(),
                param_type: "string".into(),
                description: "Target existing folder UUID; omit to move to the vault root".into(),
                required: false,
            },
        ]
    }

    async fn execute(&self, args: serde_json::Value) -> Result<String, String> {
        let note_id = args["note_id"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .ok_or("note_id required")?;
        let parent_id = args["parent_id"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let note = crate::core::note_service::get_note(&self.db, note_id).await?;
        if crate::core::note_service::is_note_effectively_locked(&self.db, note_id).await? {
            return Err("该笔记/文件夹已锁定，无法移动".to_string());
        }
        if note.is_system == 1 {
            return Err("不能移动系统目录「我的图书馆」".to_string());
        }
        crate::core::note_service::validate_note_parent(
            &self.db,
            &note.vault_id,
            Some(note_id),
            parent_id,
            true,
            true,
        )
        .await?;

        let moved = crate::core::note_service::move_note(&self.db, note_id, parent_id, None).await?;
        self.emit_changed(&moved.id);
        Ok(format!(
            "Moved '{}' (id: {}) to {}",
            moved.title,
            moved.id,
            moved
                .parent_id
                .as_deref()
                .map(|p| format!("folder {p}"))
                .unwrap_or_else(|| "the vault root".to_string())
        ))
    }
}
