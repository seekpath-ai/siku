use async_trait::async_trait;
use std::path::PathBuf;

use crate::ai::agent::tool_registry::{Tool, ToolParameter};
use crate::ai::agent::tools::path::{resolve_path, working_dir_from_args};

fn resolve_pair(
    args: &serde_json::Value,
    source_arg: &str,
    dest_arg: &str,
) -> Result<(PathBuf, PathBuf), String> {
    let wd = working_dir_from_args(args);
    let source = args[source_arg]
        .as_str()
        .ok_or_else(|| format!("{source_arg} required"))?;
    let dest = args[dest_arg]
        .as_str()
        .ok_or_else(|| format!("{dest_arg} required"))?;
    let source = resolve_path(wd.as_deref(), source)?;
    let dest = resolve_path(wd.as_deref(), dest)?;
    if !source.exists() && std::fs::symlink_metadata(&source).is_err() {
        return Err(format!("source does not exist: {}", source.display()));
    }
    Ok((source, dest))
}

/// If `destination` is an existing directory, put the source inside it under
/// its own file name; otherwise use destination as the exact target.
fn final_target(source: &std::path::Path, destination: PathBuf) -> PathBuf {
    if destination.is_dir() {
        destination.join(
            source
                .file_name()
                .unwrap_or_else(|| std::ffi::OsStr::new("item")),
        )
    } else {
        destination
    }
}

pub struct FileMoveTool;

impl FileMoveTool {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl Tool for FileMoveTool {
    fn name(&self) -> &str {
        "file_move"
    }

    fn description(&self) -> &str {
        "Move or rename a file or directory. Refuses to overwrite an existing target. If destination is an existing directory, the source is placed inside it. Requires approval."
    }

    fn parameters(&self) -> Vec<ToolParameter> {
        vec![
            ToolParameter {
                name: "source".into(),
                param_type: "string".into(),
                description: "Existing file or directory".into(),
                required: true,
            },
            ToolParameter {
                name: "destination".into(),
                param_type: "string".into(),
                description: "New path, or an existing directory to move into".into(),
                required: true,
            },
        ]
    }

    async fn execute(&self, args: serde_json::Value) -> Result<String, String> {
        let (source, dest) = resolve_pair(&args, "source", "destination")?;
        let target = final_target(&source, dest);
        if source == target {
            return Err("source and destination are the same path".to_string());
        }
        if target.exists() {
            return Err(format!("destination already exists: {}", target.display()));
        }
        if let Some(parent) = target.parent() {
            if !parent.exists() {
                return Err(format!("destination parent does not exist: {}", parent.display()));
            }
        }
        match std::fs::rename(&source, &target) {
            Ok(()) => Ok(format!("moved {} -> {}", source.display(), target.display())),
            Err(e) if e.raw_os_error() == Some(libc_exdev()) => {
                // Rename across filesystems: only files get a copy+remove
                // fallback; directories are left for bash/user to handle.
                if source.is_file() {
                    std::fs::copy(&source, &target).map_err(|e| format!("copy failed: {e}"))?;
                    std::fs::remove_file(&source).map_err(|e| format!("remove source failed: {e}"))?;
                    Ok(format!("moved {} -> {} (cross-device copy)", source.display(), target.display()))
                } else {
                    Err("cannot move a directory across filesystems; use file_copy with bash or a same-device destination".to_string())
                }
            }
            Err(e) => Err(format!("move failed: {e}")),
        }
    }
}

#[cfg(unix)]
fn libc_exdev() -> i32 {
    18
}
#[cfg(not(unix))]
fn libc_exdev() -> i32 {
    -1
}

pub struct FileCopyTool;

impl FileCopyTool {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl Tool for FileCopyTool {
    fn name(&self) -> &str {
        "file_copy"
    }

    fn description(&self) -> &str {
        "Copy a file to a new path. Directories are not copied (use bash for recursive copy). If destination is an existing directory, the file is placed inside it. Refuses to overwrite. Requires approval."
    }

    fn parameters(&self) -> Vec<ToolParameter> {
        vec![
            ToolParameter {
                name: "source".into(),
                param_type: "string".into(),
                description: "Existing file".into(),
                required: true,
            },
            ToolParameter {
                name: "destination".into(),
                param_type: "string".into(),
                description: "New path, or an existing directory to copy into".into(),
                required: true,
            },
        ]
    }

