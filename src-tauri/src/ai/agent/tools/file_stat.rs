use async_trait::async_trait;

use crate::ai::agent::tool_registry::{Tool, ToolParameter};
use crate::ai::agent::tools::path::{resolve_path, working_dir_from_args};

/// Read file metadata without loading the content. The existing file_list
/// only returns names, so the agent could not answer "how large is this",
/// "is it stale", or "is it executable" without dropping to bash.
pub struct FileStatTool;

impl FileStatTool {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl Tool for FileStatTool {
    fn name(&self) -> &str {
        "file_stat"
    }

    fn description(&self) -> &str {
        "Return metadata for a file or directory: type, size, modified time, read-only flag and Unix mode. Does not read content. Read-only, auto-approved."
    }

    fn readonly(&self) -> bool {
        true
    }

    fn parameters(&self) -> Vec<ToolParameter> {
        vec![ToolParameter {
            name: "path".into(),
            param_type: "string".into(),
            description: "File or directory path (absolute, or relative to the session's write directory)".into(),
            required: true,
        }]
    }

    async fn execute(&self, args: serde_json::Value) -> Result<String, String> {
        let path = args["path"].as_str().ok_or("path required")?;
        let resolved = resolve_path(working_dir_from_args(&args).as_deref(), path)?;
        let meta = std::fs::symlink_metadata(&resolved)
            .map_err(|e| format!("stat failed: {e}"))?;
        let kind = if meta.file_type().is_symlink() {
            "symlink"
        } else if meta.is_dir() {
            "directory"
        } else if meta.is_file() {
            "file"
        } else {
            "other"
        };
        let modified = meta
            .modified()
            .ok()
            .map(|t| {
                let dt: chrono::DateTime<chrono::Local> = t.into();
                dt.to_rfc3339()
            })
            .unwrap_or_else(|| "—".to_string());
        #[cfg(unix)]
        let mode = format!("{:o}", std::os::unix::fs::PermissionsExt::mode(&meta.permissions()));
        #[cfg(not(unix))]
        let mode = "—".to_string();
        Ok(format!(
            "path: {}\ntype: {kind}\nsize: {} bytes\nmodified: {modified}\nreadonly: {}\nmode: {mode}",
            resolved.display(),
            meta.len(),
            meta.permissions().readonly(),
        ))
    }
}
