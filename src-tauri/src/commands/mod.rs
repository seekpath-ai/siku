pub mod account;
pub mod api_error;
pub mod agent;
pub mod ai_classify;
pub mod ai_table;
pub mod annotation;
pub mod artifacts;
pub mod attachments;
pub mod bookmarks;
pub mod chat;
pub mod collections;
pub mod cron;
pub mod file_browser;
pub mod note_export;
pub mod e2ee;
pub mod files;
pub mod git_host;
pub mod graph;
pub mod image_cache;
pub mod knowledge;
pub mod library;
pub mod layout;
pub mod llm_provider;
pub mod notes;
pub mod pet;
pub mod projects;
pub mod reader;
pub mod remote;
pub mod research;
pub mod review;
pub mod search;
pub mod skills;
pub mod storage;
pub mod sync;
pub mod system;
pub mod browser;
pub mod tags;
pub mod task_prompts;
pub mod tasks;
pub mod timeline;
pub mod translation;
pub mod vault;

#[tauri::command]
pub fn greet(name: String) -> String {
    format!("你好，{}！欢迎来到 思库。", name)
}