    async fn execute(&self, args: serde_json::Value) -> Result<String, String> {
        let (source, dest) = resolve_pair(&args, "source", "destination")?;
        if !source.is_file() {
            return Err("source is not a regular file; directory copy is not supported".to_string());
        }
        let target = final_target(&source, dest);
        if source == target {
            return Err("source and destination are the same path".to_string());
        }
        if target.exists() {
            return Err(format!("destination already exists: {}", target.display()));
        }
        if let Some(parent) = target.parent() {
            if !parent.exists() {
                return Err(format!("destination parent does not exist: {}", parent.display()));
            }
        }
        std::fs::copy(&source, &target).map_err(|e| format!("copy failed: {e}"))?;
        Ok(format!("copied {} -> {}", source.display(), target.display()))
    }
}

pub struct FileDeleteTool;

impl FileDeleteTool {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl Tool for FileDeleteTool {
    fn name(&self) -> &str {
        "file_delete"
    }

    fn description(&self) -> &str {
        "Permanently delete a file, symlink, or (only with recursive=true) a directory tree. Refuses to delete filesystem roots. Requires approval."
    }

    fn parameters(&self) -> Vec<ToolParameter> {
        vec![
            ToolParameter {
                name: "path".into(),
                param_type: "string".into(),
                description: "File or directory to delete".into(),
                required: true,
            },
            ToolParameter {
                name: "recursive".into(),
                param_type: "boolean".into(),
                description: "Required for a non-empty directory; default false".into(),
                required: false,
            },
        ]
    }

    async fn execute(&self, args: serde_json::Value) -> Result<String, String> {
        let path = args["path"].as_str().ok_or("path required")?;
        let resolved = resolve_path(working_dir_from_args(&args).as_deref(), path)?;
        if resolved.parent().is_none() {
            return Err("refusing to delete a filesystem root".to_string());
        }
        let meta = std::fs::symlink_metadata(&resolved).map_err(|e| format!("stat failed: {e}"))?;
        let recursive = args["recursive"].as_bool().unwrap_or(false);
        if meta.is_dir() {
            if recursive {
                std::fs::remove_dir_all(&resolved).map_err(|e| format!("delete failed: {e}"))?;
            } else {
                std::fs::remove_dir(&resolved).map_err(|e| format!("delete failed (directory not empty; set recursive=true): {e}"))?;
            }
        } else {
            std::fs::remove_file(&resolved).map_err(|e| format!("delete failed: {e}"))?;
        }
        Ok(format!("deleted {}", resolved.display()))
    }
}

pub struct FileMkdirTool;

impl FileMkdirTool {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl Tool for FileMkdirTool {
    fn name(&self) -> &str {
        "file_mkdir"
    }

    fn description(&self) -> &str {
        "Create a directory and any missing parents. Fails if the path already exists. Requires approval."
    }

    fn parameters(&self) -> Vec<ToolParameter> {
        vec![ToolParameter {
            name: "path".into(),
            param_type: "string".into(),
            description: "Directory path to create".into(),
            required: true,
        }]
    }

    async fn execute(&self, args: serde_json::Value) -> Result<String, String> {
        let path = args["path"].as_str().ok_or("path required")?;
        let resolved = resolve_path(working_dir_from_args(&args).as_deref(), path)?;
        if resolved.exists() {
            return Err(format!("path already exists: {}", resolved.display()));
        }
        std::fs::create_dir_all(&resolved).map_err(|e| format!("mkdir failed: {e}"))?;
        Ok(format!("created directory {}", resolved.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn mkdir_copy_move_delete_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let wd = dir.path().to_str().unwrap();
        let args = |v: serde_json::Value| {
            let mut v = v;
            v["_working_dir"] = serde_json::Value::String(wd.to_string());
            v
        };
        std::fs::write(dir.path().join("a.txt"), "hello").unwrap();

        FileMkdirTool::new()
            .execute(args(serde_json::json!({ "path": "sub" })))
            .await
            .unwrap();
        assert!(dir.path().join("sub").is_dir());

        FileCopyTool::new()
            .execute(args(serde_json::json!({
                "source": "a.txt",
                "destination": "sub/a.txt",
            })))
            .await
            .unwrap();
        assert!(dir.path().join("sub/a.txt").is_file());

        FileMoveTool::new()
            .execute(args(serde_json::json!({
                "source": "sub/a.txt",
                "destination": "b.txt",
            })))
            .await
            .unwrap();
        assert!(!dir.path().join("sub/a.txt").exists());
        assert!(dir.path().join("b.txt").is_file());

        FileDeleteTool::new()
            .execute(args(serde_json::json!({ "path": "b.txt" })))
            .await
            .unwrap();
        assert!(!dir.path().join("b.txt").exists());

        FileDeleteTool::new()
            .execute(args(serde_json::json!({ "path": "sub" })))
            .await
            .unwrap();
        assert!(!dir.path().join("sub").exists());
    }
}
