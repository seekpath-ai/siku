use anyhow::Context;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use sqlx::{Connection, Pool, Row, Sqlite};
use std::path::{Path, PathBuf};
use tauri::Manager;
use tracing::{info, instrument, warn};

use crate::core::models::DeviceAppSettings;

pub(crate) const SCHEMA_INIT_SQL: &str = include_str!("../../schema_init.sql");

pub(crate) const CORE_SYNC_TABLES: &[&str] = &[
    "notes",
    "papers",
    "attachments",
    "annotations",
    // Note organization
    "vaults",
    "note_versions",
    "note_links",
    "files",
    // Library organization
    "tags",
    "paper_tags",
    "collections",
    "paper_collections",
    "related_papers",
    "bookmarks",
    "file_bookmarks",
    "saved_searches",
    "saved_items",
    "imports",
    // Research tracking: topics + discovered sources. research_sources is
    // FK-free (cascade is explicit in research_delete_topic).
    "research_topics",
    "research_sources",
    // Knowledge base: domains + items. knowledge_items is FK-free (cascade is
    // explicit in knowledge_delete_domain). knowledge_items_fts is a
    // device-local derived index and stays unsynced.
    "knowledge_domains",
    "knowledge_items",
    // Per-agent long-term memory (1:1 with chat_sessions, which is optional:
    // memory rows may arrive before/regardless of their session — harmless,
    // they apply once the session exists).
    "agent_memories",
    // AI table columns: extraction results cost LLM tokens, so cells and
    // their per-cell evidence/provenance sync rather than being re-run on
    // every machine. All four are FK-free (paper_id is a plain column;
    // papers sync via CORE above).
    "ai_table_cells",
    "ai_table_term_cache",
    "ai_table_cell_evidence",
    "ai_table_presets",
    // AI review: runs + evidence cards + per-section drafts. The final
    // markdown also lands in notes when saved, but syncing the run state
    // keeps the review view intact across machines.
    "review_runs",
    "review_paper_cards",
    "review_sections",
    // AI classification: rules/vocab are user assets; runs/items/applied are
    // the revertible action record. The classification *result* itself lands
    // in collections/tags/paper_* (already synced).
    "ai_classify_runs",
    "ai_classify_items",
    "ai_classify_applied",
    "ai_classify_rules",
    "ai_classify_vocab",
    // NOTE: `creators` is intentionally NOT synced — it is a device-local
    // overlay rebuilt from the papers.authors/editor JSON columns (which do
    // sync via the papers table). See paper_service::rebuild_creators_for_papers.
];
pub(crate) const OPTIONAL_SYNC_TABLES: &[&str] = &[
    "chat_sessions",
    "chat_messages",
    // Project metadata (name/archived/timestamps). `path` is deliberately
    // device-local: a synced absolute path would be meaningless on the peer,
    // and the unique path index is incompatible with CRR anyway.
    "projects",
    // 会话产物索引：文件本体走 blob 同步，这里只同步元数据。
    "session_artifacts",
    // 模型提供商池（含 API Key）。`is_default` / `proxy` 由各设备本地维护。
    "llm_providers",
    // 推理过程（ReAct 步骤）：chat_messages 只存最终回复，推理/工具调用在
    // 这张表；不同步它，跨设备打开的会话会静默丢失推理过程。
    "agent_steps",
    "settings",
    "remote_chats",
    "remote_msg_ids",
    "remote_inbound",
    "remote_turns",
    "remote_channel_lease",
    "remote_artifacts",
    // 译文缓存：可再生的派生数据，同步只为跨设备复用、省重复翻译的额度。
    // id 是确定性内容寻址（source_hash:model，见下方迁移与 cache::store），
    // 两台设备各自翻译同一段文字产生同一主键，CRDT 按行合并无唯一索引冲突。
    "translation_cache",
    // AI 版式：只同步结构化页面（Markdown/block/bbox），不同步诊断、
    // 请求包或本地资产。资产路径在 page_json 中保存为相对路径，缺失时
    // 由本机按 bbox 从 PDF 重新裁剪；粘贴图片缺失时显示占位。
    "paper_layouts",
    "paper_layout_pages",
    // 表格等块的持久化译文。属于 AI 版式的派生结果，跨设备复用可避免
    // 重新翻译；block_id 在两端的同一版式下稳定。
    "paper_layout_translations",
];

/// Fixed uuid of the default vault: every device seeds the same id so the
/// default vault converges to a single row when syncing.
pub(crate) const DEFAULT_VAULT_ID: &str = "00000000-0000-0000-0000-000000000001";

pub type Db = Pool<Sqlite>;

/// Platform-specific CR-SQLite extension filename.
#[cfg(target_os = "windows")]
const CRSQLITE_FILENAME: &str = "crsqlite.dll";
#[cfg(target_os = "macos")]
const CRSQLITE_FILENAME: &str = "crsqlite.dylib";
#[cfg(not(any(target_os = "windows", target_os = "macos")))]
const CRSQLITE_FILENAME: &str = "crsqlite.so";

/// Path to the CR-SQLite extension shared library.
///
/// `resource_dir` should be supplied in production so that bundled resources
/// (e.g. `ext/crsqlite.dll` placed via `bundle.resources`) are found even when
/// the installer puts them in a separate `resources` directory.
pub(crate) fn crsqlite_extension_path(
    resource_dir: Option<PathBuf>,
) -> anyhow::Result<PathBuf> {
    // In development the extension lives next to Cargo.toml.
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let path = manifest_dir.join("ext").join(CRSQLITE_FILENAME);
    if path.exists() {
        return Ok(path);
    }

    // Fallback 1: same directory as the running executable (useful for portable distribution).
    let mut exe_dir = std::env::current_exe()?;
    exe_dir.pop();
    let fallback = exe_dir.join(CRSQLITE_FILENAME);
    if fallback.exists() {
        return Ok(fallback);
    }

    // Fallback 2: bundled Tauri resources directory.
    if let Some(resource_dir) = resource_dir {
        let resource = resource_dir.join("ext").join(CRSQLITE_FILENAME);
        if resource.exists() {
            return Ok(resource);
        }
    }

    anyhow::bail!(
        "{} not found at {:?}, {:?}, or bundled resources/ext/",
        CRSQLITE_FILENAME,
        path,
        fallback
    )
}

/// Check whether a column exists on a table using SQLite PRAGMA.
/// Table name is interpolated because SQLite PRAGMA does not accept parameters.
async fn column_exists(db: &Db, table: &str, column: &str) -> anyhow::Result<bool> {
    let sql = format!("PRAGMA table_info({})", table);
    let rows = sqlx::query_as::<_, (i32, String, String, i32, Option<String>, i32)>(&sql)
        .fetch_all(db)
        .await?;
    Ok(rows.into_iter().any(|r| r.1 == column))
}

/// Add a column only if it does not already exist.
async fn add_column_if_missing(
    db: &Db,
    table: &str,
    column: &str,
    def: &str,
) -> anyhow::Result<()> {
    if !column_exists(db, table, column).await? {
        let sql = format!("ALTER TABLE {} ADD COLUMN {} {}", table, column, def);
        info!("running migration: {}", sql);
        sqlx::query(&sql).execute(db).await?;
    } else {
        info!("column {}.{} already exists, skipping migration", table, column);
    }
    Ok(())
}

/// Canonical remote_chats shape. Every NOT NULL column carries a DEFAULT:
/// crsql_as_crr rejects NOT-NULL-without-DEFAULT columns because they break
/// forwards/backwards compatibility between schema versions.
const REMOTE_CHATS_SCHEMA: &str = "CREATE TABLE remote_chats (
    channel TEXT NOT NULL DEFAULT '',
    chat_id TEXT NOT NULL DEFAULT '',
    user_id TEXT NOT NULL DEFAULT '',
    user_name TEXT NOT NULL DEFAULT '',
    session_id TEXT,
    approved INTEGER NOT NULL DEFAULT 0,
    grant_level TEXT NOT NULL DEFAULT 'full',
    created_at TEXT NOT NULL DEFAULT '',
    updated_at TEXT NOT NULL DEFAULT '',
    PRIMARY KEY (channel, chat_id, user_id)
)";

/// Rebuild remote_chats when its shape is stale: either the primary key is
/// still (channel, chat_id) — pairing became per-member (channel, chat_id,
/// user_id) — or NOT NULL columns lack DEFAULT values, which CRR
/// registration rejects, or the `grant_level` column is missing (added with
/// per-member tool grants). Table is tiny, so rename-and-copy is enough.
async fn migrate_remote_chats_schema(db: &Db) -> anyhow::Result<()> {
    let rows = sqlx::query("PRAGMA table_info(remote_chats)")
        .fetch_all(db)
        .await?;
    use sqlx::Row;
    let user_in_pk = rows.iter().any(|r| {
        r.try_get::<String, _>("name").map(|n| n == "user_id").unwrap_or(false)
            && r.try_get::<i64, _>("pk").unwrap_or(0) > 0
    });
    let defaultless_not_null = rows.iter().any(|r| {
        r.try_get::<i64, _>("notnull").unwrap_or(0) == 1
            && r.try_get::<Option<String>, _>("dflt_value").unwrap_or(None).is_none()
    });
    let has_grant = rows.iter().any(|r| {
        r.try_get::<String, _>("name")
            .map(|n| n == "grant_level")
            .unwrap_or(false)
    });
    if user_in_pk && !defaultless_not_null && has_grant {
        return Ok(());
    }
    info!("running migration: rebuild remote_chats to the CRR-compatible shape");
    sqlx::query("ALTER TABLE remote_chats RENAME TO remote_chats_old")
        .execute(db)
        .await?;
    sqlx::query(REMOTE_CHATS_SCHEMA).execute(db).await?;
    sqlx::query(
        "INSERT INTO remote_chats (channel, chat_id, user_id, user_name, session_id, approved, created_at, updated_at)
         SELECT channel, chat_id, user_id, user_name, session_id, approved, created_at, updated_at
         FROM remote_chats_old GROUP BY channel, chat_id, user_id"
    )
    .execute(db)
    .await?;
    sqlx::query("DROP TABLE remote_chats_old").execute(db).await?;
    Ok(())
}

/// Read the device_id stored in a SQLite database file without loading the
/// CR-SQLite extension. Returns None if the file does not exist or the setting
/// is missing/empty.
async fn read_device_id_without_extension(db_path: &Path) -> Option<String> {
    if !db_path.exists() {
        return None;
    }
    let options = SqliteConnectOptions::new()
        .filename(db_path)
        .create_if_missing(false)
        .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal);
    let db = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .ok()?;
    let row: Option<(String,)> = sqlx::query_as(
        "SELECT value FROM device_settings WHERE key = 'device_settings'",
    )
    .fetch_optional(&db)
    .await
    .ok()?;
    db.close().await;
    let value = row?.0;
    let settings: DeviceAppSettings = serde_json::from_str(&value).ok()?;
    if settings.device_id.is_empty() {
        None
    } else {
        Some(settings.device_id)
    }
}

/// Outcome of applying a pending seed import at startup.
enum SeedImportOutcome {
    /// No pending import was found — normal startup.
    None,
    /// A pending import was applied. The previous device_id is `Some` when an
    /// old database existed on this machine (same-machine restore); `None`
    /// means this machine had no database (fresh install / new device).
    Applied(Option<String>),
}

/// If a seed import was marked pending, move it into place before the database
/// is opened. The current database and blobs are backed up. Returns whether an
/// import was applied and the previous device_id so the caller can decide how
/// to handle device identity (preserve it on the same machine, or mint a fresh
/// one on a brand-new device).
async fn apply_pending_seed_import(app_data_dir: &Path) -> anyhow::Result<SeedImportOutcome> {
    let seed_imports_dir = app_data_dir.join("seed-imports");
    let marker = seed_imports_dir.join(".pending-import");
    if !marker.exists() {
        return Ok(SeedImportOutcome::None);
    }

    let pending_str = tokio::fs::read_to_string(&marker).await?;
    let pending_dir = PathBuf::from(pending_str.trim());
    info!(
        pending_dir = %pending_dir.display(),
        "found pending seed import"
    );

    // Read the current device_id before we replace the database.
    let old_device_id = read_device_id_without_extension(&app_data_dir.join("siku.db")).await;

    let timestamp = crate::core::time::now_iso().replace([':', '.'], "-");
    let backup_dir = app_data_dir.join(format!("pre-seed-backup-{timestamp}"));

    let current_db = app_data_dir.join("siku.db");
    let current_db_wal = app_data_dir.join("siku.db-wal");
    let current_db_shm = app_data_dir.join("siku.db-shm");
    let current_blobs = app_data_dir.join("blobs");
    let pending_db = pending_dir.join("siku.db");
    let pending_blobs = pending_dir.join("blobs");

    if !pending_db.exists() {
        anyhow::bail!(
            "pending seed import does not contain siku.db: {}",
            pending_db.display()
        );
    }
    let db_size = tokio::fs::metadata(&pending_db)
        .await
        .map(|m| m.len())
        .unwrap_or(0);
    if db_size == 0 {
        anyhow::bail!("pending seed import siku.db is empty (0 bytes)");
    }
    info!(db_size, "pending seed import siku.db size");

    std::fs::create_dir_all(&backup_dir)?;

    // Backup current files if they exist. The -wal/-shm sidecars must move
    // with the database: leaving the old WAL behind would let SQLite try to
    // recover it against the freshly imported database.
    if current_db.exists() {
        std::fs::rename(&current_db, backup_dir.join("siku.db"))
            .with_context(|| format!("backup current db to {}", backup_dir.display()))?;
        if current_db_wal.exists() {
            std::fs::rename(&current_db_wal, backup_dir.join("siku.db-wal"))
                .with_context(|| format!("backup current db-wal to {}", backup_dir.display()))?;
        }
        if current_db_shm.exists() {
            std::fs::rename(&current_db_shm, backup_dir.join("siku.db-shm"))
                .with_context(|| format!("backup current db-shm to {}", backup_dir.display()))?;
        }
    }
    if current_blobs.exists() {
        std::fs::rename(&current_blobs, backup_dir.join("blobs"))
            .with_context(|| format!("backup current blobs to {}", backup_dir.display()))?;
    }

    // Move imported files into place.
    std::fs::rename(&pending_db, &current_db)
        .with_context(|| format!("move imported db to {}", current_db.display()))?;
    if pending_blobs.exists() {
        std::fs::rename(&pending_blobs, &current_blobs)
            .with_context(|| format!("move imported blobs to {}", current_blobs.display()))?;
    }

    // Clean up marker and pending dir.
    let _ = tokio::fs::remove_file(&marker).await;
    let _ = tokio::fs::remove_dir_all(&pending_dir).await;

    info!(backup_dir = %backup_dir.display(), "applied pending seed import");

    Ok(SeedImportOutcome::Applied(old_device_id))
}

/// Mint a fresh cr-sqlite site_id after a seed import onto a NEW machine.
/// The seed is a copy of the source machine's whole database, site identity
/// included; keeping it would make both machines share one site_id — their
/// version vectors collide and sync breaks in both directions. Same-machine
/// restores keep the existing identity (this function is not called there).
/// Must run on a connection whose CRR tables are already registered — the
/// call site in `init` sits after `register_crr_tables`, so this holds.
async fn recast_crr_site_id(db: &Db) -> anyhow::Result<()> {
    sqlx::query("UPDATE crsql_site_id SET site_id = randomblob(16) WHERE ordinal = 0")
        .execute(db)
        .await
        .context("recast crsql site_id after seed import")?;
    info!("recast cr-sqlite site_id after seed import on a fresh machine");
    Ok(())
}

#[instrument]
/// Drop the bigram index and its triggers so it can be recreated cleanly.
async fn drop_chunk_bigram_index(db: &Db) -> anyhow::Result<()> {
    for sql in [
        "DROP TRIGGER IF EXISTS chunks_fts_bi_ai",
        "DROP TRIGGER IF EXISTS chunks_fts_bi_ad",
        "DROP TRIGGER IF EXISTS chunks_fts_bi_au",
        "DROP TABLE IF EXISTS chunks_fts_bi",
    ] {
        sqlx::query(sql).execute(db).await?;
    }
    Ok(())
}

/// Whether an error looks like damage to a full-text index rather than a
/// schema, permission or I/O problem.
///
/// The indexes over `chunks` are derived data. Whatever ails them, the answer
/// is to rebuild them from `chunks` — never to refuse to start: a corrupt
/// search index used to abort `init` and take the whole app down with it.
fn is_fts_corruption(err: &anyhow::Error) -> bool {
    let text = format!("{err:#}").to_ascii_lowercase();
    text.contains("malformed") || text.contains("corrupt") || text.contains("fts5")
}

/// Drop and rebuild both full-text indexes over `chunks` from scratch.
#[cfg(test)]
async fn rebuild_chunk_fts(db: &Db) -> anyhow::Result<()> {
    warn!("rebuilding the full-text indexes over chunks");
    for sql in [
        "DROP TRIGGER IF EXISTS chunks_fts_ai",
        "DROP TRIGGER IF EXISTS chunks_fts_ad",
        "DROP TRIGGER IF EXISTS chunks_fts_au",
    ] {
        sqlx::query(sql).execute(db).await?;
    }
    drop_chunk_bigram_index(db).await?;
    sqlx::query("DROP TABLE IF EXISTS chunks_fts")
        .execute(db)
        .await?;
    sqlx::raw_sql(
        "CREATE VIRTUAL TABLE chunks_fts USING fts5(
             content, tokenize='trigram', content='chunks', content_rowid='rowid'
         );
         CREATE VIRTUAL TABLE chunks_fts_bi USING fts5(
             search_text, tokenize='unicode61', content='chunks', content_rowid='rowid'
         );
         CREATE TRIGGER chunks_fts_ai AFTER INSERT ON chunks BEGIN
             INSERT INTO chunks_fts(rowid, content) VALUES (new.rowid, new.content);
         END;
         CREATE TRIGGER chunks_fts_ad AFTER DELETE ON chunks BEGIN
             INSERT INTO chunks_fts(chunks_fts, rowid, content) VALUES('delete', old.rowid, old.content);
         END;
         CREATE TRIGGER chunks_fts_au AFTER UPDATE ON chunks BEGIN
             INSERT INTO chunks_fts(chunks_fts, rowid, content) VALUES('delete', old.rowid, old.content);
             INSERT INTO chunks_fts(rowid, content) VALUES (new.rowid, new.content);
         END;
         CREATE TRIGGER chunks_fts_bi_ai AFTER INSERT ON chunks BEGIN
             INSERT INTO chunks_fts_bi(rowid, search_text) VALUES (new.rowid, new.search_text);
         END;
         CREATE TRIGGER chunks_fts_bi_ad AFTER DELETE ON chunks BEGIN
             INSERT INTO chunks_fts_bi(chunks_fts_bi, rowid, search_text) VALUES('delete', old.rowid, old.search_text);
         END;
         CREATE TRIGGER chunks_fts_bi_au AFTER UPDATE ON chunks BEGIN
             INSERT INTO chunks_fts_bi(chunks_fts_bi, rowid, search_text) VALUES('delete', old.rowid, old.search_text);
             INSERT INTO chunks_fts_bi(rowid, search_text) VALUES (new.rowid, new.search_text);
         END;
         INSERT INTO chunks_fts(chunks_fts) VALUES('rebuild');
         INSERT INTO chunks_fts_bi(chunks_fts_bi) VALUES('rebuild');",
    )
    .execute(db)
    .await
    .map_err(|e| anyhow::anyhow!("failed to rebuild the chunk full-text indexes: {e}"))?;
    Ok(())
}

/// Create — or repair — the CJK bigram index over `chunks.search_text`.
///
/// The trigram index cannot match terms shorter than three characters, so
/// two-character Chinese words (方法, 模型…) were unreachable. This adds a
/// second FTS table over a bigram-expanded column, backfills existing rows and
/// rebuilds the index once.
///
/// `content_rowid` must name the INTEGER rowid column of the content table.
/// The first version of this migration wrote `content_rowid='search_text'` — a
/// TEXT column — so FTS5 read a string as a row id: on any non-empty library
/// the rebuild failed with SQLITE_CORRUPT_VTAB ("database disk image is
/// malformed") and the app could not start at all. Note the broken table is
/// created *before* the rebuild fails, so it survives on disk and existing
/// databases have to be repaired, not just new ones created correctly.
/// Mark vectors that are actually the built-in hash placeholder as such.
///
/// Rows written before the labels were separated carry `BAAI/bge-small-zh-v1.5`
/// — the same label a real local endpoint reports — so they would be mistaken
/// for up-to-date embeddings and scored against real query vectors. Only rows
/// whose blob is bit-for-bit the hash of their own chunk content are relabelled,
/// so genuinely embedded rows are left alone. One-off, guarded by a flag.
async fn relabel_placeholder_embeddings(db: &Db) -> anyhow::Result<()> {
    let done: Option<(String,)> =
        sqlx::query_as("SELECT value FROM settings WHERE key = 'embeddings.placeholder_relabeled'")
            .fetch_optional(db)
            .await
            .map_err(|e| anyhow::anyhow!("failed to read the placeholder relabel flag: {e}"))?;
    if done.is_some() {
        return Ok(());
    }

    let rows: Vec<(String, Vec<u8>, String)> = sqlx::query_as(
        "SELECT e.chunk_id, e.vector, c.content FROM embeddings e \
         JOIN chunks c ON c.id = e.chunk_id WHERE e.model = ?",
    )
    .bind(crate::ai::embedder::RECOMMENDED_LOCAL_MODEL)
    .fetch_all(db)
    .await
    .map_err(|e| anyhow::anyhow!("failed to read embeddings for relabelling: {e}"))?;

    let mut relabeled = 0usize;
    let mut tx = db
        .begin()
        .await
        .map_err(|e| anyhow::anyhow!("failed to start the relabel: {e}"))?;
    for (chunk_id, blob, content) in rows {
        let stored = crate::ai::embedder::blob_to_vector(&blob);
        if stored == crate::ai::embedder::generate_fallback_embedding(&content) {
            sqlx::query("UPDATE embeddings SET model = ? WHERE chunk_id = ?")
                .bind(crate::ai::embedder::PLACEHOLDER_MODEL)
                .bind(&chunk_id)
                .execute(&mut *tx)
                .await
                .map_err(|e| anyhow::anyhow!("failed to relabel placeholder vector {chunk_id}: {e}"))?;
            relabeled += 1;
        }
    }
    tx.commit()
        .await
        .map_err(|e| anyhow::anyhow!("failed to commit the relabel: {e}"))?;

    // Bookkeeping is best-effort: failing to record the flag must not abort
    // startup. The relabel is idempotent, so the worst case is a repeat scan.
    let now = crate::core::time::now_iso();
    if let Err(e) = sqlx::query(
        "INSERT OR REPLACE INTO settings (key, value, updated_at) \
         VALUES ('embeddings.placeholder_relabeled', '1', ?)",
    )
    .bind(&now)
    .execute(db)
    .await
    {
        warn!(error = %e, "could not record the placeholder relabel; it will run again next start");
    }

    if relabeled > 0 {
        warn!(relabeled, "placeholder vectors relabelled; they will be re-embedded on the next index");
    }
    Ok(())
}

async fn migrate_chunk_bigram_index(db: &Db) -> anyhow::Result<()> {
    const CREATE: &str = "CREATE VIRTUAL TABLE chunks_fts_bi USING fts5(
                search_text,
                tokenize='unicode61',
                content='chunks', content_rowid='rowid'
            )";
    const TRIGGERS: [&str; 3] = [
        "CREATE TRIGGER IF NOT EXISTS chunks_fts_bi_ai AFTER INSERT ON chunks BEGIN
            INSERT INTO chunks_fts_bi(rowid, search_text) VALUES (new.rowid, new.search_text);
        END",
        "CREATE TRIGGER IF NOT EXISTS chunks_fts_bi_ad AFTER DELETE ON chunks BEGIN
            INSERT INTO chunks_fts_bi(chunks_fts_bi, rowid, search_text) VALUES('delete', old.rowid, old.search_text);
        END",
        "CREATE TRIGGER IF NOT EXISTS chunks_fts_bi_au AFTER UPDATE ON chunks BEGIN
            INSERT INTO chunks_fts_bi(chunks_fts_bi, rowid, search_text) VALUES('delete', old.rowid, old.search_text);
            INSERT INTO chunks_fts_bi(rowid, search_text) VALUES (new.rowid, new.search_text);
        END",
    ];

    add_column_if_missing(db, "chunks", "search_text", "TEXT NOT NULL DEFAULT ''")
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for chunks.search_text: {}", e))?;

    let existing: Option<(String,)> =
        sqlx::query_as("SELECT sql FROM sqlite_master WHERE type='table' AND name='chunks_fts_bi'")
            .fetch_optional(db)
            .await
            .map_err(|e| anyhow::anyhow!("failed to read the chunks_fts_bi definition: {e}"))?;
    let broken = existing.as_ref().is_some_and(|(sql,)| {
        sql.contains("content_rowid='search_text'") || sql.contains("content_rowid=\"search_text\"")
    });

    if broken {
        warn!("repairing chunks_fts_bi: stored definition has an invalid content_rowid");
        drop_chunk_bigram_index(db).await?;
    }

    let pending: Vec<(i64, String)> =
        sqlx::query_as("SELECT rowid, content FROM chunks WHERE search_text = ''")
            .fetch_all(db)
            .await
            .map_err(|e| anyhow::anyhow!("failed to read chunks for the search_text backfill: {e}"))?;
    if !pending.is_empty() {
        // One transaction: the backfill touches every chunk, so committing per
        // row would write a WAL frame per row and leave a half-migrated index
        // behind if the app is killed mid-way.
        info!(rows = pending.len(), "backfilling chunks.search_text");
        let mut tx = db
            .begin()
            .await
            .map_err(|e| anyhow::anyhow!("failed to start the search_text backfill: {e}"))?;
        for (rowid, content) in pending {
            sqlx::query("UPDATE chunks SET search_text = ? WHERE rowid = ?")
                .bind(crate::ai::query::bigram_index_text(&content))
                .bind(rowid)
                .execute(&mut *tx)
                .await
                .map_err(|e| {
                    anyhow::anyhow!("failed to backfill chunks.search_text for rowid {rowid}: {e}")
                })?;
        }
        tx.commit()
            .await
            .map_err(|e| anyhow::anyhow!("failed to commit the search_text backfill: {e}"))?;
    }

    // Any write to `chunks` from here on is safe: the broken triggers are gone.
    let created = existing.is_none() || broken;
    if created && !broken {
        info!("creating chunks_fts_bi (CJK bigram index)");
    }
    if created {
        sqlx::query(CREATE)
            .execute(db)
            .await
            .map_err(|e| anyhow::anyhow!("failed to create chunks_fts_bi: {e}"))?;
    }

    for sql in TRIGGERS {
        sqlx::query(sql)
            .execute(db)
            .await
            .map_err(|e| anyhow::anyhow!("chunks_fts_bi trigger setup failed: {e}"))?;
    }

    // Only when the index was just created from scratch: otherwise every app
    // start would re-index the whole library for nothing.
    if created {
        sqlx::query("INSERT INTO chunks_fts_bi(chunks_fts_bi) VALUES('rebuild')")
            .execute(db)
            .await
            .map_err(|e| anyhow::anyhow!("failed to rebuild chunks_fts_bi: {e}"))?;
    }

    Ok(())
}

async fn recover_layout_shadow_tables(db: &Db) -> anyhow::Result<()> {
    // A previous non-atomic table rebuild could leave data in *_new while
    // the canonical table was recreated empty. Recover it before checking
    // schemas so a startup interruption cannot silently lose AI layouts.
    let mut tx = db.begin().await?;
    let has_layouts_new: Option<(i64,)> = sqlx::query_as(
        "SELECT count(*) FROM sqlite_master WHERE type='table' AND name='paper_layouts_new'",
    ).fetch_optional(&mut *tx).await?;
    if has_layouts_new.map(|v| v.0).unwrap_or(0) > 0 {
        sqlx::query("INSERT OR IGNORE INTO paper_layouts (paper_id,source_hash,model,prompt_version,layout_json,complete,total_pages,done_pages,frontmatter_json,updated_at,created_at) SELECT paper_id,source_hash,model,prompt_version,layout_json,complete,total_pages,done_pages,frontmatter_json,COALESCE(updated_at,''),created_at FROM paper_layouts_new").execute(&mut *tx).await?;
        sqlx::query("DROP TABLE paper_layouts_new").execute(&mut *tx).await?;
    }
    let has_pages_new: Option<(i64,)> = sqlx::query_as(
        "SELECT count(*) FROM sqlite_master WHERE type='table' AND name='paper_layout_pages_new'",
    ).fetch_optional(&mut *tx).await?;
    if has_pages_new.map(|v| v.0).unwrap_or(0) > 0 {
        sqlx::query("INSERT OR IGNORE INTO paper_layout_pages (paper_id,page,status,page_json,diagnostics_json,request_json,origin,updated_at) SELECT paper_id,page,status,page_json,diagnostics_json,request_json,origin,COALESCE(updated_at,'') FROM paper_layout_pages_new").execute(&mut *tx).await?;
        sqlx::query("DROP TABLE paper_layout_pages_new").execute(&mut *tx).await?;
    }
    tx.commit().await?;
    Ok(())
}

async fn migrate_layout_tables_for_crr(db: &Db) -> anyhow::Result<()> {
    let mut tx = db.begin().await?;
    let layouts_sql: Option<(String,)> = sqlx::query_as(
        "SELECT sql FROM sqlite_master WHERE type='table' AND name='paper_layouts'",
    ).fetch_optional(&mut *tx).await?;
    if let Some((sql,)) = layouts_sql {
        if !sql.contains("created_at TEXT NOT NULL DEFAULT ''") {
            sqlx::query("CREATE TABLE paper_layouts_new (
                paper_id TEXT PRIMARY KEY NOT NULL,
                source_hash TEXT NOT NULL DEFAULT '',
                model TEXT NOT NULL DEFAULT '',
                prompt_version TEXT NOT NULL DEFAULT '',
                layout_json TEXT NOT NULL DEFAULT '{}',
                complete INTEGER NOT NULL DEFAULT 1,
                total_pages INTEGER NOT NULL DEFAULT 0,
                done_pages INTEGER NOT NULL DEFAULT 0,
                frontmatter_json TEXT NOT NULL DEFAULT '{}',
                updated_at TEXT DEFAULT '',
                created_at TEXT NOT NULL DEFAULT ''
            )").execute(&mut *tx).await?;
            sqlx::query("INSERT INTO paper_layouts_new (paper_id,source_hash,model,prompt_version,layout_json,complete,total_pages,done_pages,frontmatter_json,updated_at,created_at)
                SELECT paper_id,source_hash,model,prompt_version,layout_json,complete,total_pages,done_pages,frontmatter_json,COALESCE(updated_at,''),created_at FROM paper_layouts").execute(&mut *tx).await?;
            sqlx::query("DROP TABLE paper_layouts").execute(&mut *tx).await?;
            sqlx::query("ALTER TABLE paper_layouts_new RENAME TO paper_layouts").execute(&mut *tx).await?;
        }
    }
    let pages_sql: Option<(String,)> = sqlx::query_as(
        "SELECT sql FROM sqlite_master WHERE type='table' AND name='paper_layout_pages'",
    ).fetch_optional(&mut *tx).await?;
    if let Some((sql,)) = pages_sql {
        if !sql.contains("updated_at TEXT NOT NULL DEFAULT ''") {
            sqlx::query("CREATE TABLE paper_layout_pages_new (
                paper_id TEXT NOT NULL,
                page INTEGER NOT NULL,
                status TEXT NOT NULL DEFAULT 'pending',
                page_json TEXT NOT NULL DEFAULT '{}',
                diagnostics_json TEXT NOT NULL DEFAULT '{}',
                request_json TEXT NOT NULL DEFAULT '{}',
                origin TEXT NOT NULL DEFAULT 'local-model',
                updated_at TEXT NOT NULL DEFAULT '',
                PRIMARY KEY (paper_id, page)
            )").execute(&mut *tx).await?;
            sqlx::query("INSERT INTO paper_layout_pages_new (paper_id,page,status,page_json,diagnostics_json,request_json,origin,updated_at)
                SELECT paper_id,page,status,page_json,diagnostics_json,request_json,origin,COALESCE(updated_at,'') FROM paper_layout_pages").execute(&mut *tx).await?;
            sqlx::query("DROP TABLE paper_layout_pages").execute(&mut *tx).await?;
            sqlx::query("ALTER TABLE paper_layout_pages_new RENAME TO paper_layout_pages").execute(&mut *tx).await?;
            sqlx::query("CREATE INDEX IF NOT EXISTS idx_paper_layout_pages_paper ON paper_layout_pages(paper_id, page)").execute(&mut *tx).await?;
        }
    }
    tx.commit().await?;
    Ok(())
}

async fn migrate_layout_page_storage(db: &Db, app_data_dir: &Path) -> anyhow::Result<()> {
    let rows: Vec<(String, i64, String, String)> = sqlx::query_as(
        "SELECT paper_id, page, page_json, diagnostics_json FROM paper_layout_pages",
    )
    .fetch_all(db)
    .await?;
    for (paper_id, page, json, diagnostics) in rows {
        let Ok(mut result) = serde_json::from_str::<crate::pdf::layout::LayoutPageResult>(&json) else {
            continue;
        };
        let needs_diagnostics = result.diagnostics.is_some() || result.error.is_some();
        let mut changed = needs_diagnostics;
        for block in &mut result.blocks {
            let Some(asset) = block.asset.clone() else { continue };
            let path = std::path::Path::new(&asset);
            if path.is_absolute() {
                if let Ok(rel) = path.strip_prefix(app_data_dir) {
                    let rel = rel.to_string_lossy().replace('\\', "/");
                    block.markdown = block.markdown.replace(&asset, &rel);
                    block.asset = Some(rel);
                    changed = true;
                }
            }
        }
        if !changed {
            continue;
        }
        let diagnostics = if needs_diagnostics {
            serde_json::to_string(&serde_json::json!({
                "diagnostics": result.diagnostics,
                "error": result.error,
            })).unwrap_or_else(|_| diagnostics.clone())
        } else {
            diagnostics
        };
        result.diagnostics = None;
        result.error = None;
        let page_json = serde_json::to_string(&result)?;
        sqlx::query(
            "UPDATE paper_layout_pages SET page_json = ?, diagnostics_json = ? WHERE paper_id = ? AND page = ?",
        )
        .bind(page_json)
        .bind(diagnostics)
        .bind(&paper_id)
        .bind(page)
        .execute(db)
        .await?;
    }
    Ok(())
}

pub async fn init(app_handle: &tauri::AppHandle) -> anyhow::Result<Db> {
    let app_data_dir = app_handle
        .path()
        .app_data_dir()
        .map_err(|e| anyhow::anyhow!("failed to get app data dir: {}", e))?;

    std::fs::create_dir_all(&app_data_dir)?;

    // If the user previously imported an offline seed, move it into place
    // before opening the database. The old database/blobs are backed up.
    let seed_import_outcome = apply_pending_seed_import(&app_data_dir).await?;

    let db_path = app_data_dir.join("siku.db");
    info!("database path: {:?}", db_path);

    let options = SqliteConnectOptions::new()
        .filename(&db_path)
        .create_if_missing(true)
        .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
        .synchronous(sqlx::sqlite::SqliteSynchronous::Normal);

    let resource_dir = app_handle.path().resource_dir().ok();
    let ext_path = crsqlite_extension_path(resource_dir)?;
    let ext_escaped = ext_path.to_string_lossy().replace('\'', "''");
    let load_sql = format!(
        "SELECT load_extension('{}', 'sqlite3_crsqlite_init')",
        ext_escaped
    );
    info!("crsqlite extension path: {:?}", ext_path);

    // CRITICAL: keep connections alive for the whole process lifetime.
    // sqlx's default max_lifetime is 30 minutes (and idle_timeout 10 min):
    // when the pool's reaper closes an expired connection, CR-SQLite's
    // prepared statements on it are never finalized, sqlite3_close() panics
    // inside sqlx (SQLITE_BUSY "unable to close due to unfinalized
    // statements"), and the tokio worker crash takes the whole app down —
    // exactly "app crashes ~30 min after launch". Connections are only closed
    // by the shutdown cleanup, which runs crsql_finalize() on each one first.
    let db = SqlitePoolOptions::new()
        .max_connections(5)
        .max_lifetime(None)
        .idle_timeout(None)
        .after_connect(move |conn, _meta| {
            let load = load_sql.clone();
            Box::pin(async move {
                let mut handle = conn.lock_handle().await?;
                let raw = handle.as_raw_handle().as_ptr();
                let rc = unsafe { libsqlite3_sys::sqlite3_enable_load_extension(raw, 1) };
                if rc != libsqlite3_sys::SQLITE_OK {
                    return Err(sqlx::Error::Io(std::io::Error::new(
                        std::io::ErrorKind::Other,
                        format!("sqlite3_enable_load_extension failed: {}", rc),
                    )));
                }
                drop(handle);
                sqlx::query(&load).execute(&mut *conn).await?;
                Ok(())
            })
        })
        .connect_with(options)
        .await?;

    // Initialize schema if tables don't exist (data persists across restarts)
    info!("initializing schema from schema_init.sql");
    sqlx::query(SCHEMA_INIT_SQL).execute(&db).await?;
    // AI 综述表（run/卡片/分节）须在 register_crr_tables 之前建表。
    sqlx::raw_sql(crate::core::review_store::SCHEMA_SQL).execute(&db).await?;

    // Migration: sync_outbox gains the relay message_id so outbox retries
    // re-deposit with the same id (relay-side idempotent dedupe) (added 2026-08-31)
    add_column_if_missing(&db, "sync_outbox", "message_id", "TEXT")
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for sync_outbox.message_id: {}", e))?;

    // Migration: outbox gains troubleshooting metadata for the "待投递" UI
    // (kind/summary/last_error/last_attempt_at). The ciphertext stays
    // untouched; summary is captured from the plaintext changeset at enqueue.
    for (column, definition) in [
        ("kind", "TEXT NOT NULL DEFAULT 'changeset'"),
        ("summary", "TEXT"),
        ("last_error", "TEXT"),
        ("last_attempt_at", "TEXT"),
    ] {
        add_column_if_missing(&db, "sync_outbox", column, definition)
            .await
            .map_err(|e| anyhow::anyhow!("migration failed for sync_outbox.{column}: {e}"))?;
    }

    // Migration: add tags/translation columns to annotations (added 2026-06-19)
    add_column_if_missing(&db, "annotations", "tags", "TEXT DEFAULT '[]'")
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for annotations.tags: {}", e))?;
    add_column_if_missing(&db, "annotations", "translation", "TEXT")
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for annotations.translation: {}", e))?;

    // Migration: structure metadata on chunks (added 2026-09-12). Existing rows
    // keep the defaults; a re-index fills the real values.
    add_column_if_missing(&db, "chunks", "section_path", "TEXT")
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for chunks.section_path: {}", e))?;
    add_column_if_missing(&db, "chunks", "block_type", "TEXT NOT NULL DEFAULT 'prose'")
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for chunks.block_type: {}", e))?;
    add_column_if_missing(&db, "chunks", "is_tail", "INTEGER NOT NULL DEFAULT 0")
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for chunks.is_tail: {}", e))?;

    // Migration: soft-delete (trash) support for papers (added 2026-08-16)
    add_column_if_missing(&db, "papers", "deleted_at", "TEXT")
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for papers.deleted_at: {}", e))?;
    // Migration: read status + favorite for papers (added 2026-08-16)
    add_column_if_missing(&db, "papers", "is_favorite", "INTEGER NOT NULL DEFAULT 0")
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for papers.is_favorite: {}", e))?;
    add_column_if_missing(&db, "papers", "read_status", "TEXT NOT NULL DEFAULT 'unread'")
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for papers.read_status: {}", e))?;
    // Migration: track the last time a paper was opened in the reader (added 2026-08-17)
    add_column_if_missing(&db, "papers", "last_read_at", "TEXT")
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for papers.last_read_at: {}", e))?;

    // Migration: backfill structured creators from the legacy authors/editor
    // JSON columns (added 2026-08-16). Runs only when the table is empty.
    {
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM creators")
            .fetch_one(&db)
            .await?;
        if count == 0 {
            crate::core::paper_service::backfill_creators(&db)
                .await
                .map_err(|e| anyhow::anyhow!("failed to backfill creators: {e}"))?;
        }
    }

    // Migration: add reasoning_content column to chat_messages (added 2026-08-07)
    add_column_if_missing(&db, "chat_messages", "reasoning_content", "TEXT")
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for chat_messages.reasoning_content: {}", e))?;

    // Migration: token usage breakdown for assistant messages
    add_column_if_missing(&db, "chat_messages", "tokens_in", "INTEGER")
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for chat_messages.tokens_in: {}", e))?;
    add_column_if_missing(&db, "chat_messages", "tokens_in_hit", "INTEGER")
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for chat_messages.tokens_in_hit: {}", e))?;
    add_column_if_missing(&db, "chat_messages", "tokens_out", "INTEGER")
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for chat_messages.tokens_out: {}", e))?;

    // Migration: human-facing body for a message whose model-facing content
    // carries hidden context (remote file paths/extracted text). NULL = use
    // `content` (the historical default).
    add_column_if_missing(&db, "chat_messages", "display_content", "TEXT")
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for chat_messages.display_content: {}", e))?;

    // Migration: image attachments on chat messages (added 2026-08-25)
    add_column_if_missing(&db, "chat_messages", "attachments", "TEXT")
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for chat_messages.attachments: {}", e))?;
    // Message tagging (2026-09): 经验/私域知识/闲聊 markers set from the
    // bubble action bar; None = untagged.
    add_column_if_missing(&db, "chat_messages", "user_tag", "TEXT")
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for chat_messages.user_tag: {}", e))?;
    // Message origin (2026-11): which device/working dir produced a turn.
    // Historical metadata only — the path is never used as a sandbox root, it
    // just lets the agent know that a synced earlier turn ran elsewhere.
    add_column_if_missing(&db, "chat_messages", "origin_device_id", "TEXT NOT NULL DEFAULT ''")
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for chat_messages.origin_device_id: {}", e))?;
    add_column_if_missing(&db, "chat_messages", "origin_device_name", "TEXT NOT NULL DEFAULT ''")
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for chat_messages.origin_device_name: {}", e))?;
    add_column_if_missing(&db, "chat_messages", "origin_working_dir", "TEXT NOT NULL DEFAULT ''")
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for chat_messages.origin_working_dir: {}", e))?;
    // The new columns make an already-registered CRR's triggers stale. Refresh
    // now (no-op for non-CRRs) so an UPDATE between here and the optional-table
    // registration below cannot fail with "expected N values, got M" — e.g.
    // when optional sync is currently off but the table is still a CRR from an
    // earlier run that crashed before dropping it.
    refresh_stale_crr_triggers(&db, "chat_messages").await?;

    // Migration: sync chat_sessions columns added for agent features
    add_column_if_missing(&db, "chat_sessions", "llm_models", "TEXT")
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for chat_sessions.llm_models: {}", e))?;
    add_column_if_missing(&db, "chat_sessions", "approval_config", "TEXT")
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for chat_sessions.approval_config: {}", e))?;
    add_column_if_missing(&db, "chat_sessions", "max_loops", "INTEGER")
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for chat_sessions.max_loops: {}", e))?;
    add_column_if_missing(&db, "chat_sessions", "max_tokens", "INTEGER DEFAULT 28000")
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for chat_sessions.max_tokens: {}", e))?;
    // Migration: chat_sessions.max_tokens used to be the conversation context
    // budget; it now means the per-round OUTPUT cap sent to the LLM API
    // (NULL = follow the model config). Move legacy values to the new
    // context_budget column, then clear max_tokens. Runs only when the column
    // is first added — otherwise every restart would wipe user-set caps.
    let had_context_budget = column_exists(&db, "chat_sessions", "context_budget").await?;
    add_column_if_missing(&db, "chat_sessions", "context_budget", "INTEGER")
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for chat_sessions.context_budget: {}", e))?;
    if !had_context_budget {
        // The UPDATE below fires the CR-SQLite update trigger; if this DB was
        // registered as a CRR before some columns were added, the stale
        // trigger aborts the statement with "expected N values, got M".
        refresh_stale_crr_triggers(&db, "chat_sessions").await?;
        sqlx::query(
            "UPDATE chat_sessions SET context_budget = max_tokens, max_tokens = NULL \
             WHERE max_tokens IS NOT NULL"
        )
        .execute(&db)
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for chat_sessions max_tokens resemantic: {}", e))?;
    }
    // Migration: legacy column defaults (max_loops 10 / context_budget 28000)
    // were hard-stored into every session row, shadowing the global defaults.
    // NULL means "follow the global default" (now 100 / 0 = unlimited), so
    // clear rows still carrying exactly the legacy defaults; user-tuned
    // values survive.
    {
        refresh_stale_crr_triggers(&db, "chat_sessions").await?;
        sqlx::query("UPDATE chat_sessions SET max_loops = NULL WHERE max_loops = 10")
            .execute(&db)
            .await
            .map_err(|e| anyhow::anyhow!("migration failed for chat_sessions.max_loops legacy default: {}", e))?;
        sqlx::query("UPDATE chat_sessions SET context_budget = NULL WHERE context_budget = 28000")
            .execute(&db)
            .await
            .map_err(|e| anyhow::anyhow!("migration failed for chat_sessions.context_budget legacy default: {}", e))?;
    }
    add_column_if_missing(&db, "chat_sessions", "max_memory_rounds", "INTEGER DEFAULT 10")
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for chat_sessions.max_memory_rounds: {}", e))?;
    add_column_if_missing(&db, "chat_sessions", "memory_file_path", "TEXT")
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for chat_sessions.memory_file_path: {}", e))?;
    add_column_if_missing(&db, "chat_sessions", "is_pinned", "INTEGER DEFAULT 0")
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for chat_sessions.is_pinned: {}", e))?;
    add_column_if_missing(&db, "chat_sessions", "sort_order", "INTEGER DEFAULT 0")
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for chat_sessions.sort_order: {}", e))?;
    // Archived sessions hide from the sidebar list (restorable). Synced like
    // the other session metadata, so archiving on one device archives everywhere.
    add_column_if_missing(&db, "chat_sessions", "archived", "INTEGER NOT NULL DEFAULT 0")
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for chat_sessions.archived: {}", e))?;
    add_column_if_missing(&db, "chat_sessions", "icon", "TEXT")
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for chat_sessions.icon: {}", e))?;
    add_column_if_missing(&db, "chat_sessions", "color", "TEXT")
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for chat_sessions.color: {}", e))?;

    // Migration: domain (pet) sessions used to pin {"mode":"manual"} at
    // creation. Approval is now governed by the user's global
    // default_approval (pet panel shield), so clear that pin — NULL falls
    // back to the global default at runtime. Idempotent.
    refresh_stale_crr_triggers(&db, "chat_sessions").await?;
    sqlx::query(
        "UPDATE chat_sessions SET approval_config = NULL \
         WHERE domain IS NOT NULL AND approval_config = '{\"mode\":\"manual\"}'"
    )
    .execute(&db)
    .await
    .map_err(|e| anyhow::anyhow!("migration failed for chat_sessions.domain approval unpin: {}", e))?;

    // Migration: LLM provider pool (replaces scattered llm.* settings and app_settings.default_llm)
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS llm_providers (
            id TEXT PRIMARY KEY,
            name TEXT NOT NULL DEFAULT '',
            provider TEXT NOT NULL DEFAULT '',
            model TEXT NOT NULL DEFAULT '',
            api_key TEXT NOT NULL DEFAULT '',
            base_url TEXT NOT NULL DEFAULT '',
            proxy TEXT,
            max_tokens INTEGER DEFAULT 4096,
            temperature REAL DEFAULT 0.7,
            extra_body TEXT,
            is_default INTEGER DEFAULT 0,
            sort_order INTEGER DEFAULT 0,
            created_at TEXT NOT NULL DEFAULT '',
            updated_at TEXT NOT NULL DEFAULT ''
        )"
    )
    .execute(&db)
    .await?;
    sqlx::query("CREATE INDEX IF NOT EXISTS idx_llm_providers_default ON llm_providers(is_default)")
        .execute(&db)
        .await?;
    add_column_if_missing(&db, "chat_sessions", "llm_provider_ids", "TEXT")
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for chat_sessions.llm_provider_ids: {}", e))?;
    add_column_if_missing(&db, "chat_sessions", "memory_dir", "TEXT")
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for chat_sessions.memory_dir: {}", e))?;
    add_column_if_missing(&db, "chat_sessions", "skills_dir", "TEXT")
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for chat_sessions.skills_dir: {}", e))?;
    // Per-session mounted skills (JSON array of names). Only mounted skills
    // register as tools — unmounted skill descriptions never reach the LLM.
    add_column_if_missing(&db, "chat_sessions", "selected_skills", "TEXT")
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for chat_sessions.selected_skills: {}", e))?;

    // Migration: sessions that opted into the memory family (memory_write in
    // their explicit tool list) also get the history-recall tool; NULL lists
    // already mean "all tools" and need nothing (added 2026-10-14).
    sqlx::query(
        "UPDATE chat_sessions SET tools_enabled = json_insert(tools_enabled, '$[#]', 'memory_recall') \
         WHERE json_valid(tools_enabled) \
           AND tools_enabled LIKE '%memory_write%' \
           AND tools_enabled NOT LIKE '%memory_recall%'",
    )
    .execute(&db)
    .await
    .map_err(|e| anyhow::anyhow!("migration failed for chat_sessions memory_recall tool: {}", e))?;

    // Migration: sessions created with "select all tools" stored the full
    // picker list explicitly — which froze them out of every tool added
    // later (browser_*, research_topic_create, set_app_theme, …). Normalize
    // those lists to 'null' (= all tools, future-proof). Custom subsets are
    // untouched: they deliberately excluded something (added 2026-11-04).
    {
        const LEGACY_FULL_TOOL_SET: &[&str] = &[
            "paper_search", "paper_read", "paper_snapshot", "paper_import", "search_library",
            "note_read", "note_write", "knowledge_query", "knowledge_create",
            "memory_read", "memory_write", "memory_recall",
            "web_fetch", "web_search", "translate",
            "file_read", "file_list", "file_grep", "file_glob", "file_write", "file_edit",
            "bash", "task_list", "task_output", "task_stop",
            "ask_user", "read_media_file",
        ];
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT id, tools_enabled FROM chat_sessions \
             WHERE json_valid(tools_enabled) AND tools_enabled != 'null'",
        )
        .fetch_all(&db)
        .await
        .map_err(|e| anyhow::anyhow!("migration scan failed for chat_sessions tools_enabled: {}", e))?;
        for (id, raw) in rows {
            let Ok(list) = serde_json::from_str::<Vec<String>>(&raw) else {
                continue;
            };
            let is_legacy_select_all = !list.is_empty()
                && LEGACY_FULL_TOOL_SET.iter().all(|t| list.iter().any(|x| x == t));
            if is_legacy_select_all {
                sqlx::query("UPDATE chat_sessions SET tools_enabled = 'null' WHERE id = ?")
                    .bind(&id)
                    .execute(&db)
                    .await
                    .map_err(|e| anyhow::anyhow!("migration failed normalizing tools_enabled: {}", e))?;
            }
        }
    }

    // Migration: agent_steps for ReAct iterations (added 2026-08-07; rebuilt
    // into the CRR-compatible shape 2026-11 so the reasoning process syncs
    // with chat history). CRRs require a non-nullable PK and forbid checked
    // FKs and NOT NULL columns without DEFAULT — the legacy shape had all
    // three, so legacy tables are rebuilt below. Session deletion cascades
    // explicitly in chat::delete_chat_session / agent session delete.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS agent_steps (
            id TEXT PRIMARY KEY NOT NULL,
            session_id TEXT NOT NULL DEFAULT '',
            message_id TEXT,
            step_index INTEGER NOT NULL DEFAULT 0,
            reasoning_content TEXT,
            tool_calls TEXT,
            narration TEXT,
            created_at TEXT NOT NULL DEFAULT ''
        )"
    )
    .execute(&db)
    .await?;
    // Legacy DBs predate these columns; add them before the rebuild copies
    // rows by name.
    add_column_if_missing(&db, "agent_steps", "message_id", "TEXT")
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for agent_steps.message_id: {}", e))?;
    add_column_if_missing(&db, "agent_steps", "narration", "TEXT")
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for agent_steps.narration: {}", e))?;
    // Rebuild legacy tables (checked FKs / nullable PK). The table has never
    // been a CRR, so rewriting the shape leaves no sync tombstones.
    let steps_fk_count: (i64,) =
        sqlx::query_as("SELECT count(*) FROM pragma_foreign_key_list('agent_steps')")
            .fetch_one(&db)
            .await?;
    let steps_id_not_null = {
        let info = sqlx::query("PRAGMA table_info(agent_steps)")
            .fetch_all(&db)
            .await?;
        info.iter().any(|r| {
            r.try_get::<String, _>("name").map(|n| n == "id").unwrap_or(false)
                && r.try_get::<i64, _>("notnull").unwrap_or(0) == 1
        })
    };
    if steps_fk_count.0 > 0 || !steps_id_not_null {
        info!("running migration: rebuild agent_steps to the CRR-compatible shape");
        sqlx::query("ALTER TABLE agent_steps RENAME TO agent_steps_old")
            .execute(&db)
            .await?;
        sqlx::query(
            "CREATE TABLE agent_steps (
                id TEXT PRIMARY KEY NOT NULL,
                session_id TEXT NOT NULL DEFAULT '',
                message_id TEXT,
                step_index INTEGER NOT NULL DEFAULT 0,
                reasoning_content TEXT,
                tool_calls TEXT,
                narration TEXT,
                created_at TEXT NOT NULL DEFAULT ''
            )"
        )
        .execute(&db)
        .await?;
        sqlx::query(
            "INSERT INTO agent_steps (id, session_id, message_id, step_index, reasoning_content, tool_calls, narration, created_at)
             SELECT id, session_id, message_id, step_index, reasoning_content, tool_calls, narration, created_at
             FROM agent_steps_old"
        )
        .execute(&db)
        .await?;
        sqlx::query("DROP TABLE agent_steps_old").execute(&db).await?;
    }
    sqlx::query("CREATE INDEX IF NOT EXISTS idx_agent_steps_session ON agent_steps(session_id)")
        .execute(&db)
        .await?;
    sqlx::query("CREATE INDEX IF NOT EXISTS idx_agent_steps_message ON agent_steps(message_id)")
        .execute(&db)
        .await?;

    // Migration: rebuild translation_cache into the CRR-compatible shape
    // (added 2026-11). The table joins OPTIONAL_SYNC_TABLES; CRRs require a
    // non-nullable primary key (SQLite's `TEXT PRIMARY KEY` stays nullable)
    // and forbid unique indices besides the PK. The rebuild normalizes ids
    // to content-addressed form (source_hash:model — matching cache::store),
    // so two devices translating the same text converge on one row instead
    // of colliding on the old (source_hash, model) unique index. Runs before
    // CRR registration — the table has never been a CRR, so rewriting ids
    // leaves no sync tombstones.
    let tc_info = sqlx::query("PRAGMA table_info(translation_cache)")
        .fetch_all(&db)
        .await?;
    let tc_id_not_null = tc_info.iter().any(|r| {
        r.try_get::<String, _>("name").map(|n| n == "id").unwrap_or(false)
            && r.try_get::<i64, _>("notnull").unwrap_or(0) == 1
    });
    if !tc_info.is_empty() && !tc_id_not_null {
        info!("running migration: rebuild translation_cache to the CRR-compatible shape");
        sqlx::query("ALTER TABLE translation_cache RENAME TO translation_cache_old")
            .execute(&db)
            .await?;
        sqlx::query(
            "CREATE TABLE translation_cache (
                id TEXT PRIMARY KEY NOT NULL,
                source_hash TEXT NOT NULL DEFAULT '',
                source_embedding BLOB,
                translation TEXT NOT NULL DEFAULT '',
                model TEXT NOT NULL DEFAULT '',
                created_at TEXT NOT NULL DEFAULT '',
                updated_at TEXT NOT NULL DEFAULT ''
            )"
        )
        .execute(&db)
        .await?;
        sqlx::query(
            "INSERT INTO translation_cache (id, source_hash, source_embedding, translation, model, created_at, updated_at)
             SELECT source_hash || ':' || model, source_hash, source_embedding, translation, model, created_at, updated_at
             FROM translation_cache_old"
        )
        .execute(&db)
        .await?;
        sqlx::query("DROP TABLE translation_cache_old").execute(&db).await?;
    }
    // The legacy unique index rides the old table into DROP above; recreate
    // the lookup index (plain, non-unique) on the current table.
    sqlx::query("DROP INDEX IF EXISTS idx_translation_cache_hash_unique")
        .execute(&db)
        .await
        .map_err(|e| anyhow::anyhow!("migration failed dropping translation_cache unique index: {}", e))?;
    sqlx::query("CREATE INDEX IF NOT EXISTS idx_translation_cache_hash ON translation_cache(source_hash, model)")
        .execute(&db)
        .await
        .map_err(|e| anyhow::anyhow!("migration failed creating translation_cache index: {}", e))?;

    // Migration: Codex-style projects (added 2026-08-09)
    add_column_if_missing(&db, "chat_sessions", "project_id", "TEXT")
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for chat_sessions.project_id: {}", e))?;
    // No default project is seeded: projects are explicit user choices,
    // sessions may be project-less, and projects are device-local (never in
    // the sync table lists — absolute paths are meaningless on other devices).
    add_column_if_missing(&db, "projects", "archived", "INTEGER NOT NULL DEFAULT 0")
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for projects.archived: {}", e))?;

    // Migration: per-session working directory (sandbox scope) + cron jobs (added 2026-08-09)
    add_column_if_missing(&db, "chat_sessions", "working_dir", "TEXT")
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for chat_sessions.working_dir: {}", e))?;
    add_column_if_missing(&db, "chat_sessions", "vision_provider_id", "TEXT")
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for chat_sessions.vision_provider_id: {}", e))?;
    add_column_if_missing(&db, "chat_sessions", "web_proxy", "TEXT")
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for chat_sessions.web_proxy: {}", e))?;
    add_column_if_missing(&db, "llm_providers", "is_vision", "INTEGER DEFAULT 0")
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for llm_providers.is_vision: {}", e))?;

    // Migration: cron_jobs 支持启用/禁用开关并记录最近触发时间 (added 2026-08-27)
    add_column_if_missing(&db, "cron_jobs", "enabled", "INTEGER DEFAULT 1")
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for cron_jobs.enabled: {}", e))?;
    add_column_if_missing(&db, "cron_jobs", "last_fired", "TEXT")
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for cron_jobs.last_fired: {}", e))?;
    add_column_if_missing(&db, "notes", "tags", "TEXT DEFAULT '[]'")
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for notes.tags: {}", e))?;
    add_column_if_missing(&db, "notes", "aliases", "TEXT DEFAULT '[]'")
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for notes.aliases: {}", e))?;
    add_column_if_missing(&db, "notes", "is_favorite", "INTEGER DEFAULT 0")
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for notes.is_favorite: {}", e))?;
    add_column_if_missing(&db, "notes", "is_folder", "INTEGER DEFAULT 0")
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for notes.is_folder: {}", e))?;
    // Privacy lock (UI gate): locked notes/folders require the vault password
    // to view. The flag syncs via CRDT like every other notes column.
    add_column_if_missing(&db, "notes", "is_locked", "INTEGER DEFAULT 0")
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for notes.is_locked: {}", e))?;
    // Global lock password (written to ALL vault rows): salted iterated SHA-256
    // hash + per-install salt. Synced so other devices verify the same password.
    add_column_if_missing(&db, "vaults", "lock_hash", "TEXT")
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for vaults.lock_hash: {}", e))?;
    add_column_if_missing(&db, "vaults", "lock_salt", "TEXT")
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for vaults.lock_salt: {}", e))?;

    // Migration: vaults (Obsidian-style note vaults, added 2026-08-09)
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS vaults (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            name TEXT NOT NULL UNIQUE,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        )"
    )
    .execute(&db)
    .await?;
    // (REFERENCES dropped here: SQLite's ADD COLUMN with a REFERENCES clause
    // requires a NULL default when foreign keys are enabled.)
    add_column_if_missing(&db, "notes", "vault_id", "INTEGER NOT NULL DEFAULT 1")
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for notes.vault_id: {}", e))?;
    sqlx::query("CREATE INDEX IF NOT EXISTS idx_notes_vault ON notes(vault_id)")
        .execute(&db)
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for idx_notes_vault: {e}"))?;
    crate::core::vault_service::ensure_defaults(&db)
        .await
        .map_err(|e| anyhow::anyhow!("failed to seed default vault: {e}"))?;
    add_column_if_missing(&db, "notes", "is_folder", "INTEGER DEFAULT 0")
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for notes.is_folder: {}", e))?;
    // Mark existing notes that already have children as folders (legacy data).
    refresh_stale_crr_triggers(&db, "notes").await?;
    sqlx::query(
        "UPDATE notes SET is_folder = 1 WHERE id IN \
         (SELECT DISTINCT parent_id FROM notes WHERE parent_id IS NOT NULL)"
    )
    .execute(&db)
    .await
    .map_err(|e| anyhow::anyhow!("migration failed for legacy folder marking: {e}"))?;

    // Migration: note_versions (AI-edit snapshots) + agent edit markers (added 2026-08-10)
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS note_versions (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            note_id TEXT NOT NULL REFERENCES notes(id) ON DELETE CASCADE,
            title TEXT NOT NULL,
            content TEXT NOT NULL DEFAULT '',
            edited_by TEXT NOT NULL DEFAULT 'agent',
            created_at TEXT NOT NULL
        )"
    )
    .execute(&db)
    .await?;
    sqlx::query("CREATE INDEX IF NOT EXISTS idx_note_versions_note ON note_versions(note_id)")
        .execute(&db)
        .await?;
    add_column_if_missing(&db, "notes", "agent_edited_at", "TEXT")
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for notes.agent_edited_at: {}", e))?;
    add_column_if_missing(&db, "notes", "agent_edit_count", "INTEGER DEFAULT 0")
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for notes.agent_edit_count: {}", e))?;
    // System folder marker + collection link for paper-mapped note trees.
    add_column_if_missing(&db, "notes", "is_system", "INTEGER DEFAULT 0")
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for notes.is_system: {}", e))?;
    add_column_if_missing(&db, "notes", "source_collection_id", "TEXT")
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for notes.source_collection_id: {}", e))?;
    add_column_if_missing(&db, "notes", "is_excerpt", "INTEGER DEFAULT 0")
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for notes.is_excerpt: {}", e))?;

    // Migration: pet domain sessions (built-in agents per page, added 2026-08-10)
    add_column_if_missing(&db, "chat_sessions", "domain", "TEXT")
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for chat_sessions.domain: {}", e))?;
    add_column_if_missing(&db, "chat_sessions", "context", "TEXT")
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for chat_sessions.context: {}", e))?;

    // Migration: Zotero-style paper metadata (added 2026-08-10)
    for (col, def) in [
        ("item_type", "TEXT DEFAULT 'journal'"),
        ("volume", "TEXT"),
        ("issue", "TEXT"),
        ("pages", "TEXT"),
        ("conference_name", "TEXT"),
        ("publisher", "TEXT"),
        ("place", "TEXT"),
        ("editor", "TEXT NOT NULL DEFAULT '[]'"),
        ("series", "TEXT"),
        ("edition", "TEXT"),
        ("isbn", "TEXT"),
        ("issn", "TEXT"),
        ("num_pages", "INTEGER"),
        ("archive_location", "TEXT"),
        ("call_number", "TEXT"),
        ("rights", "TEXT"),
    ] {
        add_column_if_missing(&db, "papers", col, def)
            .await
            .map_err(|e| anyhow::anyhow!("migration failed for papers.{col}: {e}"))?;
    }

    // Migration: separate the placeholder label from real model names.
    relabel_placeholder_embeddings(&db).await?;

    // Migration: Chinese-searchable bigram index for chunks (added 2026-09-12).
    if let Err(e) = migrate_chunk_bigram_index(&db).await {
        if !is_fts_corruption(&e) {
            return Err(e);
        }
        warn!(error = %e, "bigram index could not be maintained; rebuilding it from chunks");
        drop_chunk_bigram_index(&db).await?;
        migrate_chunk_bigram_index(&db)
            .await
            .map_err(|e| anyhow::anyhow!("bigram index rebuild failed: {e}"))?;
    }

    // Migration: chunks_fts → trigram tokenizer (added 2026-08-10).
    // The default unicode61 tokenizer treats CJK text (no spaces) as single
    // tokens, making Chinese keyword search effectively broken. Trigram
    // tokenizes into overlapping 3-char n-grams, which handles CJK well.
    // FTS5 virtual tables cannot be altered, so drop + recreate + rebuild.
    let chunks_fts_sql: Option<(String,)> =
        sqlx::query_as("SELECT sql FROM sqlite_master WHERE type='table' AND name='chunks_fts'")
            .fetch_optional(&db)
            .await
            .map_err(|e| anyhow::anyhow!("failed to read the chunks_fts definition: {e}"))?;
    if let Some((sql,)) = chunks_fts_sql {
        if !sql.contains("trigram") {
            info!("migrating chunks_fts to trigram tokenizer");
            sqlx::query("DROP TABLE chunks_fts")
                .execute(&db)
                .await
                .map_err(|e| anyhow::anyhow!("failed to drop chunks_fts: {e}"))?;
            sqlx::query(
                "CREATE VIRTUAL TABLE chunks_fts USING fts5(
                    content,
                    tokenize='trigram',
                    content='chunks', content_rowid='rowid'
                )"
            )
            .execute(&db)
            .await?;
            sqlx::query("INSERT INTO chunks_fts(chunks_fts) VALUES('rebuild')")
                .execute(&db)
                .await
                .map_err(|e| anyhow::anyhow!("failed to rebuild chunks_fts: {e}"))?;
            // Recreate the sync triggers (they were dropped with the table).
            sqlx::query("CREATE TRIGGER IF NOT EXISTS chunks_fts_ai AFTER INSERT ON chunks BEGIN
                INSERT INTO chunks_fts(rowid, content) VALUES (new.rowid, new.content);
            END")
                .execute(&db)
                .await?;
            sqlx::query("CREATE TRIGGER IF NOT EXISTS chunks_fts_ad AFTER DELETE ON chunks BEGIN
                INSERT INTO chunks_fts(chunks_fts, rowid, content) VALUES('delete', old.rowid, old.content);
            END")
                .execute(&db)
                .await?;
            sqlx::query("CREATE TRIGGER IF NOT EXISTS chunks_fts_au AFTER UPDATE ON chunks BEGIN
                INSERT INTO chunks_fts(chunks_fts, rowid, content) VALUES('delete', old.rowid, old.content);
                INSERT INTO chunks_fts(rowid, content) VALUES (new.rowid, new.content);
            END")
                .execute(&db)
                .await?;
            info!("chunks_fts migrated to trigram");
        }
    }

    // One-time FTS rebuild: the external-content FTS indexes existed but were
    // never populated; rebuild them once from the source tables.
    let fts_rebuilt: Option<(String,)> =
        sqlx::query_as("SELECT value FROM settings WHERE key = 'fts.rebuilt'")
            .fetch_optional(&db)
            .await
            .map_err(|e| anyhow::anyhow!("failed to read the fts.rebuilt flag: {e}"))?;
    if fts_rebuilt.is_none() {
        for table in ["papers_fts", "notes_fts", "chunks_fts", "knowledge_items_fts"] {
            if let Err(e) = sqlx::query(&format!("INSERT INTO {table}({table}) VALUES('rebuild')"))
                .execute(&db)
                .await
            {
                // Derived data again: log it and stay up rather than abort
                // startup. The index is repaired on demand instead.
                warn!(table, error = %e, "full-text index rebuild failed; continuing without it");
                continue;
            }
        }
        let now = crate::core::time::now_iso();
        sqlx::query("INSERT INTO settings (key, value, updated_at) VALUES ('fts.rebuilt', '1', ?)")
            .bind(&now)
            .execute(&db)
            .await?;
        info!("FTS indexes rebuilt");
    }

    // Migration: imports table now supports both local file imports and link imports.
    // SQLite cannot drop NOT NULL, so recreate the table if the new source_url column is missing.
    if !column_exists(&db, "imports", "source_url").await? {
        info!("migrating imports table to support source_url and nullable file_path");
        sqlx::query("ALTER TABLE imports RENAME TO imports_old")
            .execute(&db)
            .await
            .map_err(|e| anyhow::anyhow!("migration failed to rename imports: {e}"))?;
        sqlx::query(
            "CREATE TABLE imports (
                id TEXT PRIMARY KEY,
                file_path TEXT,
                source_url TEXT,
                paper_id TEXT,
                status TEXT NOT NULL,
                error TEXT,
                created_at TEXT NOT NULL,
                completed_at TEXT
            )"
        )
        .execute(&db)
        .await
        .map_err(|e| anyhow::anyhow!("migration failed to create imports: {e}"))?;
        sqlx::query(
            "INSERT INTO imports (id, file_path, source_url, paper_id, status, error, created_at, completed_at)
             SELECT id, file_path, NULL, paper_id, status, error, created_at, completed_at FROM imports_old"
        )
        .execute(&db)
        .await
        .map_err(|e| anyhow::anyhow!("migration failed to copy imports: {e}"))?;
        sqlx::query("DROP TABLE imports_old")
            .execute(&db)
            .await
            .map_err(|e| anyhow::anyhow!("migration failed to drop imports_old: {e}"))?;
    }

    // Migration: device-local settings table (added for multi-device sync phase 1).
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS device_settings (
            key TEXT PRIMARY KEY NOT NULL,
            value TEXT NOT NULL,
            updated_at TEXT NOT NULL DEFAULT ''
        )"
    )
    .execute(&db)
    .await?;

    // Remote IM channel (feishu/weixin) chat bindings. Synced (OPTIONAL) so
    // pairing approvals roam with the remote gateway when another device
    // takes over the connection. Pairing is per (channel, chat_id, user_id):
    // in a group chat each member must be approved individually, while
    // session_id is shared per chat.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS remote_chats (
            channel TEXT NOT NULL DEFAULT '',
            chat_id TEXT NOT NULL DEFAULT '',
            user_id TEXT NOT NULL DEFAULT '',
            user_name TEXT NOT NULL DEFAULT '',
            session_id TEXT,
            approved INTEGER NOT NULL DEFAULT 0,
            created_at TEXT NOT NULL DEFAULT '',
            updated_at TEXT NOT NULL DEFAULT '',
            grant_level TEXT NOT NULL DEFAULT 'full',
            PRIMARY KEY (channel, chat_id, user_id)
        )"
    )
    .execute(&db)
    .await?;
    // Existing DBs: older shapes (PK without user_id, or NOT NULL columns
    // without DEFAULTs — both CRR-incompatible) are rebuilt to the
    // canonical shape.
    migrate_remote_chats_schema(&db).await?;

    // Cross-device inbound message dedup (feishu/weixin). Synced (OPTIONAL)
    // so a standby device taking over the channel connection recognizes
    // server-redelivered backlog its predecessor already answered instead of
    // re-processing it. id = "<channel>:<msg_id>".
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS remote_msg_ids (
            id TEXT NOT NULL DEFAULT '',
            ts TEXT NOT NULL DEFAULT '',
            PRIMARY KEY (id)
        )"
    )
    .execute(&db)
    .await?;

    // Durable inbound ledger. `remote_msg_ids` prevents re-processing a
    // message id; this table additionally records the claimed/running/done
    // state of a turn so a crash or a redelivery cannot start it twice.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS remote_inbound (
            id TEXT NOT NULL DEFAULT '',
            channel TEXT NOT NULL DEFAULT '',
            chat_id TEXT NOT NULL DEFAULT '',
            user_id TEXT NOT NULL DEFAULT '',
            msg_id TEXT NOT NULL DEFAULT '',
            sent_at_ms INTEGER,
            state TEXT NOT NULL DEFAULT 'pending',
            turn_key TEXT NOT NULL DEFAULT '',
            claimed_at TEXT NOT NULL DEFAULT '',
            updated_at TEXT NOT NULL DEFAULT '',
            PRIMARY KEY (id)
        )"
    )
    .execute(&db)
    .await?;
    add_column_if_missing(&db, "remote_inbound", "turn_key", "TEXT NOT NULL DEFAULT ''")
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for remote_inbound.turn_key: {}", e))?;

    // One durable turn per batch, keyed by the sorted inbound ledger ids.
    // The per-message ledger stops duplicate messages; this stops the same
    // message set from starting two turns while the first is still running.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS remote_turns (
            turn_key TEXT NOT NULL DEFAULT '',
            channel TEXT NOT NULL DEFAULT '',
            chat_id TEXT NOT NULL DEFAULT '',
            msg_ids TEXT NOT NULL DEFAULT '',
            state TEXT NOT NULL DEFAULT 'running',
            claimed_at TEXT NOT NULL DEFAULT '',
            updated_at TEXT NOT NULL DEFAULT '',
            PRIMARY KEY (turn_key)
        )"
    )
    .execute(&db)
    .await?;

    // Single-writer lease per remote channel. The active device renews it;
    // a takeover uses the cursor recorded in the lease, not its own stale
    // local copy.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS remote_channel_lease (
            channel TEXT NOT NULL DEFAULT '',
            owner_device_id TEXT NOT NULL DEFAULT '',
            owner_name TEXT NOT NULL DEFAULT '',
            epoch INTEGER NOT NULL DEFAULT 0,
            cursor TEXT NOT NULL DEFAULT '',
            state_epoch INTEGER NOT NULL DEFAULT 0,
            updated_at TEXT NOT NULL DEFAULT '',
            expires_at TEXT NOT NULL DEFAULT '',
            PRIMARY KEY (channel)
        )"
    )
    .execute(&db)
    .await?;
    add_column_if_missing(&db, "remote_channel_lease", "state_epoch", "INTEGER NOT NULL DEFAULT 0")
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for remote_channel_lease.state_epoch: {}", e))?;

    // Inbound file artifacts: bytes live in the shared blob store, this row
    // is the synced, device-independent reference plus extracted text.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS remote_artifacts (
            artifact_id TEXT NOT NULL DEFAULT '',
            session_id TEXT NOT NULL DEFAULT '',
            channel TEXT NOT NULL DEFAULT '',
            chat_id TEXT NOT NULL DEFAULT '',
            msg_id TEXT NOT NULL DEFAULT '',
            name TEXT NOT NULL DEFAULT '',
            mime TEXT NOT NULL DEFAULT '',
            size INTEGER NOT NULL DEFAULT 0,
            hash TEXT NOT NULL DEFAULT '',
            ext TEXT NOT NULL DEFAULT '',
            extracted_text TEXT NOT NULL DEFAULT '',
            created_at TEXT NOT NULL DEFAULT '',
            PRIMARY KEY (artifact_id)
        )"
    )
    .execute(&db)
    .await?;

    // Per-turn system-prompt snapshots for the "查看本轮上下文" viewer.
    // Device-local on purpose: the assembled prompt is a function of this
    // device's settings/memory at send time and would just be sync weight.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS turn_contexts (
            id TEXT PRIMARY KEY NOT NULL,
            session_id TEXT NOT NULL,
            message_id TEXT NOT NULL,
            system_prompt TEXT NOT NULL,
            history TEXT,
            created_at TEXT NOT NULL
        )"
    )
    .execute(&db)
    .await?;
    // Existing DBs: the history column (the exact memory records sent with the
    // turn) was added after the table first shipped.
    add_column_if_missing(&db, "turn_contexts", "history", "TEXT").await?;

    // Migration: research_topics/research_sources join the CRR set — their
    // legacy shapes are CRR-incompatible. Rebuild + crash recovery lives in
    // migrate_research_crr_tables. (added 2026-10-14)
    migrate_research_crr_tables(&db).await?;
    // Migration: knowledge_domains/knowledge_items join the CRR set (same
    // treatment; also repairs the knowledge_items FTS triggers/index after a
    // rebuild). (added 2026-10-15)
    migrate_knowledge_crr_tables(&db).await?;
    // Migration: AI 表格列/综述/分类表加入 CRR 集合——旧形状有裸 NOT NULL 列
    // （无 DEFAULT），crsql_as_crr 会在启动时直接拒绝。重建为合规形状。
    // (added 2026-10-30)
    migrate_ai_feature_crr_tables(&db).await?;
    // Migration: note_links/paper_tags/paper_collections/related_papers 去受检
    // 外键——旧库带 REFERENCES ... ON DELETE CASCADE，crsql_as_crr 直接拒绝
    // （此前只能靠 scripts/fix-old-db-drop-fks.sql 手动修）。(added 2026-10-31)
    migrate_link_crr_tables(&db).await?;
    add_column_if_missing(&db, "research_sources", "relevance_score", "INTEGER").await?;
    add_column_if_missing(&db, "research_sources", "relevance_reason", "TEXT").await?;

    // Per-paper anchored paragraphs (page + bbox + text) for the reader's
    // dual-pane view. Device-local derived data: recomputed from the PDF on
    // demand, so no sync weight.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS paper_paragraphs (
            paper_id TEXT PRIMARY KEY NOT NULL,
            paragraphs TEXT NOT NULL,
            version INTEGER NOT NULL DEFAULT 1,
            created_at TEXT NOT NULL
        )"
    )
    .execute(&db)
    .await?;
    // Existing installs: the version column guards cache staleness across
    // extractor upgrades (geometry fixes change the paragraph output).
    add_column_if_missing(&db, "paper_paragraphs", "version", "INTEGER NOT NULL DEFAULT 1").await?;

    // Persistent translation batch jobs. Device-local; used by the task
    // center to restore progress after the reader unmounts or the app
    // restarts. Translation cache still owns the actual translated text.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS translation_jobs (
            request_id TEXT PRIMARY KEY NOT NULL,
            paper_id TEXT NOT NULL DEFAULT '',
            title TEXT NOT NULL DEFAULT '',
            target_lang TEXT NOT NULL DEFAULT '',
            total INTEGER NOT NULL DEFAULT 0,
            done INTEGER NOT NULL DEFAULT 0,
            failed INTEGER NOT NULL DEFAULT 0,
            status TEXT NOT NULL DEFAULT 'running',
            items_json TEXT NOT NULL DEFAULT '[]',
            created_at TEXT NOT NULL DEFAULT '',
            updated_at TEXT NOT NULL DEFAULT ''
        )",
    )
    .execute(&db)
    .await?;
    add_column_if_missing(&db, "translation_jobs", "kind", "TEXT NOT NULL DEFAULT 'text'").await?;
    sqlx::query("CREATE INDEX IF NOT EXISTS idx_translation_jobs_paper ON translation_jobs(paper_id)")
        .execute(&db)
        .await?;
    // A task cannot survive an app restart. Any row still marked running was
    // left by the previous process; surface it as interrupted instead of
    // pretending it is still progressing.
    sqlx::query("UPDATE translation_jobs SET status = 'interrupted' WHERE status = 'running'")
        .execute(&db)
        .await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS translation_job_items (
            request_id TEXT NOT NULL,
            item_key TEXT NOT NULL,
            source_text TEXT NOT NULL DEFAULT '',
            translated_text TEXT NOT NULL DEFAULT '',
            status TEXT NOT NULL DEFAULT 'pending',
            error TEXT NOT NULL DEFAULT '',
            updated_at TEXT NOT NULL DEFAULT '',
            PRIMARY KEY (request_id, item_key)
        )",
    ).execute(&db).await?;

    // Optional AI layout result cache. Device-local; source_hash +
    // prompt_version + model decide staleness. No sync.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS paper_layouts (
            paper_id TEXT PRIMARY KEY NOT NULL,
            source_hash TEXT NOT NULL DEFAULT '',
            model TEXT NOT NULL DEFAULT '',
            prompt_version TEXT NOT NULL DEFAULT '',
            layout_json TEXT NOT NULL DEFAULT '{}',
            complete INTEGER NOT NULL DEFAULT 1,
            total_pages INTEGER NOT NULL DEFAULT 0,
            done_pages INTEGER NOT NULL DEFAULT 0,
            frontmatter_json TEXT NOT NULL DEFAULT '{}',
            updated_at TEXT DEFAULT '',
            created_at TEXT NOT NULL DEFAULT ''
        )",
    )
    .execute(&db)
    .await?;
    add_column_if_missing(&db, "paper_layouts", "complete", "INTEGER NOT NULL DEFAULT 1").await?;
    add_column_if_missing(&db, "paper_layouts", "total_pages", "INTEGER NOT NULL DEFAULT 0").await?;
    add_column_if_missing(&db, "paper_layouts", "done_pages", "INTEGER NOT NULL DEFAULT 0").await?;
    add_column_if_missing(&db, "paper_layouts", "frontmatter_json", "TEXT NOT NULL DEFAULT '{}'").await?;
    add_column_if_missing(&db, "paper_layouts", "updated_at", "TEXT").await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS paper_layout_pages (
            paper_id TEXT NOT NULL,
            page INTEGER NOT NULL,
            status TEXT NOT NULL DEFAULT 'pending',
            page_json TEXT NOT NULL DEFAULT '{}',
            diagnostics_json TEXT NOT NULL DEFAULT '{}',
            request_json TEXT NOT NULL DEFAULT '{}',
            origin TEXT NOT NULL DEFAULT 'local-model',
            updated_at TEXT NOT NULL DEFAULT '',
            PRIMARY KEY (paper_id, page)
        )",
    )
    .execute(&db)
    .await?;
    add_column_if_missing(&db, "paper_layout_pages", "origin", "TEXT NOT NULL DEFAULT 'local-model'").await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_paper_layout_pages_paper ON paper_layout_pages(paper_id, page)",
    )
    .execute(&db)
    .await?;
    // Persisted per-block layout translations (currently structured tables).
    // Device-local: the source block ids and target language are stable, while
    // the translated Markdown can be regenerated at any time.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS paper_layout_translations (
            paper_id TEXT NOT NULL,
            block_id TEXT NOT NULL,
            target_lang TEXT NOT NULL,
            markdown TEXT NOT NULL DEFAULT '',
            updated_at TEXT NOT NULL DEFAULT '',
            PRIMARY KEY (paper_id, block_id, target_lang)
        )",
    )
    .execute(&db)
    .await?;

    // AI 表格列: per-(paper, column) extraction cells + reusable column
    // presets. 全部注册为 CRR 同步表：cells 是 LLM 抽取结果，换机器不应重跑。
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS ai_table_cells (
            paper_id TEXT NOT NULL,
            column_key TEXT NOT NULL,
            value TEXT NOT NULL DEFAULT '',
            status TEXT NOT NULL DEFAULT 'done',
            edited INTEGER NOT NULL DEFAULT 0,
            created_at TEXT NOT NULL DEFAULT '',
            updated_at TEXT NOT NULL DEFAULT '',
            PRIMARY KEY (paper_id, column_key)
        )"
    )
    .execute(&db)
    .await?;
    // P1: per-cell provenance (src page/section, model confidence) and the
    // "empty vs. absent" distinction. Syncs along with the cells.
    add_column_if_missing(&db, "ai_table_cells", "meta_json", "TEXT NOT NULL DEFAULT '{}'")
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for ai_table_cells.meta_json: {}", e))?;
    // Retrieval-term cache: a column's search terms are generated once (built-in
    // slot mapping or one LLM call) and reused across papers and runs.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS ai_table_term_cache (
            column_key TEXT PRIMARY KEY NOT NULL,
            terms_json TEXT NOT NULL DEFAULT '[]',
            source TEXT NOT NULL DEFAULT 'ai',
            updated_at TEXT NOT NULL DEFAULT ''
        )"
    )
    .execute(&db)
    .await?;
    // Audit trail: the passages that backed each cell, kept out of
    // ai_table_cells so the grid query stays small. Syncs along with the cells.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS ai_table_cell_evidence (
            paper_id TEXT NOT NULL,
            column_key TEXT NOT NULL,
            refs_json TEXT NOT NULL DEFAULT '[]',
            updated_at TEXT NOT NULL DEFAULT '',
            PRIMARY KEY (paper_id, column_key)
        )"
    )
    .execute(&db)
    .await?;

    sqlx::query(
        "CREATE TABLE IF NOT EXISTS ai_table_presets (
            id TEXT PRIMARY KEY NOT NULL,
            name TEXT NOT NULL DEFAULT '',
            columns_json TEXT NOT NULL DEFAULT '[]',
            created_at TEXT NOT NULL DEFAULT '',
            updated_at TEXT NOT NULL DEFAULT ''
        )"
    )
    .execute(&db)
    .await?;

    // AI 文献分类: one row per run (scope + confirmed taxonomy draft), one row
    // per paper assignment, and an applied-log that makes the whole run
    // revertible. Run history and rules/vocab sync as user assets; the
    // classification *result* itself lands in collections/tags/paper_*.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS ai_classify_runs (
            id TEXT PRIMARY KEY NOT NULL,
            scope_kind TEXT NOT NULL DEFAULT 'selection',
            scope_id TEXT,
            dimension TEXT NOT NULL DEFAULT '',
            target TEXT NOT NULL DEFAULT 'collection',
            engine TEXT NOT NULL DEFAULT 'batch',
            sample_size INTEGER,
            paper_ids_json TEXT NOT NULL DEFAULT '[]',
            groups_json TEXT NOT NULL DEFAULT '[]',
            provider_id TEXT,
            status TEXT NOT NULL DEFAULT 'draft',
            created_at TEXT NOT NULL DEFAULT '',
            applied_at TEXT,
            undone_at TEXT
        )"
    )
    .execute(&db)
    .await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS ai_classify_items (
            run_id TEXT NOT NULL,
            paper_id TEXT NOT NULL,
            group_name TEXT NOT NULL DEFAULT '',
            confidence REAL NOT NULL DEFAULT 0,
            reason TEXT NOT NULL DEFAULT '',
            status TEXT NOT NULL DEFAULT 'proposed',
            edited INTEGER NOT NULL DEFAULT 0,
            created_at TEXT NOT NULL DEFAULT '',
            PRIMARY KEY (run_id, paper_id)
        )"
    )
    .execute(&db)
    .await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS ai_classify_applied (
            run_id TEXT NOT NULL,
            kind TEXT NOT NULL,
            target_id TEXT NOT NULL,
            target_name TEXT NOT NULL DEFAULT '',
            paper_id TEXT NOT NULL DEFAULT '',
            created_new INTEGER NOT NULL DEFAULT 0,
            link_created INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (run_id, kind, target_id, paper_id)
        )"
    )
    .execute(&db)
    .await?;
    // P1: multi-label assignments, confidence-triage threshold, two-level
    // drafts and the cross-run incremental switch.
    add_column_if_missing(&db, "ai_classify_items", "labels_json", "TEXT NOT NULL DEFAULT '[]'")
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for ai_classify_items.labels_json: {}", e))?;
    add_column_if_missing(&db, "ai_classify_runs", "threshold", "REAL NOT NULL DEFAULT 0.75")
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for ai_classify_runs.threshold: {}", e))?;
    add_column_if_missing(&db, "ai_classify_runs", "two_level", "INTEGER NOT NULL DEFAULT 0")
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for ai_classify_runs.two_level: {}", e))?;
    add_column_if_missing(&db, "ai_classify_runs", "skip_existing", "INTEGER NOT NULL DEFAULT 0")
        .await
        .map_err(|e| anyhow::anyhow!("migration failed for ai_classify_runs.skip_existing: {}", e))?;
    // P2: unattended classification rules. A rule re-runs the same pipeline on
    // a schedule for NEW papers only (skip_existing) and applies just the
    // high-confidence assignments — the review queue stays human.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS ai_classify_rules (
            id TEXT PRIMARY KEY NOT NULL,
            name TEXT NOT NULL DEFAULT '',
            dimension TEXT NOT NULL DEFAULT '',
            target TEXT NOT NULL DEFAULT 'collection',
            scope_kind TEXT NOT NULL DEFAULT 'all',
            scope_id TEXT,
            max_groups INTEGER NOT NULL DEFAULT 8,
            threshold REAL NOT NULL DEFAULT 0.85,
            two_level INTEGER NOT NULL DEFAULT 1,
            reuse_existing INTEGER NOT NULL DEFAULT 1,
            cron TEXT NOT NULL DEFAULT '0 9 * * *',
            enabled INTEGER NOT NULL DEFAULT 1,
            provider_id TEXT,
            last_run_at TEXT,
            last_result TEXT,
            created_at TEXT NOT NULL DEFAULT '',
            updated_at TEXT NOT NULL DEFAULT ''
        )"
    )
    .execute(&db)
    .await?;

    // Per-(dimension, target) controlled vocabulary. `staged` = proposed by the
    // model but not yet promoted by the user; `rejected` is negative memory —
    // the term is never proposed again for that dimension.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS ai_classify_vocab (
            id TEXT PRIMARY KEY NOT NULL,
            dimension TEXT NOT NULL DEFAULT '',
            target TEXT NOT NULL DEFAULT '',
            path TEXT NOT NULL DEFAULT '',
            status TEXT NOT NULL DEFAULT 'staged',
            source TEXT NOT NULL DEFAULT 'ai',
            created_at TEXT NOT NULL DEFAULT '',
            updated_at TEXT NOT NULL DEFAULT ''
        )"
    )
    .execute(&db)
    .await?;

    // Per-paper figure/table metadata (page, label, caption, image bbox) for
    // the agent's paper_snapshot tool. Device-local derived data like
    // paper_paragraphs: rebuilt from the PDF when the paper is indexed, so no
    // sync weight. `bbox`/`caption_bbox` are JSON [x0,y0,x1,y1] arrays in
    // display-frame PDF points (y-up); bbox is NULL for captions with no
    // matched image object (vector figures, drawn tables), and `image_path`
    // is filled lazily by paper_snapshot when it renders the crop.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS paper_figures (
            id TEXT PRIMARY KEY NOT NULL,
            paper_id TEXT NOT NULL,
            page INTEGER NOT NULL,
            kind TEXT NOT NULL DEFAULT 'figure',
            label TEXT NOT NULL DEFAULT '',
            caption TEXT NOT NULL DEFAULT '',
            bbox TEXT,
            caption_bbox TEXT,
            image_path TEXT,
            created_at TEXT NOT NULL
        )"
    )
    .execute(&db)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_paper_figures_paper ON paper_figures(paper_id)"
    )
    .execute(&db)
    .await?;
    // Which papers have had a figure-index attempt, and what it produced. This
    // is what separates "the index was never built" (backfill it) from "this
    // paper truly has no figure captions" (stop retrying) — device-local, like
    // the index itself.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS paper_figure_scans (
            paper_id TEXT PRIMARY KEY NOT NULL,
            figures INTEGER NOT NULL DEFAULT 0,
            scanned_at TEXT NOT NULL
        )"
    )
    .execute(&db)
    .await?;

    // Migration: grant the new paper_snapshot tool to existing literature/
    // research pet sessions — their tool allowlist (tools_enabled) was
    // persisted at session creation, before the tool existed (added 2026-09-23).
    // Idempotent string splice on the JSON array; NULL/'[]' keep their
    // meaning (no tools / unchanged) and are untouched.
    sqlx::query(
        "UPDATE chat_sessions
         SET tools_enabled = replace(tools_enabled, '\"paper_read\"', '\"paper_read\",\"paper_snapshot\"')
         WHERE domain IN ('literature_analyzer', 'research_tracker')
           AND tools_enabled LIKE '%\"paper_read\"%'
           AND tools_enabled NOT LIKE '%paper_snapshot%'"
    )
    .execute(&db)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_turn_contexts_message ON turn_contexts(message_id)"
    )
    .execute(&db)
    .await?;

    // Migration: multi-device sync preparation (added 2026-08-19).
    // Rebuilds vaults / note_versions with TEXT uuid PKs and drops the
    // UNIQUE(name) constraint on tags. Must run BEFORE CRR registration so
    // the triggers are created against the final table schemas.
    migrate_sync_schema_v2(&db)
        .await
        .map_err(|e| anyhow::anyhow!("sync schema v2 migration failed: {e}"))?;

    // Session artifact index (created for existing DBs; fresh installs get it
    // from schema_init.sql). Only metadata syncs — the bytes live in the blob
    // store and are requested through the existing attachment channel.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS session_artifacts (
            id TEXT PRIMARY KEY NOT NULL,
            session_id TEXT NOT NULL DEFAULT '',
            message_id TEXT NOT NULL DEFAULT '',
            hash TEXT NOT NULL DEFAULT '',
            ext TEXT NOT NULL DEFAULT '',
            name TEXT NOT NULL DEFAULT '',
            size INTEGER NOT NULL DEFAULT 0,
            created_at TEXT NOT NULL DEFAULT ''
        )",
    )
    .execute(&db)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_session_artifacts_session ON session_artifacts(session_id)",
    )
    .execute(&db)
    .await?;

    // Process files are local-only: the bytes stay in the user's working
    // directory. No CRR registration and no blob copy.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS session_process_files (
            id TEXT PRIMARY KEY NOT NULL,
            session_id TEXT NOT NULL DEFAULT '',
            message_id TEXT NOT NULL DEFAULT '',
            name TEXT NOT NULL DEFAULT '',
            path TEXT NOT NULL DEFAULT '',
            ext TEXT NOT NULL DEFAULT '',
            size INTEGER NOT NULL DEFAULT 0,
            modified_at_ms INTEGER,
            artifact_id TEXT NOT NULL DEFAULT '',
            created_at TEXT NOT NULL DEFAULT ''
        )",
    )
    .execute(&db)
    .await?;
    // Older builds enforced one row per (session, path); artifacts now need
    // one row per turn so the same file can belong to multiple replies.
    sqlx::query("DROP INDEX IF EXISTS idx_session_process_files_path")
        .execute(&db)
        .await?;
    add_column_if_missing(
        &db,
        "session_process_files",
        "artifact_id",
        "TEXT NOT NULL DEFAULT ''",
    )
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_session_process_files_message
         ON session_process_files(session_id, message_id)",
    )
    .execute(&db)
    .await?;

    // Projects join the optional sync tables; rebuild to the CRR shape and
    // make the folder path device-local BEFORE triggers are registered.
    migrate_projects_for_sync(&db)
        .await
        .map_err(|e| anyhow::anyhow!("projects sync migration failed: {e}"))?;

    // Providers join the optional sync tables; merge legacy random ids into
    // deterministic ones and rewire session/app references BEFORE triggers are
    // registered.
    migrate_llm_providers_for_sync(&db)
        .await
        .map_err(|e| anyhow::anyhow!("llm provider sync migration failed: {e}"))?;

    // Move API keys that only lived in chat_sessions.llm_models into the pool,
    // then fold the legacy app-level pointer into the pool's is_default star.
    migrate_inline_session_keys(&db)
        .await
        .map_err(|e| anyhow::anyhow!("inline session key migration failed: {e}"))?;
    migrate_default_provider_pointer(&db)
        .await
        .map_err(|e| anyhow::anyhow!("default provider pointer migration failed: {e}"))?;

    // Register core sync tables as CRDTs for multi-device sync.
    // This must happen AFTER all schema migrations so the CRR triggers match
    // the final table schemas. If columns are added after registration, the
    // triggers become stale and UPDATEs fail with "expected N values, got M".
    register_crr_tables(&db, CORE_SYNC_TABLES).await?;
    recover_layout_shadow_tables(&db).await?;
    migrate_layout_tables_for_crr(&db).await?;

    // Provision (or converge) the system "我的图书馆" folder for the default
    // vault. Must run AFTER CRR registration so the folder row is tracked as a
    // sync delta from day one; converging legacy random-id folders here also
    // makes every device settle on one deterministic folder id, so literature
    // notes never dangle under a folder the peer does not have.
    {
        let vault_id = crate::core::vault_service::get_current_vault_id(&db)
            .await
            .unwrap_or_else(|_| DEFAULT_VAULT_ID.to_string());
        if let Err(e) =
            crate::core::note_service::ensure_system_library_folder(&db, &vault_id).await
        {
            tracing::warn!(error = %e, "failed to provision system library folder");
        }
    }

    // Optionally register chat sessions/messages and global settings.
    let mut device_settings = crate::core::settings_service::load_device_settings(&db)
        .await
        .unwrap_or_default();

    // Device identity after a seed import:
    // - Same-machine restore (an old database existed): keep the current
    //   machine's device_id so its sync identity is preserved.
    // - Fresh install / new device (no old database): the seed carries the
    //   source device's id — that must NOT be reused, or both machines would
    //   collide in sync. Always mint a brand-new id instead, AND recast the
    //   cr-sqlite site_id for the same reason (a shared site_id collides
    //   version vectors and breaks sync in both directions).
    // - Normal startup (no import): only generate when the setting is empty.
    match &seed_import_outcome {
        SeedImportOutcome::Applied(Some(old_id)) => {
            if device_settings.device_id != *old_id {
                info!(
                    old_id = %old_id,
                    imported_id = %device_settings.device_id,
                    "preserving current device_id after seed import"
                );
                device_settings.device_id = old_id.clone();
            }
        }
        SeedImportOutcome::Applied(None) => {
            info!(
                imported_id = %device_settings.device_id,
                "fresh machine after seed import — minting new device_id"
            );
            device_settings.device_id = uuid::Uuid::new_v4().to_string();
            recast_crr_site_id(&db).await?;
        }
        SeedImportOutcome::None => {
            if device_settings.device_id.is_empty() {
                device_settings.device_id = uuid::Uuid::new_v4().to_string();
                info!(device_id = %device_settings.device_id, "generated new device_id");
            }
        }
    }
    if device_settings.device_id != crate::core::settings_service::cached_device_settings().device_id {
        let _ = crate::core::settings_service::save_device_settings(&db, &device_settings).await;
    }

    if device_settings.sync_optional_data {
        register_crr_tables(&db, OPTIONAL_SYNC_TABLES).await?;
        info!("optional sync tables registered");
    } else {
        info!("optional sync disabled");
    }
    migrate_layout_page_storage(&db, &app_data_dir).await?;

    // Providers may have arrived from a peer without a local default star
    // (`is_default` is device-local). Star the first one when none is set.
    if let Err(e) = crate::core::llm_provider_service::ensure_local_default_provider(&db).await {
        warn!(error = %e, "ensure local default llm provider failed");
    }

    info!("database initialized successfully");
    Ok(db)
}

/// Finalize CR-SQLite state and close the pool gracefully.
///
/// CR-SQLite keeps prepared statements open while the extension is loaded.
/// SQLite refuses to close a connection that still has unfinalized statements
/// (`SQLITE_BUSY`, code 5). Calling `SELECT crsql_finalize()` before closing
/// releases those statements.
///
/// To make shutdown deterministic this runs in two phases:
///  1. Poll-acquire EVERY pooled connection up to a hard deadline. A
///     connection that is still checked out when the deadline hits is owned by
///     a task that ignored the shutdown signal — the exit path aborts tracked
///     background tasks before calling this, so the deadline is only a safety
///     net.
///  2. Only once every connection is in hand (and finalized) is the pool
///     closed. Closing the pool while a connection is still checked out would
///     drop that connection without `crsql_finalize()` and panic inside sqlx
///     (`sqlite3_close` → SQLITE_BUSY "unable to close due to unfinalized
///     statements or unfinished backups").
pub async fn finalize_db(pool: &Db) -> anyhow::Result<()> {
    info!(
        pool_size = pool.size(),
        idle_connections = pool.num_idle(),
        checked_out = (pool.size() as usize).saturating_sub(pool.num_idle()),
        "finalizing CR-SQLite before shutdown"
    );

    // Poll-acquire every connection. A checked-out connection is returned by
    // its owner once the owner has observed the shutdown signal; keep retrying
    // so late returners still get finalized instead of being dropped raw by
    // pool.close().
    //
    // CRITICAL: never probe with `pool.acquire()` just to see if a new
    // connection appears — sqlx creates a NEW connection when no idle one is
    // available and `size < max_connections`. The old code did exactly this in
    // the "confirm" phase, which grew the pool from 4 to 5 on every shutdown
    // and then sat through two 2s timeouts (~4s of delay, and `held=5` in the
    // logs every single time). Instead, only call acquire() when
    // `pool.size()` is greater than the number of connections we already hold;
    // otherwise sleep briefly and re-check the pool size.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    let mut conns = Vec::new();
    // Number of consecutive quiet confirmations while every existing pool
    // connection is already held; two in a row means the pool is quiescent.
    let mut confirm_waits = 0u32;
    let mut waits = 0u32;
    loop {
        if tokio::time::Instant::now() >= deadline {
            info!(
                held = conns.len(),
                pool_size = pool.size(),
                "finalize acquisition deadline reached"
            );
            break;
        }
        if pool.size() as usize > conns.len() {
            // The pool holds a connection we don't have yet — either idle
            // (acquire returns it immediately) or checked out by a task that
            // hasn't observed the shutdown signal (acquire waits for it to be
            // returned, up to the timeout below).
            match tokio::time::timeout(std::time::Duration::from_secs(2), pool.acquire()).await {
                Ok(Ok(conn)) => {
                    conns.push(conn);
                    confirm_waits = 0;
                    waits = 0;
                }
                Ok(Err(e)) => {
                    info!("pool acquire returned error during finalize: {e}");
                    break;
                }
                Err(_) => {
                    waits += 1;
                    if waits % 5 == 0 {
                        info!(
                            held = conns.len(),
                            pool_size = pool.size(),
                            "finalize still waiting for connections to be returned"
                        );
                    }
                }
            }
        } else {
            // We hold every connection the pool currently has. A late
            // acquisition by another task first grows `pool.size()`, so just
            // wait a short moment and re-check — probing with acquire() here
            // would itself grow the pool (see comment above).
            confirm_waits += 1;
            if confirm_waits >= 2 {
                info!(
                    held = conns.len(),
                    pool_size = pool.size(),
                    "all existing connections acquired"
                );
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
    }

    info!(
        acquired = conns.len(),
        pool_size = pool.size(),
        checked_out_left = (pool.size() as usize).saturating_sub(conns.len()),
        "CR-SQLite connection acquisition complete"
    );

    for (i, conn) in conns.iter_mut().enumerate() {
        match sqlx::query("SELECT crsql_finalize()")
            .execute(&mut **conn)
            .await
        {
            Ok(_) => info!("connection {} finalized", i),
            Err(e) => tracing::error!("crsql_finalize failed for connection {}: {e}", i),
        }
    }

    // Return connections to the pool so close() can shut them down cleanly.
    drop(conns);

    // Every connection we could acquire has been finalized, so close()
    // completes immediately unless a connection is still checked out. The
    // timeout is a safety net for that case.
    match tokio::time::timeout(std::time::Duration::from_secs(30), pool.close()).await {
        Ok(()) => info!("database pool closed"),
        Err(_) => {
            tracing::error!(
                pool_size = pool.size(),
                idle_connections = pool.num_idle(),
                checked_out = (pool.size() as usize).saturating_sub(pool.num_idle()),
                "pool.close() timed out; a task is still holding a connection"
            );
            // Returning allows Tauri to finish its exit sequence; the leftover
            // connection is dropped by runtime shutdown. If it was never
            // finalized this panics inside sqlx — aborting tracked background
            // tasks before finalize is what prevents that.
        }
    }

    Ok(())
}

/// Fetch the `sql` text of a table's definition (empty string when missing).
async fn table_definition_sql(
    conn: &mut sqlx::SqliteConnection,
    name: &str,
) -> anyhow::Result<String> {
    let sql: Option<String> =
        sqlx::query_scalar("SELECT sql FROM sqlite_master WHERE type='table' AND name = ?")
            .bind(name)
            .fetch_optional(&mut *conn)
            .await?;
    Ok(sql.unwrap_or_default())
}

/// One table rebuild into a CRR-compatible shape, with recovery from
/// interrupted earlier attempts. (introduced 2026-10-14 for the research
/// tables after a startup crash on a stranded `research_sources_new`;
/// generalized 2026-10-15 for the knowledge tables)
///
/// Every rebuild runs in a single transaction, so a crash leaves no partial
/// state; a crash *outside* the transaction window (or a broken intermediate
/// build) can still strand a `<table>_new` copy, so the stranded copy is
/// resolved first:
/// - main table still legacy → the legacy data is authoritative, drop the
///   partial copy and rebuild cleanly;
/// - main table missing → adopt the stranded copy wholesale;
/// - main table already new-shaped (schema_init recreated it empty, or the
///   user added rows after the crash) → merge the stranded rows in
///   (OR IGNORE dedups by id) and drop the copy.
struct CrrRebuildSpec {
    /// Base table name; the rebuild copy is `<table>_new`.
    table: &'static str,
    /// CREATE TABLE statement for `<table>_new` (the compliant shape).
    new_ddl: &'static str,
    /// Full column list of the new shape (merge direction).
    cols: &'static str,
    /// Columns present in the legacy shape (copy direction).
    cols_legacy: &'static str,
    /// Decide from the sqlite_master DDL whether the table is legacy.
    is_legacy: fn(&str) -> bool,
    /// Indexes to recreate afterwards (must be IF NOT EXISTS).
    indexes: &'static [&'static str],
}

/// Run rebuild specs on ONE connection with FK enforcement off (the PRAGMAs
/// are per-connection). Returns per-spec whether the table was dropped and
/// recreated — callers must then recreate dependent objects whose lifetime
/// is tied to the table (e.g. FTS sync triggers).
async fn run_crr_rebuilds(db: &Db, specs: &[CrrRebuildSpec]) -> anyhow::Result<Vec<bool>> {
    let mut conn = db.acquire().await?;
    sqlx::query("PRAGMA foreign_keys = OFF").execute(&mut *conn).await?;
    // legacy_alter_table: renames must NOT rewrite REFERENCES in dependents.
    sqlx::query("PRAGMA legacy_alter_table = ON").execute(&mut *conn).await?;

    let mut replaced = Vec::with_capacity(specs.len());
    let mut result = Ok(());
    for spec in specs {
        match rebuild_table_for_crr(&mut conn, spec).await {
            Ok(r) => replaced.push(r),
            Err(e) => {
                result = Err(e);
                break;
            }
        }
    }

    sqlx::query("PRAGMA legacy_alter_table = OFF").execute(&mut *conn).await?;
    sqlx::query("PRAGMA foreign_keys = ON").execute(&mut *conn).await?;
    result.map(|_| replaced)
}

async fn rebuild_table_for_crr(
    conn: &mut sqlx::SqliteConnection,
    spec: &CrrRebuildSpec,
) -> anyhow::Result<bool> {
    let table = spec.table;
    let new_table = format!("{table}_new");
    let main_sql = table_definition_sql(&mut *conn, table).await?;
    let mut legacy = !main_sql.is_empty() && (spec.is_legacy)(&main_sql);
    let stranded = !table_definition_sql(&mut *conn, &new_table).await?.is_empty();
    let mut replaced = false;

    if stranded {
        if legacy {
            sqlx::query(&format!("DROP TABLE \"{new_table}\""))
                .execute(&mut *conn)
                .await
                .with_context(|| format!("{table}: drop stranded partial copy over legacy table"))?;
        } else if main_sql.is_empty() {
            sqlx::query(&format!("ALTER TABLE \"{new_table}\" RENAME TO \"{table}\""))
                .execute(&mut *conn)
                .await
                .with_context(|| format!("{table}: adopt stranded rebuild copy"))?;
            info!("{}: adopted stranded {}", table, new_table);
            legacy = false;
            replaced = true;
        } else {
            sqlx::query(&format!(
                "INSERT OR IGNORE INTO \"{table}\" ({cols}) SELECT {cols} FROM \"{new_table}\"",
                cols = spec.cols
            ))
            .execute(&mut *conn)
            .await
            .with_context(|| format!("{table}: merge stranded rebuild copy"))?;
            sqlx::query(&format!("DROP TABLE \"{new_table}\""))
                .execute(&mut *conn)
                .await
                .with_context(|| format!("{table}: drop merged rebuild copy"))?;
            info!("{}: merged stranded {} back", table, new_table);
            legacy = false;
            // The main table object survived — its triggers are intact.
        }
    }

    if legacy {
        let mut tx = conn.begin().await?;
        sqlx::query(spec.new_ddl)
            .execute(&mut *tx)
            .await
            .with_context(|| format!("{table}: create rebuild table"))?;
        sqlx::query(&format!(
            "INSERT INTO \"{new_table}\" ({cols}) SELECT {cols} FROM \"{table}\"",
            cols = spec.cols_legacy
        ))
        .execute(&mut *tx)
        .await
        .with_context(|| format!("{table}: copy legacy rows"))?;
        sqlx::query(&format!("DROP TABLE \"{table}\""))
            .execute(&mut *tx)
            .await
            .with_context(|| format!("{table}: drop legacy table"))?;
        sqlx::query(&format!("ALTER TABLE \"{new_table}\" RENAME TO \"{table}\""))
            .execute(&mut *tx)
            .await
            .with_context(|| format!("{table}: rename rebuild table"))?;
        tx.commit()
            .await
            .with_context(|| format!("{table}: commit rebuild"))?;
        info!("{}: rebuilt legacy table for CRR compatibility", table);
        replaced = true;
    }
    for index_sql in spec.indexes {
        sqlx::query(index_sql).execute(&mut *conn).await?;
    }
    Ok(replaced)
}

/// Rebuild the research-tracking tables into CRR-compatible shapes (added
/// 2026-10-14; see CrrRebuildSpec for the crash-recovery semantics). Legacy
/// shapes are CRR-incompatible: `research_sources` carries an FK to
/// research_topics plus CHECK constraints, `research_topics` has a nullable
/// `TEXT PRIMARY KEY` and NOT NULL columns without defaults. Fresh installs
/// get the compliant shapes from schema_init.sql directly.
async fn migrate_research_crr_tables(db: &Db) -> anyhow::Result<()> {
    const SOURCES_COLS: &str = "id, topic_id, source_type, source_id, title, authors, url, doi, status, metadata, relevance_score, relevance_reason, discovered_at, processed_at";
    const SOURCES_COLS_LEGACY: &str = "id, topic_id, source_type, source_id, title, authors, url, doi, status, metadata, discovered_at, processed_at";
    const TOPICS_COLS: &str = "id, name, description, keywords, status, created_at, updated_at";
    // sources first: its legacy FK targets research_topics.
    run_crr_rebuilds(db, &[
        CrrRebuildSpec {
            table: "research_sources",
            new_ddl:
                "CREATE TABLE research_sources_new (
                    id TEXT PRIMARY KEY NOT NULL,
                    topic_id TEXT NOT NULL DEFAULT '',
                    source_type TEXT NOT NULL DEFAULT '',
                    source_id TEXT,
                    title TEXT,
                    authors TEXT,
                    url TEXT,
                    doi TEXT,
                    status TEXT NOT NULL DEFAULT 'discovered',
                    metadata TEXT NOT NULL DEFAULT '{}',
                    relevance_score INTEGER,
                    relevance_reason TEXT,
                    discovered_at TEXT NOT NULL DEFAULT '',
                    processed_at TEXT
                )",
            cols: SOURCES_COLS,
            cols_legacy: SOURCES_COLS_LEGACY,
            is_legacy: |sql| sql.contains("REFERENCES research_topics"),
            indexes: &[
                "CREATE INDEX IF NOT EXISTS idx_rs_topic ON research_sources(topic_id)",
                "CREATE INDEX IF NOT EXISTS idx_rs_status ON research_sources(status)",
            ],
        },
        CrrRebuildSpec {
            table: "research_topics",
            new_ddl:
                "CREATE TABLE research_topics_new (
                    id TEXT PRIMARY KEY NOT NULL,
                    name TEXT NOT NULL DEFAULT '',
                    description TEXT,
                    keywords TEXT NOT NULL DEFAULT '[]',
                    status TEXT NOT NULL DEFAULT 'active',
                    created_at TEXT NOT NULL DEFAULT '',
                    updated_at TEXT NOT NULL DEFAULT ''
                )",
            cols: TOPICS_COLS,
            cols_legacy: TOPICS_COLS,
            is_legacy: |sql| !sql.contains("PRIMARY KEY NOT NULL"),
            indexes: &[],
        },
    ])
    .await
    .map(|_| ())
}

/// Rebuild the four link tables into CRR-compatible shapes (added 2026-10-31;
/// see CrrRebuildSpec for the crash-recovery semantics). Legacy shapes carry
/// checked FKs (`REFERENCES ... ON DELETE CASCADE`) that crsqlite refuses to
/// register as CRR — previously fixable only via the manual
/// scripts/fix-old-db-drop-fks.sql, so any DB created by an old version
/// crashed at startup. Fresh installs get the compliant shapes from
/// schema_init.sql directly.
async fn migrate_link_crr_tables(db: &Db) -> anyhow::Result<()> {
    run_crr_rebuilds(db, &[
        CrrRebuildSpec {
            table: "note_links",
            new_ddl:
                "CREATE TABLE note_links_new (
                    source_id TEXT NOT NULL,
                    target_id TEXT NOT NULL,
                    context TEXT,
                    created_at TEXT NOT NULL DEFAULT '',
                    PRIMARY KEY (source_id, target_id)
                )",
            cols: "source_id, target_id, context, created_at",
            cols_legacy: "source_id, target_id, context, created_at",
            is_legacy: |sql| sql.contains("REFERENCES"),
            indexes: &[],
        },
        CrrRebuildSpec {
            table: "paper_tags",
            new_ddl:
                "CREATE TABLE paper_tags_new (
                    paper_id TEXT NOT NULL,
                    tag_id TEXT NOT NULL,
                    PRIMARY KEY (paper_id, tag_id)
                )",
            cols: "paper_id, tag_id",
            cols_legacy: "paper_id, tag_id",
            is_legacy: |sql| sql.contains("REFERENCES"),
            indexes: &[],
        },
        CrrRebuildSpec {
            table: "paper_collections",
            new_ddl:
                "CREATE TABLE paper_collections_new (
                    paper_id TEXT NOT NULL,
                    collection_id TEXT NOT NULL,
                    PRIMARY KEY (paper_id, collection_id)
                )",
            cols: "paper_id, collection_id",
            cols_legacy: "paper_id, collection_id",
            is_legacy: |sql| sql.contains("REFERENCES"),
            indexes: &[],
        },
        CrrRebuildSpec {
            table: "related_papers",
            new_ddl:
                "CREATE TABLE related_papers_new (
                    paper_id TEXT NOT NULL,
                    related_id TEXT NOT NULL,
                    created_at TEXT NOT NULL DEFAULT '',
                    PRIMARY KEY (paper_id, related_id)
                )",
            cols: "paper_id, related_id, created_at",
            cols_legacy: "paper_id, related_id, created_at",
            is_legacy: |sql| sql.contains("REFERENCES"),
            indexes: &[
                "CREATE INDEX IF NOT EXISTS idx_related_paper ON related_papers(paper_id)",
                "CREATE INDEX IF NOT EXISTS idx_related_other ON related_papers(related_id)",
            ],
        },
    ])
    .await
    .map(|_| ())
}

/// Rebuild the knowledge-base tables into CRR-compatible shapes (added
/// 2026-10-15). Legacy shapes: `knowledge_items` carries an FK to
/// knowledge_domains, `knowledge_domains` has a CHECK on domain_type, and
/// both have nullable TEXT PKs plus NOT NULL columns without defaults.
///
/// When knowledge_items is replaced, its FTS sync triggers die with the drop
/// and the external-content index still maps the OLD rowids — recreate the
/// triggers and rebuild the index (statements mirror schema_init.sql; keep
/// in sync).
async fn migrate_knowledge_crr_tables(db: &Db) -> anyhow::Result<()> {
    const ITEMS_COLS: &str = "id, domain_id, title, content_type, content, source_type, source_id, metadata, tags, created_at, updated_at";
    const DOMAINS_COLS: &str = "id, name, domain_type, icon, color, sort_order, created_at, updated_at";
    // items first: its legacy FK targets knowledge_domains.
    let replaced = run_crr_rebuilds(db, &[
        CrrRebuildSpec {
            table: "knowledge_items",
            new_ddl:
                "CREATE TABLE knowledge_items_new (
                    id TEXT PRIMARY KEY NOT NULL,
                    domain_id TEXT NOT NULL DEFAULT '',
                    title TEXT NOT NULL DEFAULT '',
                    content_type TEXT NOT NULL DEFAULT 'note',
                    content TEXT,
                    source_type TEXT,
                    source_id TEXT,
                    metadata TEXT NOT NULL DEFAULT '{}',
                    tags TEXT NOT NULL DEFAULT '[]',
                    created_at TEXT NOT NULL DEFAULT '',
                    updated_at TEXT NOT NULL DEFAULT ''
                )",
            cols: ITEMS_COLS,
            cols_legacy: ITEMS_COLS,
            is_legacy: |sql| sql.contains("REFERENCES knowledge_domains"),
            indexes: &[
                "CREATE INDEX IF NOT EXISTS idx_ki_domain ON knowledge_items(domain_id)",
                "CREATE INDEX IF NOT EXISTS idx_ki_source ON knowledge_items(source_type, source_id)",
                "CREATE INDEX IF NOT EXISTS idx_ki_created ON knowledge_items(created_at)",
            ],
        },
        CrrRebuildSpec {
            table: "knowledge_domains",
            new_ddl:
                "CREATE TABLE knowledge_domains_new (
                    id TEXT PRIMARY KEY NOT NULL,
                    name TEXT NOT NULL DEFAULT '',
                    domain_type TEXT NOT NULL DEFAULT '',
                    icon TEXT,
                    color TEXT DEFAULT '#3b82f6',
                    sort_order INTEGER DEFAULT 0,
                    created_at TEXT NOT NULL DEFAULT '',
                    updated_at TEXT NOT NULL DEFAULT ''
                )",
            cols: DOMAINS_COLS,
            cols_legacy: DOMAINS_COLS,
            is_legacy: |sql| !sql.contains("PRIMARY KEY NOT NULL"),
            indexes: &[],
        },
    ])
    .await?;

    if replaced.first().copied().unwrap_or(false) {
        for trigger_sql in [
            "CREATE TRIGGER IF NOT EXISTS knowledge_items_fts_ai AFTER INSERT ON knowledge_items BEGIN
               INSERT INTO knowledge_items_fts(rowid, title, content) VALUES (new.rowid, new.title, new.content);
             END",
            "CREATE TRIGGER IF NOT EXISTS knowledge_items_fts_ad AFTER DELETE ON knowledge_items BEGIN
               INSERT INTO knowledge_items_fts(knowledge_items_fts, rowid, title, content) VALUES('delete', old.rowid, old.title, old.content);
             END",
            "CREATE TRIGGER IF NOT EXISTS knowledge_items_fts_au AFTER UPDATE ON knowledge_items BEGIN
               INSERT INTO knowledge_items_fts(knowledge_items_fts, rowid, title, content) VALUES('delete', old.rowid, old.title, old.content);
               INSERT INTO knowledge_items_fts(rowid, title, content) VALUES (new.rowid, new.title, new.content);
             END",
        ] {
            sqlx::query(trigger_sql)
                .execute(db)
                .await
                .context("knowledge_items: recreate FTS sync trigger")?;
        }
        sqlx::query("INSERT INTO knowledge_items_fts(knowledge_items_fts) VALUES('rebuild')")
            .execute(db)
            .await
            .context("knowledge_items: rebuild FTS index")?;
        info!("knowledge_items: recreated FTS triggers and rebuilt the index");
    }
    Ok(())
}

/// Rebuild the AI-feature tables (AI 表格列 / 综述 / 分类) into CRR-compatible
/// shapes (added 2026-10-30): their legacy shapes have NOT NULL columns
/// without defaults (created_at/updated_at and a few others), which
/// crsql_as_crr rejects at startup. PK columns are exempt from the rule;
/// `ai_classify_applied` is already compliant and untouched. The vocab table
/// additionally drops UNIQUE(dimension, target, path): CRDT merges cannot
/// enforce uniqueness (same reason tags dropped UNIQUE(name)); dedup is the
/// application layer's job.
async fn migrate_ai_feature_crr_tables(db: &Db) -> anyhow::Result<()> {
    run_crr_rebuilds(db, &[
        CrrRebuildSpec {
            table: "ai_table_cells",
            new_ddl:
                "CREATE TABLE ai_table_cells_new (
                    paper_id TEXT NOT NULL,
                    column_key TEXT NOT NULL,
                    value TEXT NOT NULL DEFAULT '',
                    status TEXT NOT NULL DEFAULT 'done',
                    edited INTEGER NOT NULL DEFAULT 0,
                    created_at TEXT NOT NULL DEFAULT '',
                    updated_at TEXT NOT NULL DEFAULT '',
                    meta_json TEXT NOT NULL DEFAULT '{}',
                    PRIMARY KEY (paper_id, column_key)
                )",
            cols: "paper_id, column_key, value, status, edited, created_at, updated_at, meta_json",
            cols_legacy: "paper_id, column_key, value, status, edited, created_at, updated_at",
            is_legacy: |sql| !sql.contains("created_at TEXT NOT NULL DEFAULT"),
            indexes: &[],
        },
        CrrRebuildSpec {
            table: "ai_table_term_cache",
            new_ddl:
                "CREATE TABLE ai_table_term_cache_new (
                    column_key TEXT PRIMARY KEY NOT NULL,
                    terms_json TEXT NOT NULL DEFAULT '[]',
                    source TEXT NOT NULL DEFAULT 'ai',
                    updated_at TEXT NOT NULL DEFAULT ''
                )",
            cols: "column_key, terms_json, source, updated_at",
            cols_legacy: "column_key, terms_json, source, updated_at",
            is_legacy: |sql| !sql.contains("updated_at TEXT NOT NULL DEFAULT"),
            indexes: &[],
        },
        CrrRebuildSpec {
            table: "ai_table_cell_evidence",
            new_ddl:
                "CREATE TABLE ai_table_cell_evidence_new (
                    paper_id TEXT NOT NULL,
                    column_key TEXT NOT NULL,
                    refs_json TEXT NOT NULL DEFAULT '[]',
                    updated_at TEXT NOT NULL DEFAULT '',
                    PRIMARY KEY (paper_id, column_key)
                )",
            cols: "paper_id, column_key, refs_json, updated_at",
            cols_legacy: "paper_id, column_key, refs_json, updated_at",
            is_legacy: |sql| !sql.contains("updated_at TEXT NOT NULL DEFAULT"),
            indexes: &[],
        },
        CrrRebuildSpec {
            table: "ai_table_presets",
            new_ddl:
                "CREATE TABLE ai_table_presets_new (
                    id TEXT PRIMARY KEY NOT NULL,
                    name TEXT NOT NULL DEFAULT '',
                    columns_json TEXT NOT NULL DEFAULT '[]',
                    created_at TEXT NOT NULL DEFAULT '',
                    updated_at TEXT NOT NULL DEFAULT ''
                )",
            cols: "id, name, columns_json, created_at, updated_at",
            cols_legacy: "id, name, columns_json, created_at, updated_at",
            is_legacy: |sql| !sql.contains("name TEXT NOT NULL DEFAULT"),
            indexes: &[],
        },
        CrrRebuildSpec {
            table: "review_runs",
            new_ddl:
                "CREATE TABLE review_runs_new (
                    id TEXT PRIMARY KEY NOT NULL,
                    status TEXT NOT NULL DEFAULT 'created',
                    stage TEXT NOT NULL DEFAULT 'read',
                    question TEXT NOT NULL DEFAULT '',
                    scope TEXT NOT NULL DEFAULT '',
                    language TEXT NOT NULL DEFAULT '中文',
                    target_words INTEGER NOT NULL DEFAULT 4000,
                    provider_id TEXT,
                    paper_ids_json TEXT NOT NULL DEFAULT '[]',
                    synthesis_json TEXT,
                    outline_json TEXT NOT NULL DEFAULT '[]',
                    evidence_registry_json TEXT NOT NULL DEFAULT '[]',
                    final_raw_markdown TEXT,
                    audit_json TEXT,
                    warnings_json TEXT NOT NULL DEFAULT '[]',
                    note_id TEXT,
                    error TEXT,
                    cancelled INTEGER NOT NULL DEFAULT 0,
                    created_at TEXT NOT NULL DEFAULT '',
                    updated_at TEXT NOT NULL DEFAULT ''
                )",
            cols: "id, status, stage, question, scope, language, target_words, provider_id, paper_ids_json, synthesis_json, outline_json, evidence_registry_json, final_raw_markdown, audit_json, warnings_json, note_id, error, cancelled, created_at, updated_at",
            cols_legacy: "id, status, stage, question, scope, language, target_words, provider_id, paper_ids_json, synthesis_json, outline_json, evidence_registry_json, final_raw_markdown, audit_json, warnings_json, note_id, error, cancelled, created_at, updated_at",
            is_legacy: |sql| !sql.contains("created_at TEXT NOT NULL DEFAULT"),
            indexes: &[],
        },
        CrrRebuildSpec {
            table: "review_paper_cards",
            new_ddl:
                "CREATE TABLE review_paper_cards_new (
                    run_id TEXT NOT NULL,
                    paper_id TEXT NOT NULL,
                    paper_index INTEGER NOT NULL DEFAULT 0,
                    title TEXT NOT NULL DEFAULT '',
                    authors TEXT NOT NULL DEFAULT '[]',
                    year INTEGER,
                    journal TEXT,
                    doi TEXT,
                    url TEXT,
                    abstract_text TEXT NOT NULL DEFAULT '',
                    source_chunks_json TEXT NOT NULL DEFAULT '[]',
                    source_kind TEXT NOT NULL DEFAULT 'unusable',
                    status TEXT NOT NULL DEFAULT 'pending',
                    chunk_count INTEGER NOT NULL DEFAULT 0,
                    abstract_chars INTEGER NOT NULL DEFAULT 0,
                    card_json TEXT,
                    cache_key TEXT NOT NULL DEFAULT '',
                    index_fingerprint TEXT NOT NULL DEFAULT '',
                    error TEXT,
                    created_at TEXT NOT NULL DEFAULT '',
                    updated_at TEXT NOT NULL DEFAULT '',
                    PRIMARY KEY (run_id, paper_id)
                )",
            cols: "run_id, paper_id, paper_index, title, authors, year, journal, doi, url, abstract_text, source_chunks_json, source_kind, status, chunk_count, abstract_chars, card_json, cache_key, index_fingerprint, error, created_at, updated_at",
            cols_legacy: "run_id, paper_id, paper_index, title, authors, year, journal, doi, url, abstract_text, source_chunks_json, source_kind, status, chunk_count, abstract_chars, card_json, cache_key, index_fingerprint, error, created_at, updated_at",
            is_legacy: |sql| !sql.contains("created_at TEXT NOT NULL DEFAULT"),
            indexes: &[
                "CREATE INDEX IF NOT EXISTS idx_review_cards_cache ON review_paper_cards(paper_id, cache_key, status)",
            ],
        },
        CrrRebuildSpec {
            table: "review_sections",
            new_ddl:
                "CREATE TABLE review_sections_new (
                    run_id TEXT NOT NULL,
                    section_index INTEGER NOT NULL,
                    plan_json TEXT NOT NULL DEFAULT '{}',
                    status TEXT NOT NULL DEFAULT 'pending',
                    raw_markdown TEXT NOT NULL DEFAULT '',
                    attempts INTEGER NOT NULL DEFAULT 0,
                    error TEXT,
                    updated_at TEXT NOT NULL DEFAULT '',
                    PRIMARY KEY (run_id, section_index)
                )",
            cols: "run_id, section_index, plan_json, status, raw_markdown, attempts, error, updated_at",
            cols_legacy: "run_id, section_index, plan_json, status, raw_markdown, attempts, error, updated_at",
            is_legacy: |sql| !sql.contains("updated_at TEXT NOT NULL DEFAULT"),
            indexes: &[],
        },
        CrrRebuildSpec {
            table: "ai_classify_runs",
            new_ddl:
                "CREATE TABLE ai_classify_runs_new (
                    id TEXT PRIMARY KEY NOT NULL,
                    scope_kind TEXT NOT NULL DEFAULT 'selection',
                    scope_id TEXT,
                    dimension TEXT NOT NULL DEFAULT '',
                    target TEXT NOT NULL DEFAULT 'collection',
                    engine TEXT NOT NULL DEFAULT 'batch',
                    sample_size INTEGER,
                    paper_ids_json TEXT NOT NULL DEFAULT '[]',
                    groups_json TEXT NOT NULL DEFAULT '[]',
                    provider_id TEXT,
                    status TEXT NOT NULL DEFAULT 'draft',
                    created_at TEXT NOT NULL DEFAULT '',
                    applied_at TEXT,
                    undone_at TEXT,
                    threshold REAL NOT NULL DEFAULT 0.75,
                    two_level INTEGER NOT NULL DEFAULT 0,
                    skip_existing INTEGER NOT NULL DEFAULT 0
                )",
            cols: "id, scope_kind, scope_id, dimension, target, engine, sample_size, paper_ids_json, groups_json, provider_id, status, created_at, applied_at, undone_at, threshold, two_level, skip_existing",
            cols_legacy: "id, scope_kind, scope_id, dimension, target, engine, sample_size, paper_ids_json, groups_json, provider_id, status, created_at, applied_at, undone_at",
            is_legacy: |sql| !sql.contains("created_at TEXT NOT NULL DEFAULT"),
            indexes: &[],
        },
        CrrRebuildSpec {
            table: "ai_classify_items",
            new_ddl:
                "CREATE TABLE ai_classify_items_new (
                    run_id TEXT NOT NULL,
                    paper_id TEXT NOT NULL,
                    group_name TEXT NOT NULL DEFAULT '',
                    confidence REAL NOT NULL DEFAULT 0,
                    reason TEXT NOT NULL DEFAULT '',
                    status TEXT NOT NULL DEFAULT 'proposed',
                    edited INTEGER NOT NULL DEFAULT 0,
                    created_at TEXT NOT NULL DEFAULT '',
                    labels_json TEXT NOT NULL DEFAULT '[]',
                    PRIMARY KEY (run_id, paper_id)
                )",
            cols: "run_id, paper_id, group_name, confidence, reason, status, edited, created_at, labels_json",
            cols_legacy: "run_id, paper_id, group_name, confidence, reason, status, edited, created_at",
            is_legacy: |sql| !sql.contains("created_at TEXT NOT NULL DEFAULT"),
            indexes: &[],
        },
        CrrRebuildSpec {
            table: "ai_classify_rules",
            new_ddl:
                "CREATE TABLE ai_classify_rules_new (
                    id TEXT PRIMARY KEY NOT NULL,
                    name TEXT NOT NULL DEFAULT '',
                    dimension TEXT NOT NULL DEFAULT '',
                    target TEXT NOT NULL DEFAULT 'collection',
                    scope_kind TEXT NOT NULL DEFAULT 'all',
                    scope_id TEXT,
                    max_groups INTEGER NOT NULL DEFAULT 8,
                    threshold REAL NOT NULL DEFAULT 0.85,
                    two_level INTEGER NOT NULL DEFAULT 1,
                    reuse_existing INTEGER NOT NULL DEFAULT 1,
                    cron TEXT NOT NULL DEFAULT '0 9 * * *',
                    enabled INTEGER NOT NULL DEFAULT 1,
                    provider_id TEXT,
                    last_run_at TEXT,
                    last_result TEXT,
                    created_at TEXT NOT NULL DEFAULT '',
                    updated_at TEXT NOT NULL DEFAULT ''
                )",
            cols: "id, name, dimension, target, scope_kind, scope_id, max_groups, threshold, two_level, reuse_existing, cron, enabled, provider_id, last_run_at, last_result, created_at, updated_at",
            cols_legacy: "id, name, dimension, target, scope_kind, scope_id, max_groups, threshold, two_level, reuse_existing, cron, enabled, provider_id, last_run_at, last_result, created_at, updated_at",
            is_legacy: |sql| !sql.contains("created_at TEXT NOT NULL DEFAULT"),
            indexes: &[],
        },
        CrrRebuildSpec {
            table: "ai_classify_vocab",
            new_ddl:
                "CREATE TABLE ai_classify_vocab_new (
                    id TEXT PRIMARY KEY NOT NULL,
                    dimension TEXT NOT NULL DEFAULT '',
                    target TEXT NOT NULL DEFAULT '',
                    path TEXT NOT NULL DEFAULT '',
                    status TEXT NOT NULL DEFAULT 'staged',
                    source TEXT NOT NULL DEFAULT 'ai',
                    created_at TEXT NOT NULL DEFAULT '',
                    updated_at TEXT NOT NULL DEFAULT ''
                )",
            cols: "id, dimension, target, path, status, source, created_at, updated_at",
            cols_legacy: "id, dimension, target, path, status, source, created_at, updated_at",
            is_legacy: |sql| !sql.contains("dimension TEXT NOT NULL DEFAULT"),
            indexes: &[],
        },
    ])
    .await
    .map(|_| ())
}



/// Provider row as read by the sync migration.
#[derive(sqlx::FromRow)]
struct LlmProviderSyncRow {
    id: String,
    name: String,
    provider: String,
    model: String,
    api_key: String,
    base_url: String,
    proxy: Option<String>,
    max_tokens: Option<i32>,
    temperature: Option<f64>,
    extra_body: Option<String>,
    is_default: Option<i64>,
    is_vision: Option<i64>,
    sort_order: Option<i64>,
    created_at: String,
    updated_at: String,
}

/// One-time provider migration for cross-device sync:
/// - rebuild `llm_providers` into the CRR shape (NOT NULL PK + defaults);
/// - rewrite legacy random ids to deterministic ids derived from
///   provider|base_url|model, merging duplicate configurations;
/// - rewire `chat_sessions.llm_provider_ids` / `vision_provider_id`,
///   `app_settings.default_llm_provider_id` and AI run records.
///
/// Idempotent via a device-local marker. `is_default` and `proxy` are NOT
/// written by the sync path (see `non_syncable_column`); the local default is
/// re-established after sync by `ensure_local_default_provider`.
async fn migrate_llm_providers_for_sync(db: &Db) -> anyhow::Result<()> {
    use std::collections::HashMap;
    use sqlx::Row;

    const MARKER: &str = "llm.providers.sync_v1";

    let cols = sqlx::query("PRAGMA table_info(llm_providers)").fetch_all(db).await?;
    if cols.is_empty() {
        return Ok(());
    }

    // Crash recovery: an interrupted rebuild may have left rows stranded while
    // startup recreated an empty table.
    let old_exists: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'llm_providers_old'",
    )
    .fetch_one(db)
    .await?;
    let mut recovered = false;
    if old_exists > 0 {
        sqlx::query(
            "INSERT OR IGNORE INTO llm_providers \
             (id, name, provider, model, api_key, base_url, proxy, max_tokens, temperature, \
              extra_body, is_default, is_vision, sort_order, created_at, updated_at) \
             SELECT id, name, provider, model, api_key, base_url, proxy, max_tokens, temperature, \
                    extra_body, is_default, is_vision, sort_order, created_at, updated_at \
             FROM llm_providers_old WHERE id IS NOT NULL",
        )
        .execute(db)
        .await?;
        sqlx::query("DROP TABLE llm_providers_old").execute(db).await?;
        recovered = true;
        info!("recovered stranded llm_providers_old rows after an interrupted migration");
    }

    let id_not_null = cols.iter().any(|r| {
        r.try_get::<String, _>("name").map(|n| n == "id").unwrap_or(false)
            && r.try_get::<i64, _>("notnull").unwrap_or(0) == 1
    });
    let defaults_ok = cols.iter().all(|r| {
        r.try_get::<i64, _>("pk").unwrap_or(0) > 0
            || r.try_get::<i64, _>("notnull").unwrap_or(0) == 0
            || r.try_get::<Option<String>, _>("dflt_value").unwrap_or(None).is_some()
    });
    let indexes: Vec<(Option<String>,)> = sqlx::query_as(
        "SELECT sql FROM sqlite_master WHERE type = 'index' AND tbl_name = 'llm_providers'",
    )
    .fetch_all(db)
    .await?;
    let has_unique = indexes.iter().any(|(sql,)| {
        sql.as_deref()
            .map(|s| s.to_uppercase().contains("UNIQUE"))
            .unwrap_or(false)
    });
    let shape_ok = id_not_null && defaults_ok && !has_unique;
    let marked = crate::core::settings_service::get_device_setting(db, MARKER)
        .await
        .map_err(|e| anyhow::anyhow!(e))?
        .is_some();
    if shape_ok && marked && !recovered {
        return Ok(());
    }

    let rows: Vec<LlmProviderSyncRow> = sqlx::query_as(
        "SELECT COALESCE(id, '') AS id, name, provider, model, api_key, base_url, proxy, \
                max_tokens, temperature, extra_body, is_default, is_vision, sort_order, \
                created_at, updated_at \
         FROM llm_providers",
    )
    .fetch_all(db)
    .await?;

    // Group by deterministic identity and pick a survivor per group.
    let mut groups: HashMap<String, Vec<LlmProviderSyncRow>> = HashMap::new();
    for row in rows {
        let new_id = crate::core::llm_provider_service::deterministic_id(
            &row.provider,
            &row.base_url,
            &row.model,
        );
        groups.entry(new_id).or_default().push(row);
    }

    struct MergedProvider {
        id: String,
        name: String,
        provider: String,
        model: String,
        api_key: String,
        base_url: String,
        proxy: Option<String>,
        max_tokens: i32,
        temperature: f64,
        extra_body: Option<String>,
        is_default: i64,
        is_vision: i64,
        sort_order: i64,
        created_at: String,
        updated_at: String,
    }

    let mut mapping: Vec<(String, String)> = Vec::new();
    let mut merged: Vec<MergedProvider> = Vec::new();
    for (new_id, mut group) in groups {
        group.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
        let survivor_idx = group
            .iter()
            .position(|r| !r.api_key.trim().is_empty())
            .unwrap_or(0);
        let survivor = &group[survivor_idx];
        for r in &group {
            if !r.id.is_empty() && r.id != new_id {
                mapping.push((r.id.clone(), new_id.clone()));
            }
        }
        let api_key = group
            .iter()
            .find(|r| !r.api_key.trim().is_empty())
            .map(|r| r.api_key.clone())
            .unwrap_or_else(|| survivor.api_key.clone());
        let proxy = survivor
            .proxy
            .clone()
            .or_else(|| group.iter().find_map(|r| r.proxy.clone()));
        let is_default = if group.iter().any(|r| r.is_default.unwrap_or(0) != 0) { 1 } else { 0 };
        let is_vision = if group.iter().any(|r| r.is_vision.unwrap_or(0) != 0) { 1 } else { 0 };
        let sort_order = group
            .iter()
            .map(|r| r.sort_order.unwrap_or(0))
            .min()
            .unwrap_or(0);
        let created_at = group
            .iter()
            .map(|r| r.created_at.clone())
            .min()
            .unwrap_or_default();
        merged.push(MergedProvider {
            id: new_id,
            name: survivor.name.clone(),
            provider: survivor.provider.clone(),
            model: survivor.model.clone(),
            api_key,
            base_url: survivor.base_url.clone(),
            proxy,
            max_tokens: survivor
                .max_tokens
                .or_else(|| group.iter().find_map(|r| r.max_tokens))
                .unwrap_or(4096),
            temperature: survivor
                .temperature
                .or_else(|| group.iter().find_map(|r| r.temperature))
                .unwrap_or(0.7),
            extra_body: survivor
                .extra_body
                .clone()
                .or_else(|| group.iter().find_map(|r| r.extra_body.clone())),
            is_default,
            is_vision,
            sort_order,
            created_at,
            updated_at: survivor.updated_at.clone(),
        });
    }

    // Drop CRR artifacts before renaming (dev builds only).
    let clock_exists: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'llm_providers__crsql_clock'",
    )
    .fetch_one(db)
    .await?;
    if clock_exists > 0 {
        drop_crr_objects(db, "llm_providers").await?;
    }

    let mut conn = db.acquire().await?;
    let mut tx = conn.begin().await?;
    sqlx::query("ALTER TABLE llm_providers RENAME TO llm_providers_old")
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "CREATE TABLE llm_providers (
            id TEXT PRIMARY KEY NOT NULL,
            name TEXT NOT NULL DEFAULT '',
            provider TEXT NOT NULL DEFAULT '',
            model TEXT NOT NULL DEFAULT '',
            api_key TEXT NOT NULL DEFAULT '',
            base_url TEXT NOT NULL DEFAULT '',
            proxy TEXT,
            max_tokens INTEGER DEFAULT 4096,
            temperature REAL DEFAULT 0.7,
            extra_body TEXT,
            is_default INTEGER DEFAULT 0,
            is_vision INTEGER DEFAULT 0,
            sort_order INTEGER DEFAULT 0,
            created_at TEXT NOT NULL DEFAULT '',
            updated_at TEXT NOT NULL DEFAULT ''
        )",
    )
    .execute(&mut *tx)
    .await?;
    for p in &merged {
        sqlx::query(
            "INSERT INTO llm_providers \
             (id, name, provider, model, api_key, base_url, proxy, max_tokens, temperature, \
              extra_body, is_default, is_vision, sort_order, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&p.id)
        .bind(&p.name)
        .bind(&p.provider)
        .bind(&p.model)
        .bind(&p.api_key)
        .bind(&p.base_url)
        .bind(&p.proxy)
        .bind(p.max_tokens)
        .bind(p.temperature)
        .bind(&p.extra_body)
        .bind(p.is_default)
        .bind(p.is_vision)
        .bind(p.sort_order)
        .bind(&p.created_at)
        .bind(&p.updated_at)
        .execute(&mut *tx)
        .await?;
    }
    sqlx::query("DROP TABLE llm_providers_old").execute(&mut *tx).await?;
    sqlx::query("DROP INDEX IF EXISTS idx_llm_providers_default")
        .execute(&mut *tx)
        .await?;
    sqlx::query("CREATE INDEX IF NOT EXISTS idx_llm_providers_default ON llm_providers(is_default)")
        .execute(&mut *tx)
        .await?;

    // Rewire references. Session JSON arrays are quoted strings, so replacing
    // the opaque id substring is safe (ids are fixed-length UUIDs).
    for (old_id, new_id) in &mapping {
        let like = format!("%{old_id}%");
        sqlx::query(
            "UPDATE chat_sessions SET llm_provider_ids = replace(llm_provider_ids, ?, ?) \
             WHERE llm_provider_ids LIKE ?",
        )
        .bind(old_id)
        .bind(new_id)
        .bind(&like)
        .execute(&mut *tx)
        .await?;
        sqlx::query("UPDATE chat_sessions SET vision_provider_id = ? WHERE vision_provider_id = ?")
            .bind(new_id)
            .bind(old_id)
            .execute(&mut *tx)
            .await?;
    }

    // app_settings.default_llm_provider_id is device-local and may point at a
    // merged/deleted id.
    if let Some((value,)) = sqlx::query_as::<_, (String,)>(
        "SELECT value FROM settings WHERE key = 'app_settings'",
    )
    .fetch_optional(&mut *tx)
    .await?
    {
        if let Ok(mut v) = serde_json::from_str::<serde_json::Value>(&value) {
            if let Some(current) = v
                .get("default_llm_provider_id")
                .and_then(|x| x.as_str())
                .map(str::to_string)
            {
                if let Some((_, new_id)) = mapping.iter().find(|(old, _)| old == &current) {
                    v["default_llm_provider_id"] =
                        serde_json::Value::String(new_id.clone());
                    let new_value = serde_json::to_string(&v)?;
                    sqlx::query(
                        "UPDATE settings SET value = ?, updated_at = ? WHERE key = 'app_settings'",
                    )
                    .bind(new_value)
                    .bind(crate::core::time::now_iso())
                    .execute(&mut *tx)
                    .await?;
                }
            }
        }
    }

    // Best-effort AI run records (tables may not exist on very old DBs).
    for table in ["review_runs", "ai_classify_runs", "ai_classify_rules"] {
        let exists: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = ?",
        )
        .bind(table)
        .fetch_one(&mut *tx)
        .await?;
        if exists == 0 {
            continue;
        }
        for (old_id, new_id) in &mapping {
            let sql = format!("UPDATE {table} SET provider_id = ? WHERE provider_id = ?");
            sqlx::query(&sql)
                .bind(new_id)
                .bind(old_id)
                .execute(&mut *tx)
                .await?;
        }
    }

    tx.commit().await?;
    // Release the pooled connection before writing the marker: the setting
    // helper checks out its own connection, and the test pool (and a busy
    // production pool) can otherwise deadlock here.
    drop(conn);
    crate::core::settings_service::set_device_setting(db, MARKER, "1")
        .await
        .map_err(|e| anyhow::anyhow!(e))?;
    info!(merged = merged.len(), rewired = mapping.len(), "migrated llm providers to deterministic sync ids");
    Ok(())
}

/// Move API keys that only exist in `chat_sessions.llm_models` into the
/// provider pool and clear them from the session row. Runs on every startup
/// (cheap query; no-op once clean) so sessions synced from older builds are
/// also scrubbed. Empty-key blocks stay inline (they mean "use the global
/// default").
async fn migrate_inline_session_keys(db: &Db) -> anyhow::Result<()> {
    use crate::ai::agent::config::LlmConfigBlock;

    let rows: Vec<(String, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT id, llm_models, llm_provider_ids FROM chat_sessions \
         WHERE llm_models IS NOT NULL AND trim(llm_models) NOT IN ('', '[]')",
    )
    .fetch_all(db)
    .await?;

    let mut cleaned = 0usize;
    let mut linked = 0usize;
    for (session_id, llm_models, provider_ids) in rows {
        let Some(llm_models) = llm_models else {
            continue;
        };
        let Ok(blocks) = serde_json::from_str::<Vec<LlmConfigBlock>>(&llm_models) else {
            continue;
        };
        let keyed: Vec<LlmConfigBlock> = blocks
            .iter()
            .filter(|b| !b.api_key.trim().is_empty())
            .cloned()
            .collect();
        if keyed.is_empty() {
            continue;
        }
        let new_ids =
            crate::core::llm_provider_service::ensure_blocks_as_providers(db, &keyed)
                .await
                .map_err(|e| anyhow::anyhow!(e))?;
        let mut ids: Vec<String> = provider_ids
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_default();
        for id in &new_ids {
            if !ids.contains(id) {
                ids.push(id.clone());
            }
        }
        let remaining: Vec<LlmConfigBlock> = blocks
            .iter()
            .filter(|b| b.api_key.trim().is_empty())
            .cloned()
            .collect();
        let remaining_json = serde_json::to_string(&remaining)?;
        let ids_json = serde_json::to_string(&ids)?;
        // No updated_at bump: the CRR column changes still sync, and bumping
        // could let this local cleanup win LWW against real edits.
        sqlx::query("UPDATE chat_sessions SET llm_models = ?, llm_provider_ids = ? WHERE id = ?")
            .bind(remaining_json)
            .bind(ids_json)
            .bind(&session_id)
            .execute(db)
            .await?;
        cleaned += 1;
        linked += new_ids.len();
    }
    if cleaned > 0 {
        info!(
            sessions = cleaned,
            providers = linked,
            "moved inline session LLM keys into the provider pool"
        );
    }
    Ok(())
}

/// Fold the legacy device-local `app_settings.default_llm_provider_id` into
/// the pool's `is_default` star (the single default source from now on).
/// Idempotent: the pointer is cleared after the first run.
async fn migrate_default_provider_pointer(db: &Db) -> anyhow::Result<()> {
    let mut settings = crate::core::settings_service::load_app_settings(db)
        .await
        .map_err(|e| anyhow::anyhow!(e))?;
    let Some(pointer) = settings.default_llm_provider_id.clone() else {
        return Ok(());
    };
    let exists: Option<String> =
        sqlx::query_scalar("SELECT id FROM llm_providers WHERE id = ?")
            .bind(&pointer)
            .fetch_optional(db)
            .await?;
    if exists.is_some() {
        if let Err(e) =
            crate::core::llm_provider_service::set_default_provider(db, &pointer).await
        {
            warn!(provider_id = %pointer, error = %e, "migrating default provider pointer failed");
        } else {
            info!(provider_id = %pointer, "migrated default provider pointer to is_default");
        }
    }
    settings.default_llm_provider_id = None;
    crate::core::settings_service::save_app_settings(db, &settings)
        .await
        .map_err(|e| anyhow::anyhow!(e))?;
    Ok(())
}

/// Rebuild `projects` into the CRR-compatible shape and make `path`
/// device-local:
/// - `id` must be NOT NULL (SQLite's TEXT PRIMARY KEY stays nullable);
/// - every NOT NULL column needs a DEFAULT (crsql_as_crr requirement);
/// - CRRs cannot carry UNIQUE indexes, so the unique path index becomes
///   non-unique (paths are per-device and excluded from sync anyway).
///
/// Idempotent: no-ops once the live schema matches. Runs before CRR
/// registration so triggers see the final shape.
async fn migrate_projects_for_sync(db: &Db) -> anyhow::Result<()> {
    use sqlx::Row;

    let cols = sqlx::query("PRAGMA table_info(projects)").fetch_all(db).await?;
    if cols.is_empty() {
        return Ok(());
    }

    // Crash recovery: an interrupted rebuild may have left `projects_old`
    // behind while startup's CREATE TABLE IF NOT EXISTS recreated an empty
    // `projects`. Merge the stranded rows back before trusting the shape.
    let old_exists: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'projects_old'",
    )
    .fetch_one(db)
    .await?;
    if old_exists > 0 {
        sqlx::query(
            "INSERT OR IGNORE INTO projects (id, name, path, archived, created_at, updated_at) \
             SELECT id, name, path, archived, created_at, updated_at FROM projects_old",
        )
        .execute(db)
        .await?;
        sqlx::query("DROP TABLE projects_old").execute(db).await?;
        info!("recovered stranded projects_old rows after an interrupted migration");
    }

    let id_not_null = cols.iter().any(|r| {
        r.try_get::<String, _>("name").map(|n| n == "id").unwrap_or(false)
            && r.try_get::<i64, _>("notnull").unwrap_or(0) == 1
    });
    // PK columns don't need a DEFAULT (chat_sessions is the precedent);
    // non-PK NOT NULL columns do, or crsql_as_crr rejects the table.
    let defaults_ok = cols.iter().all(|r| {
        r.try_get::<i64, _>("pk").unwrap_or(0) > 0
            || r.try_get::<i64, _>("notnull").unwrap_or(0) == 0
            || r.try_get::<Option<String>, _>("dflt_value").unwrap_or(None).is_some()
    });
    let indexes: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT name, sql FROM sqlite_master WHERE type = 'index' AND tbl_name = 'projects'",
    )
    .fetch_all(db)
    .await?;
    let unique_path = indexes.iter().any(|(_, sql)| {
        sql.as_deref()
            .map(|s| {
                let up = s.to_uppercase();
                up.contains("UNIQUE") && up.contains("PATH")
            })
            .unwrap_or(false)
    });
    if id_not_null && defaults_ok && !unique_path {
        return Ok(());
    }

    // Defensive: a dev build may already have registered the table as a CRR.
    let clock_exists: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'projects__crsql_clock'",
    )
    .fetch_one(db)
    .await?;
    if clock_exists > 0 {
        drop_crr_objects(db, "projects").await?;
    }

    let rows: Vec<(String, String, String, i64, String, String)> = sqlx::query_as(
        "SELECT id, name, path, archived, created_at, updated_at FROM projects",
    )
    .fetch_all(db)
    .await?;

    // Rebuild atomically: a crash between RENAME and DROP must not leave an
    // empty `projects` with the real rows stranded in `projects_old`.
    let mut conn = db.acquire().await?;
    let mut tx = conn.begin().await?;
    sqlx::query("ALTER TABLE projects RENAME TO projects_old")
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "CREATE TABLE projects (
            id TEXT PRIMARY KEY NOT NULL,
            name TEXT NOT NULL DEFAULT '',
            path TEXT NOT NULL DEFAULT '',
            archived INTEGER NOT NULL DEFAULT 0,
            created_at TEXT NOT NULL DEFAULT '',
            updated_at TEXT NOT NULL DEFAULT ''
        )",
    )
    .execute(&mut *tx)
    .await?;
    for (id, name, path, archived, created_at, updated_at) in rows {
        sqlx::query(
            "INSERT INTO projects (id, name, path, archived, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(id)
        .bind(name)
        .bind(path)
        .bind(archived)
        .bind(created_at)
        .bind(updated_at)
        .execute(&mut *tx)
        .await?;
    }
    sqlx::query("DROP TABLE projects_old").execute(&mut *tx).await?;
    sqlx::query("DROP INDEX IF EXISTS idx_projects_path")
        .execute(&mut *tx)
        .await?;
    sqlx::query("CREATE INDEX IF NOT EXISTS idx_projects_path ON projects(path)")
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    info!("rebuilt projects for sync (path is device-local, id NOT NULL)");
    Ok(())
}

/// Rebuild pre-sync tables whose schemas are incompatible with CRDT sync:
///
/// - `vaults`: INTEGER AUTOINCREMENT PK → TEXT uuid PK. Autoincrement ids
///   collide across devices; the default vault (old id=1) gets the fixed
///   `DEFAULT_VAULT_ID` so every device converges on one row. `notes.vault_id`
///   and the `notes.current_vault_id` setting are remapped to the new ids.
/// - `note_versions`: AUTOINCREMENT PK → TEXT uuid PK (same collision issue).
/// - `tags`: drop UNIQUE(name) — CRDT merges cannot enforce uniqueness, and a
///   same-name tag created on two devices would poison changeset application.
///
/// All steps are idempotent: they inspect the live schema and no-op once the
/// new shape is in place.
async fn migrate_sync_schema_v2(db: &Db) -> anyhow::Result<()> {
    // The whole migration must run on ONE connection: the PRAGMAs below are
    // per-connection and would be lost between pool checkouts.
    let mut conn = db.acquire().await?;
    sqlx::query("PRAGMA foreign_keys = OFF").execute(&mut *conn).await?;
    // legacy_alter_table: renaming a table must NOT rewrite REFERENCES in
    // dependent tables (paper_tags must keep pointing at "tags").
    sqlx::query("PRAGMA legacy_alter_table = ON").execute(&mut *conn).await?;

    let result = migrate_sync_schema_v2_inner(&mut *conn).await;

    sqlx::query("PRAGMA legacy_alter_table = OFF").execute(&mut *conn).await?;
    sqlx::query("PRAGMA foreign_keys = ON").execute(&mut *conn).await?;
    result
}

async fn migrate_sync_schema_v2_inner(conn: &mut sqlx::SqliteConnection) -> anyhow::Result<()> {
    // ── vaults → TEXT uuid PK ──
    let vaults_sql = table_definition_sql(&mut *conn, "vaults").await?;
    if vaults_sql.contains("AUTOINCREMENT") {
        let old_rows: Vec<(i64, String, String, String)> =
            sqlx::query_as("SELECT id, name, created_at, updated_at FROM vaults")
                .fetch_all(&mut *conn)
                .await?;
        sqlx::query("ALTER TABLE vaults RENAME TO vaults_old")
            .execute(&mut *conn)
            .await?;
        sqlx::query(
            "CREATE TABLE vaults (
                id TEXT PRIMARY KEY NOT NULL,
                name TEXT NOT NULL DEFAULT '',
                created_at TEXT NOT NULL DEFAULT '',
                updated_at TEXT NOT NULL DEFAULT ''
            )",
        )
        .execute(&mut *conn)
        .await?;
        let mut id_map: Vec<(i64, String)> = Vec::with_capacity(old_rows.len());
        for (old_id, name, created_at, updated_at) in old_rows {
            let new_id = if old_id == 1 {
                DEFAULT_VAULT_ID.to_string()
            } else {
                uuid::Uuid::new_v4().to_string()
            };
            sqlx::query("INSERT INTO vaults (id, name, created_at, updated_at) VALUES (?, ?, ?, ?)")
                .bind(&new_id)
                .bind(&name)
                .bind(&created_at)
                .bind(&updated_at)
                .execute(&mut *conn)
                .await?;
            id_map.push((old_id, new_id));
        }
        // Remap notes.vault_id. The column keeps INTEGER affinity on existing
        // databases, but SQLite's dynamic typing stores the uuid strings as
        // TEXT; schema_init.sql declares it TEXT for fresh installs.
        for (old_id, new_id) in &id_map {
            sqlx::query("UPDATE notes SET vault_id = ? WHERE vault_id = ?")
                .bind(new_id)
                .bind(old_id)
                .execute(&mut *conn)
                .await?;
        }
        // Remap the current-vault setting (stored as the old integer string).
        let cur: Option<String> = sqlx::query_scalar(
            "SELECT value FROM settings WHERE key = ?",
        )
        .bind(crate::core::vault_service::CURRENT_VAULT_KEY)
        .fetch_optional(&mut *conn)
        .await?;
        if let Some(cur) = cur {
            if let Ok(old_id) = cur.parse::<i64>() {
                if let Some((_, new_id)) = id_map.iter().find(|(o, _)| o == &old_id) {
                    sqlx::query(
                        "UPDATE settings SET value = ?, updated_at = ? WHERE key = ?",
                    )
                    .bind(new_id)
                    .bind(crate::core::time::now_iso())
                    .bind(crate::core::vault_service::CURRENT_VAULT_KEY)
                    .execute(&mut *conn)
                    .await?;
                }
            }
        }
        sqlx::query("DROP TABLE vaults_old").execute(&mut *conn).await?;
        info!(rows = id_map.len(), "migrated vaults to TEXT uuid PK");
    }

    // ── note_versions → TEXT uuid PK ──
    let nv_sql = table_definition_sql(&mut *conn, "note_versions").await?;
    if nv_sql.contains("AUTOINCREMENT") {
        let old_rows: Vec<(String, String, String, String, String)> = sqlx::query_as(
            "SELECT note_id, title, content, edited_by, created_at FROM note_versions",
        )
        .fetch_all(&mut *conn)
        .await?;
        sqlx::query("ALTER TABLE note_versions RENAME TO note_versions_old")
            .execute(&mut *conn)
            .await?;
        sqlx::query(
            "CREATE TABLE note_versions (
                id TEXT PRIMARY KEY NOT NULL,
                note_id TEXT NOT NULL DEFAULT '',
                title TEXT NOT NULL DEFAULT '',
                content TEXT NOT NULL DEFAULT '',
                edited_by TEXT NOT NULL DEFAULT 'agent',
                created_at TEXT NOT NULL DEFAULT ''
            )",
        )
        .execute(&mut *conn)
        .await?;
        sqlx::query(
            "CREATE INDEX IF NOT EXISTS idx_note_versions_note ON note_versions(note_id)",
        )
        .execute(&mut *conn)
        .await?;
        for (note_id, title, content, edited_by, created_at) in &old_rows {
            sqlx::query(
                "INSERT INTO note_versions (id, note_id, title, content, edited_by, created_at) \
                 VALUES (?, ?, ?, ?, ?, ?)",
            )
            .bind(uuid::Uuid::new_v4().to_string())
            .bind(note_id)
            .bind(title)
            .bind(content)
            .bind(edited_by)
            .bind(created_at)
            .execute(&mut *conn)
            .await?;
        }
        sqlx::query("DROP TABLE note_versions_old").execute(&mut *conn).await?;
        info!(rows = old_rows.len(), "migrated note_versions to TEXT uuid PK");
    }

    // ── attachments: drop the checked FK so it can become a CRR ──
    // CR-SQLite forbids checked foreign keys on CRR tables. The paper
    // attachments table currently declares REFERENCES papers(id) ON DELETE
    // CASCADE; rebuild it FK-free (purge_paper deletes attachment rows
    // explicitly, tracked as CRDT deletes). Requires NOT NULL TEXT PK.
    //
    // Crash recovery: a crash between RENAME and DROP leaves `attachments_old`
    // behind while the guard below no longer fires (schema_init recreated an
    // empty FK-free `attachments`). Merge any stranded rows back — OR IGNORE
    // covers a crash after the INSERT — and drop the leftover table. This must
    // run BEFORE the rebuild below, whose RENAME would collide with it.
    if !table_definition_sql(&mut *conn, "attachments_old")
        .await?
        .is_empty()
    {
        let mut tx = conn.begin().await?;
        sqlx::query(
            "INSERT OR IGNORE INTO attachments (id, paper_id, file_name, file_path, file_type, description, created_at)
             SELECT id, paper_id, file_name, file_path, file_type, description, created_at FROM attachments_old",
        )
        .execute(&mut *tx)
        .await?;
        sqlx::query("DROP TABLE attachments_old")
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        info!("recovered stranded attachments_old rows after interrupted rebuild");
    }

    // The rebuild (RENAME → CREATE → INSERT → DROP) runs in ONE transaction:
    // previously each statement auto-committed, so a crash after the RENAME
    // stranded the data in `attachments_old` (the REFERENCES guard would no
    // longer fire on the next startup).
    if table_definition_sql(&mut *conn, "attachments")
        .await?
        .contains("REFERENCES")
    {
        info!("rebuilding attachments table without FK constraint (CRR sync)");
        let mut tx = conn.begin().await?;
        sqlx::query("ALTER TABLE attachments RENAME TO attachments_old")
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "CREATE TABLE attachments (
                id TEXT PRIMARY KEY NOT NULL,
                paper_id TEXT NOT NULL DEFAULT '',
                file_name TEXT NOT NULL DEFAULT '',
                file_path TEXT NOT NULL DEFAULT '',
                file_type TEXT NOT NULL DEFAULT '',
                description TEXT,
                created_at TEXT NOT NULL DEFAULT ''
            )",
        )
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO attachments (id, paper_id, file_name, file_path, file_type, description, created_at)
             SELECT id, paper_id, file_name, file_path, file_type, description, created_at FROM attachments_old",
        )
        .execute(&mut *tx)
        .await?;
        sqlx::query("DROP TABLE attachments_old")
            .execute(&mut *tx)
            .await?;
        sqlx::query("CREATE INDEX IF NOT EXISTS idx_attachments_paper ON attachments(paper_id)")
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
    }

    // ── TEXT primary keys must be declared NOT NULL for CR-SQLite ──
    // SQLite treats non-INTEGER PRIMARY KEY columns as nullable unless NOT
    // NULL is stated, and crsql_as_crr rejects such tables. The tags rebuild
    // also drops UNIQUE(name), which CRDT merges cannot enforce.
    const PK_FIX_TABLES: &[(&str, &str, &[&str])] = &[
        ("tags",
         "CREATE TABLE tags (id TEXT PRIMARY KEY NOT NULL, name TEXT NOT NULL DEFAULT '', color TEXT DEFAULT '#3b82f6', parent_id TEXT, created_at TEXT NOT NULL DEFAULT '')",
         &[]),
        ("collections",
         "CREATE TABLE collections (id TEXT PRIMARY KEY NOT NULL, name TEXT NOT NULL DEFAULT '', parent_id TEXT, sort_order INTEGER DEFAULT 0, created_at TEXT NOT NULL DEFAULT '')",
         &[]),
        ("saved_searches",
         "CREATE TABLE saved_searches (id TEXT PRIMARY KEY NOT NULL, name TEXT NOT NULL DEFAULT '', params_json TEXT NOT NULL DEFAULT '{}', created_at TEXT NOT NULL DEFAULT '')",
         &[]),
        ("saved_items",
         "CREATE TABLE saved_items (id TEXT PRIMARY KEY NOT NULL, title TEXT, url TEXT, doi TEXT, pdf_url TEXT, metadata TEXT, status TEXT NOT NULL DEFAULT 'pending', error TEXT, created_at TEXT NOT NULL DEFAULT '', processed_at TEXT)",
         &["CREATE INDEX IF NOT EXISTS idx_saved_items_status ON saved_items(status)"]),
        ("imports",
         "CREATE TABLE imports (id TEXT PRIMARY KEY NOT NULL, file_path TEXT, source_url TEXT, paper_id TEXT, status TEXT NOT NULL DEFAULT '', error TEXT, created_at TEXT NOT NULL DEFAULT '', completed_at TEXT)",
         &[]),
        ("file_bookmarks",
         "CREATE TABLE file_bookmarks (id TEXT PRIMARY KEY NOT NULL, name TEXT NOT NULL DEFAULT '', path TEXT NOT NULL DEFAULT '', created_at TEXT NOT NULL DEFAULT '')",
         &[]),
        ("bookmarks",
         "CREATE TABLE bookmarks (id TEXT PRIMARY KEY NOT NULL, title TEXT NOT NULL DEFAULT '', route TEXT NOT NULL DEFAULT '', params_json TEXT NOT NULL DEFAULT '{}', created_at TEXT NOT NULL DEFAULT '')",
         &["CREATE INDEX IF NOT EXISTS idx_bookmarks_route ON bookmarks(route)"]),
    ];
    for (table, create_sql, indexes) in PK_FIX_TABLES {
        let nullable_pk: Option<(i64,)> = sqlx::query_as(
            "SELECT \"notnull\" FROM pragma_table_info(?) WHERE pk = 1 LIMIT 1",
        )
        .bind(table)
        .fetch_optional(&mut *conn)
        .await?;
        let needs_fix = matches!(nullable_pk, Some((0,)))
            || (*table == "tags"
                && table_definition_sql(&mut *conn, table).await?.contains("UNIQUE"));
        if !needs_fix {
            continue;
        }
        sqlx::query(&format!("ALTER TABLE \"{table}\" RENAME TO \"{table}_old\""))
            .execute(&mut *conn)
            .await?;
        sqlx::query(create_sql).execute(&mut *conn).await?;
        sqlx::query(&format!("INSERT INTO \"{table}\" SELECT * FROM \"{table}_old\""))
            .execute(&mut *conn)
            .await?;
        sqlx::query(&format!("DROP TABLE \"{table}_old\""))
            .execute(&mut *conn)
            .await?;
        for index_sql in *indexes {
            sqlx::query(index_sql).execute(&mut *conn).await?;
        }
        info!(table = %table, "rebuilt table with NOT NULL primary key");
    }

    Ok(())
}

/// Check whether the CR-SQLite triggers for a table still match the current
/// table schema. If columns were added after `crsql_as_crr` was called, the
/// update trigger will not reference the new columns and will fail with a
/// mismatch like "expected 57 values, got 53" on UPDATE.
async fn crr_triggers_fresh(db: &Db, table: &str) -> anyhow::Result<bool> {
    let trigger_name = format!("{}__crsql_utrig", table);
    let trigger_sql: Option<(String,)> = sqlx::query_as(
        "SELECT sql FROM sqlite_master WHERE type='trigger' AND name = ?",
    )
    .bind(&trigger_name)
    .fetch_optional(db)
    .await
    .with_context(|| format!("fetch update trigger for {}", table))?;

    let Some((sql,)) = trigger_sql else {
        return Ok(false);
    };

    let rows = sqlx::query(&format!("PRAGMA table_info({})", table))
        .fetch_all(db)
        .await
        .with_context(|| format!("PRAGMA table_info for {}", table))?;

    for row in rows {
        let name: String = row.try_get("name")?;
        // The update trigger must reference every current column as NEW."col".
        if !sql.contains(&format!("NEW.\"{}\"", name)) {
            return Ok(false);
        }
    }

    Ok(true)
}

/// Drop all CR-SQLite artifacts for a table so it can be re-registered.
/// Existing clock / pks tables are removed; this resets sync metadata for the
/// table but is the only reliable way to fix stale triggers on schema change.
/// Also used by `set_sync_config` to unregister optional tables at runtime.
pub(crate) async fn drop_crr_objects(db: &Db, table: &str) -> anyhow::Result<()> {
    info!(table = %table, "dropping stale CRR objects");
    for suffix in ["_itrig", "_utrig", "_dtrig"] {
        let name = format!("{}__crsql{}", table, suffix);
        let sql = format!("DROP TRIGGER IF EXISTS \"{}\"", name);
        sqlx::query(&sql).execute(db).await.with_context(|| {
            format!("drop trigger {} for {}", name, table)
        })?;
    }
    for suffix in ["__crsql_clock", "__crsql_pks"] {
        let name = format!("{}{}", table, suffix);
        let sql = format!("DROP TABLE IF EXISTS \"{}\"", name);
        sqlx::query(&sql).execute(db).await.with_context(|| {
            format!("drop table {} for {}", name, table)
        })?;
    }
    Ok(())
}

/// If `table` is already registered as a CRR but its triggers are stale
/// (columns added after `crsql_as_crr`), drop and re-register it so that
/// subsequent migration UPDATEs don't trip the stale trigger's
/// "expected N values, got M" error. No-op for tables that are not CRRs
/// (fresh installs, or optional sync tables while optional sync is off) —
/// those get registered later by `register_crr_tables`.
/// Call this right BEFORE any data-migration UPDATE that can match rows on
/// a syncable table; the freshness pass in `register_crr_tables` runs too
/// late (after all migrations) to protect them.
pub(crate) async fn refresh_stale_crr_triggers(db: &Db, table: &str) -> anyhow::Result<()> {
    let clock_table = format!("{}__crsql_clock", table);
    let is_crr: (i64,) = sqlx::query_as(
        "SELECT count(*) FROM sqlite_master WHERE type='table' AND name = ?",
    )
    .bind(&clock_table)
    .fetch_one(db)
    .await
    .with_context(|| format!("check CRR status for {}", table))?;
    if is_crr.0 == 0 || crr_triggers_fresh(db, table).await? {
        return Ok(());
    }
    info!(table = %table, "refreshing stale CRR triggers before data migration");
    drop_crr_objects(db, table).await?;
    let sql = format!("SELECT crsql_as_crr('{}')", table);
    sqlx::query(&sql)
        .execute(db)
        .await
        .with_context(|| format!("re-register {} as CRR", table))?;
    Ok(())
}

/// Register tables as CR-SQLite CRRs.
///
/// If a table is already a CRR but its triggers are stale (because columns
/// were added after the initial registration), the stale CRR objects are
/// dropped and the table is re-registered.
#[instrument(skip(db))]
pub(crate) async fn register_crr_tables(db: &Db, tables: &[&str]) -> anyhow::Result<()> {
    for table in tables {
        let clock_table = format!("{}__crsql_clock", table);
        let is_crr: (i64,) = sqlx::query_as(
            "SELECT count(*) FROM sqlite_master WHERE type='table' AND name = ?",
        )
        .bind(&clock_table)
        .fetch_one(db)
        .await
        .with_context(|| format!("check CRR status for {}", table))?;

        if is_crr.0 > 0 {
            if crr_triggers_fresh(db, table).await? {
                info!(table = %table, "already registered as CRR and triggers are fresh");
                continue;
            }
            info!(table = %table, "CRR triggers stale, re-registering");
            drop_crr_objects(db, table).await?;
        }

        let sql = format!("SELECT crsql_as_crr('{}')", table);
        sqlx::query(&sql)
            .execute(db)
            .await
            .with_context(|| format!("register {} as CRR", table))?;
        info!(table = %table, "registered as CRR");
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

    pub(crate) async fn connect_with_crsqlite(path: &std::path::Path) -> anyhow::Result<Db> {
        connect_with_crsqlite_max(path, 1).await
    }

    pub(crate) async fn connect_with_crsqlite_max(
        path: &std::path::Path,
        max_connections: u32,
    ) -> anyhow::Result<Db> {
        let ext_path = crsqlite_extension_path(None)?;
        let ext_escaped = ext_path.to_string_lossy().replace('\'', "''");
        let load_sql =
            format!("SELECT load_extension('{}', 'sqlite3_crsqlite_init')", ext_escaped);
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(max_connections)
            // Keep connections alive for the whole test: sqlx's default
            // 30-minute max_lifetime would close a connection without
            // crsql_finalize() and panic (see init()).
            .max_lifetime(None)
            .idle_timeout(None)
            .after_connect(move |conn, _meta| {
                let load = load_sql.clone();
                Box::pin(async move {
                    let mut handle = conn.lock_handle().await?;
                    let raw = handle.as_raw_handle().as_ptr();
                    let rc = unsafe { libsqlite3_sys::sqlite3_enable_load_extension(raw, 1) };
                    if rc != libsqlite3_sys::SQLITE_OK {
                        return Err(sqlx::Error::Io(std::io::Error::new(
                            std::io::ErrorKind::Other,
                            format!("sqlite3_enable_load_extension failed: {}", rc),
                        )));
                    }
                    drop(handle);
                    sqlx::query(&load).execute(&mut *conn).await?;
                    Ok(())
                })
            })
            .connect_with(options)
            .await?;
        Ok(pool)
    }

    /// The v2 sync migration must convert legacy INTEGER-PK tables to TEXT
    /// uuid PKs, remap notes.vault_id and the current-vault setting, and drop
    /// the UNIQUE(name) constraint on tags.
    #[tokio::test]
    async fn migrate_sync_schema_v2_converts_legacy_tables() -> anyhow::Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "siku-migration-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        let db = connect_with_crsqlite(&dir.join("m.db")).await?;

        // Legacy (pre-2026-08-19) table shapes.
        sqlx::query(
            "CREATE TABLE vaults (id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL UNIQUE, created_at TEXT NOT NULL, updated_at TEXT NOT NULL)",
        )
        .execute(&db)
        .await?;
        sqlx::query("CREATE TABLE notes (id TEXT PRIMARY KEY, vault_id INTEGER NOT NULL DEFAULT 1)")
            .execute(&db)
            .await?;
        sqlx::query(
            "CREATE TABLE settings (key TEXT PRIMARY KEY NOT NULL, value TEXT NOT NULL DEFAULT '', updated_at TEXT NOT NULL DEFAULT '')",
        )
        .execute(&db)
        .await?;
        sqlx::query(
            "CREATE TABLE tags (id TEXT PRIMARY KEY, name TEXT NOT NULL UNIQUE, color TEXT DEFAULT '#3b82f6', parent_id TEXT, created_at TEXT NOT NULL)",
        )
        .execute(&db)
        .await?;
        sqlx::query(
            "CREATE TABLE note_versions (id INTEGER PRIMARY KEY AUTOINCREMENT, note_id TEXT NOT NULL, title TEXT NOT NULL, content TEXT NOT NULL DEFAULT '', edited_by TEXT NOT NULL DEFAULT 'agent', created_at TEXT NOT NULL)",
        )
        .execute(&db)
        .await?;

        let ts = "2026-01-01T00:00:00Z";
        // vault id 1 = default, vault id 2 = custom.
        sqlx::query("INSERT INTO vaults (name, created_at, updated_at) VALUES ('cognitive-archive', ?, ?)")
            .bind(ts).bind(ts).execute(&db).await?;
        sqlx::query("INSERT INTO vaults (name, created_at, updated_at) VALUES ('work', ?, ?)")
            .bind(ts).bind(ts).execute(&db).await?;
        sqlx::query("INSERT INTO notes (id, vault_id) VALUES ('n1', 1), ('n2', 2)")
            .execute(&db)
            .await?;
        sqlx::query("INSERT INTO settings (key, value, updated_at) VALUES (?, '2', ?)")
            .bind(crate::core::vault_service::CURRENT_VAULT_KEY)
            .bind(ts)
            .execute(&db)
            .await?;
        sqlx::query("INSERT INTO note_versions (note_id, title, created_at) VALUES ('n1', 'Note 1', ?)")
            .bind(ts)
            .execute(&db)
            .await?;
        sqlx::query("INSERT INTO tags (id, name, created_at) VALUES ('t1', 'ml', ?)")
            .bind(ts)
            .execute(&db)
            .await?;

        super::migrate_sync_schema_v2(&db).await?;

        // The default vault converges on the fixed uuid; the custom one got a
        // fresh uuid (i.e. not a bare integer).
        let (default_id,): (String,) =
            sqlx::query_as("SELECT id FROM vaults WHERE name = 'cognitive-archive'")
                .fetch_one(&db)
                .await?;
        assert_eq!(default_id, DEFAULT_VAULT_ID);
        let (work_id,): (String,) = sqlx::query_as("SELECT id FROM vaults WHERE name = 'work'")
            .fetch_one(&db)
            .await?;
        assert!(work_id.len() > 8 && work_id.parse::<i64>().is_err());

        // notes.vault_id + the current-vault setting were remapped.
        let (n1_vault,): (String,) = sqlx::query_as("SELECT vault_id FROM notes WHERE id = 'n1'")
            .fetch_one(&db)
            .await?;
        assert_eq!(n1_vault, DEFAULT_VAULT_ID);
        let (n2_vault,): (String,) = sqlx::query_as("SELECT vault_id FROM notes WHERE id = 'n2'")
            .fetch_one(&db)
            .await?;
        assert_eq!(n2_vault, work_id);
        let (cur,): (String,) = sqlx::query_as(
            "SELECT value FROM settings WHERE key = ?",
        )
        .bind(crate::core::vault_service::CURRENT_VAULT_KEY)
        .fetch_one(&db)
        .await?;
        assert_eq!(cur, work_id);

        // note_versions rows survived with uuid ids.
        let (nv_id,): (String,) = sqlx::query_as("SELECT id FROM note_versions WHERE note_id = 'n1'")
            .fetch_one(&db)
            .await?;
        assert!(nv_id.parse::<i64>().is_err());

        // tags no longer enforces UNIQUE(name).
        sqlx::query("INSERT INTO tags (id, name, created_at) VALUES ('t2', 'ml', ?)")
            .bind(ts)
            .execute(&db)
            .await?;

        // Idempotent: a second run is a no-op.
        super::migrate_sync_schema_v2(&db).await?;
        let (vault_count,): (i64,) = sqlx::query_as("SELECT count(*) FROM vaults")
            .fetch_one(&db)
            .await?;
        assert_eq!(vault_count, 2);

        sqlx::query("SELECT crsql_finalize()").execute(&db).await?;
        db.close().await;
        Ok(())
    }

    /// Legacy `attachments` tables declare `REFERENCES papers(id) ON DELETE
    /// CASCADE`; CR-SQLite forbids checked FKs on CRR tables, so the v2 sync
    /// migration must rebuild the table FK-free (data preserved) before
    /// attachments can join CORE_SYNC_TABLES.
    #[tokio::test]
    async fn sync_schema_v2_rebuilds_attachments_without_fk() -> anyhow::Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "siku-attach-migrate-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        let db_path = dir.join("test.db");
        let db = connect_with_crsqlite(&db_path).await?;

        // Legacy schema: NOT NULL TEXT PK (nullable PK would be fixed by the
        // same migration family) with a checked FK.
        sqlx::query(
            "CREATE TABLE papers (id TEXT PRIMARY KEY NOT NULL, title TEXT NOT NULL DEFAULT '')",
        )
        .execute(&db)
        .await?;
        sqlx::query(
            "CREATE TABLE attachments (
                id TEXT PRIMARY KEY,
                paper_id TEXT NOT NULL REFERENCES papers(id) ON DELETE CASCADE,
                file_name TEXT NOT NULL,
                file_path TEXT NOT NULL,
                file_type TEXT NOT NULL,
                description TEXT,
                created_at TEXT NOT NULL
            )",
        )
        .execute(&db)
        .await?;
        sqlx::query(
            "INSERT INTO papers (id, title) VALUES ('p1', 'Paper One')",
        )
        .execute(&db)
        .await?;
        sqlx::query(
            "INSERT INTO attachments (id, paper_id, file_name, file_path, file_type, created_at) \
             VALUES ('att-legacy', 'p1', 'main.pdf', 'blobs/x.pdf', 'pdf', '2026-01-01T00:00:00Z')",
        )
        .execute(&db)
        .await?;

        super::migrate_sync_schema_v2(&db).await?;

        let ddl: (String,) = sqlx::query_as(
            "SELECT sql FROM sqlite_master WHERE type='table' AND name='attachments'",
        )
        .fetch_one(&db)
        .await?;
        assert!(
            !ddl.0.contains("REFERENCES"),
            "attachments must be FK-free after migration: {}",
            ddl.0
        );
        assert!(
            ddl.0.contains("NOT NULL"),
            "attachments PK must be NOT NULL for CR-SQLite: {}",
            ddl.0
        );
        let (name,): (String,) =
            sqlx::query_as("SELECT file_name FROM attachments WHERE id = 'att-legacy'")
                .fetch_one(&db)
                .await?;
        assert_eq!(name, "main.pdf", "data must survive the rebuild");

        // The FK-free table must register as a CRR without error.
        register_crr_tables(&db, &["attachments"]).await?;
        let clock: (i64,) = sqlx::query_as(
            "SELECT count(*) FROM sqlite_master WHERE type='table' AND name='attachments__crsql_clock'",
        )
        .fetch_one(&db)
        .await?;
        assert_eq!(clock.0, 1, "attachments must be registered as a CRR");

        sqlx::query("SELECT crsql_finalize()").execute(&db).await?;
        db.close().await;
        Ok(())
    }

    /// Projects join OPTIONAL_SYNC_TABLES: the legacy shape (nullable id, no
    /// defaults, UNIQUE path index) is rebuilt before CRR registration; the
    /// local path survives, the unique index does not, and the migration is
    /// idempotent.
    #[tokio::test]
    async fn projects_migration_makes_crr_shape_and_keeps_path() -> anyhow::Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "siku-projects-migrate-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        let db = connect_with_crsqlite(&dir.join("test.db")).await?;

        sqlx::query(
            "CREATE TABLE projects (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                path TEXT NOT NULL,
                archived INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            )",
        )
        .execute(&db)
        .await?;
        sqlx::query("CREATE UNIQUE INDEX idx_projects_path ON projects(path)")
            .execute(&db)
            .await?;
        sqlx::query(
            "INSERT INTO projects (id, name, path, archived, created_at, updated_at)              VALUES ('p1', 'Legacy', 'D:/work/proj', 1, 't1', 't2')",
        )
        .execute(&db)
        .await?;

        super::migrate_projects_for_sync(&db).await?;

        let ddl: (String,) = sqlx::query_as(
            "SELECT sql FROM sqlite_master WHERE type='table' AND name='projects'",
        )
        .fetch_one(&db)
        .await?;
        assert!(
            ddl.0.contains("id TEXT PRIMARY KEY NOT NULL"),
            "projects PK must be NOT NULL: {}",
            ddl.0
        );
        let indexes: Vec<(Option<String>,)> = sqlx::query_as(
            "SELECT sql FROM sqlite_master WHERE type='index' AND tbl_name='projects'",
        )
        .fetch_all(&db)
        .await?;
        assert!(
            indexes.iter().all(|(sql,)| sql
                .as_deref()
                .map(|s| !s.to_uppercase().contains("UNIQUE"))
                .unwrap_or(true)),
            "no unique index may survive on a CRR: {indexes:?}"
        );
        let (path, archived): (String, i64) =
            sqlx::query_as("SELECT path, archived FROM projects WHERE id = 'p1'")
                .fetch_one(&db)
                .await?;
        assert_eq!(path, "D:/work/proj", "local path must survive");
        assert_eq!(archived, 1);

        // Idempotent: a second run keeps a single row.
        super::migrate_projects_for_sync(&db).await?;
        let (count,): (i64,) = sqlx::query_as("SELECT count(*) FROM projects")
            .fetch_one(&db)
            .await?;
        assert_eq!(count, 1);

        // The rebuilt shape must be accepted by CR-SQLite.
        register_crr_tables(&db, &["projects"]).await?;
        let clock: (i64,) = sqlx::query_as(
            "SELECT count(*) FROM sqlite_master WHERE type='table' AND name='projects__crsql_clock'",
        )
        .fetch_one(&db)
        .await?;
        assert_eq!(clock.0, 1);

        // Crash recovery: an interrupted rebuild leaves the real rows in
        // `projects_old` while startup recreated an empty `projects`. The next
        // migration must merge them back instead of treating the new (empty)
        // shape as "already migrated".
        sqlx::query(
            "CREATE TABLE projects_old (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                path TEXT NOT NULL,
                archived INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            )",
        )
        .execute(&db)
        .await?;
        sqlx::query(
            "INSERT INTO projects_old (id, name, path, archived, created_at, updated_at) \
             VALUES ('p2', 'Stranded', 'D:/stranded', 0, 't3', 't4')",
        )
        .execute(&db)
        .await?;
        super::migrate_projects_for_sync(&db).await?;
        let (recovered,): (i64,) =
            sqlx::query_as("SELECT count(*) FROM projects WHERE id = 'p2'")
                .fetch_one(&db)
                .await?;
        assert_eq!(recovered, 1, "stranded rows must be merged back");
        let (old_left,): (i64,) = sqlx::query_as(
            "SELECT count(*) FROM sqlite_master WHERE type='table' AND name='projects_old'",
        )
        .fetch_one(&db)
        .await?;
        assert_eq!(old_left, 0, "projects_old must be dropped after recovery");

        sqlx::query("SELECT crsql_finalize()").execute(&db).await?;
        db.close().await;
        Ok(())
    }

    /// Provider sync migration: legacy random ids merge into deterministic
    /// ids (provider|base_url|model), duplicate configs collapse, session and
    /// app-settings references are rewired, the table becomes CRR-shaped, and
    /// the whole thing is idempotent + crash-recoverable.
    #[tokio::test]
    async fn llm_providers_migration_merges_and_rewires() -> anyhow::Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "siku-llm-providers-migrate-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        let db = connect_with_crsqlite(&dir.join("test.db")).await?;

        sqlx::query(
            "CREATE TABLE llm_providers (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                provider TEXT NOT NULL,
                model TEXT NOT NULL,
                api_key TEXT NOT NULL DEFAULT '',
                base_url TEXT NOT NULL,
                proxy TEXT,
                max_tokens INTEGER DEFAULT 4096,
                temperature REAL DEFAULT 0.7,
                extra_body TEXT,
                is_default INTEGER DEFAULT 0,
                is_vision INTEGER DEFAULT 0,
                sort_order INTEGER DEFAULT 0,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            )",
        )
        .execute(&db)
        .await?;
        sqlx::query("CREATE INDEX idx_llm_providers_default ON llm_providers(is_default)")
            .execute(&db)
            .await?;
        sqlx::query(
            "CREATE TABLE chat_sessions (
                id TEXT PRIMARY KEY,
                llm_provider_ids TEXT,
                vision_provider_id TEXT
            )",
        )
        .execute(&db)
        .await?;
        sqlx::query(
            "CREATE TABLE settings (
                key TEXT PRIMARY KEY NOT NULL,
                value TEXT NOT NULL DEFAULT '',
                updated_at TEXT NOT NULL DEFAULT ''
            )",
        )
        .execute(&db)
        .await?;
        sqlx::query(
            "CREATE TABLE device_settings (
                key TEXT PRIMARY KEY NOT NULL,
                value TEXT NOT NULL DEFAULT '',
                updated_at TEXT NOT NULL DEFAULT ''
            )",
        )
        .execute(&db)
        .await?;

        // Two identical deepseek configs (different ids, names, keys) plus one
        // distinct openai provider.
        sqlx::query(
            "INSERT INTO llm_providers (id, name, provider, model, api_key, base_url, proxy, max_tokens, temperature, is_default, is_vision, sort_order, created_at, updated_at) \
             VALUES \
             ('old-1', 'DeepSeek A', 'DeepSeek', 'deepseek-chat', 'sk-a', 'https://api.deepseek.com/v1/', 'http://127.0.0.1:7890', 32768, 0.7, 1, 0, 2, '2026-01-01T00:00:01Z', '2026-01-03T00:00:00Z'), \
             ('old-2', 'deepseek (迁移)', 'deepseek', 'deepseek-chat', '', 'https://api.deepseek.com/v1', NULL, 8192, 0.5, 0, 1, 1, '2026-01-01T00:00:00Z', '2026-01-02T00:00:00Z'), \
             ('old-3', 'OpenAI', 'openai', 'gpt-4o', 'sk-b', 'https://api.openai.com/v1', NULL, 4096, 0.7, 0, 0, 0, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
        )
        .execute(&db)
        .await?;
        sqlx::query(
            "INSERT INTO chat_sessions (id, llm_provider_ids, vision_provider_id) \
             VALUES ('s1', '[\"old-1\"]', 'old-2')",
        )
        .execute(&db)
        .await?;
        sqlx::query(
            "INSERT INTO settings (key, value, updated_at) VALUES ('app_settings', ?, 't')",
        )
        .bind(r#"{"default_llm_provider_id":"old-2","default_max_loops":100}"#)
        .execute(&db)
        .await?;

        super::migrate_llm_providers_for_sync(&db).await?;

        let deepseek_id = crate::core::llm_provider_service::deterministic_id(
            "deepseek",
            "https://api.deepseek.com/v1",
            "deepseek-chat",
        );
        let (count, id, api_key, proxy, is_default, is_vision, sort_order): (
            i64, String, String, Option<String>, i64, i64, i64,
        ) = sqlx::query_as(
            "SELECT COUNT(*), id, api_key, proxy, is_default, is_vision, sort_order \
             FROM llm_providers WHERE lower(provider) = 'deepseek'",
        )
        .fetch_one(&db)
        .await?;
        assert_eq!(count, 1, "duplicate deepseek configs must merge");
        assert_eq!(id, deepseek_id, "id must be deterministic");
        assert_eq!(api_key, "sk-a", "the non-empty key must survive");
        assert_eq!(proxy.as_deref(), Some("http://127.0.0.1:7890"));
        assert_eq!(is_default, 1, "is_default is OR-merged locally");
        assert_eq!(is_vision, 1);
        assert_eq!(sort_order, 1, "sort_order keeps the minimum");

        let (openai_count,): (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM llm_providers WHERE lower(provider) = 'openai'",
        )
        .fetch_one(&db)
        .await?;
        assert_eq!(openai_count, 1);

        let (session_refs, vision): (String, String) =
            sqlx::query_as("SELECT llm_provider_ids, vision_provider_id FROM chat_sessions WHERE id = 's1'")
                .fetch_one(&db)
                .await?;
        assert_eq!(session_refs, format!("[\"{deepseek_id}\"]"));
        assert_eq!(vision, deepseek_id);

        let (app_settings,): (String,) =
            sqlx::query_as("SELECT value FROM settings WHERE key = 'app_settings'")
                .fetch_one(&db)
                .await?;
        let parsed: serde_json::Value = serde_json::from_str(&app_settings)?;
        assert_eq!(parsed["default_llm_provider_id"], serde_json::json!(deepseek_id));
        assert_eq!(parsed["default_max_loops"], serde_json::json!(100));

        let ddl: (String,) = sqlx::query_as(
            "SELECT sql FROM sqlite_master WHERE type='table' AND name='llm_providers'",
        )
        .fetch_one(&db)
        .await?;
        assert!(ddl.0.contains("id TEXT PRIMARY KEY NOT NULL"), "{}", ddl.0);
        let indexes: Vec<(Option<String>,)> = sqlx::query_as(
            "SELECT sql FROM sqlite_master WHERE type='index' AND tbl_name='llm_providers'",
        )
        .fetch_all(&db)
        .await?;
        assert!(indexes.iter().all(|(sql,)| sql
            .as_deref()
            .map(|s| !s.to_uppercase().contains("UNIQUE"))
            .unwrap_or(true)));

        // Idempotent.
        super::migrate_llm_providers_for_sync(&db).await?;
        let (providers,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM llm_providers")
            .fetch_one(&db)
            .await?;
        assert_eq!(providers, 2);

        // Crash recovery: a stranded llm_providers_old must be merged back.
        sqlx::query(
            "CREATE TABLE llm_providers_old (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                provider TEXT NOT NULL,
                model TEXT NOT NULL,
                api_key TEXT NOT NULL DEFAULT '',
                base_url TEXT NOT NULL,
                proxy TEXT,
                max_tokens INTEGER DEFAULT 4096,
                temperature REAL DEFAULT 0.7,
                extra_body TEXT,
                is_default INTEGER DEFAULT 0,
                is_vision INTEGER DEFAULT 0,
                sort_order INTEGER DEFAULT 0,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            )",
        )
        .execute(&db)
        .await?;
        sqlx::query(
            "INSERT INTO llm_providers_old (id, name, provider, model, api_key, base_url, max_tokens, temperature, is_default, is_vision, sort_order, created_at, updated_at) \
             VALUES ('old-4', 'Stranded', 'openai', 'gpt-4o-mini', 'sk-c', 'https://api.openai.com/v1', 4096, 0.7, 0, 0, 0, 't1', 't2')",
        )
        .execute(&db)
        .await?;
        super::migrate_llm_providers_for_sync(&db).await?;
        let (recovered,): (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM llm_providers WHERE model = 'gpt-4o-mini'",
        )
        .fetch_one(&db)
        .await?;
        assert_eq!(recovered, 1, "stranded provider must be merged back");
        let (old_left,): (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='llm_providers_old'",
        )
        .fetch_one(&db)
        .await?;
        assert_eq!(old_left, 0);

        sqlx::query("SELECT crsql_finalize()").execute(&db).await?;
        db.close().await;
        Ok(())
    }

    /// Sessions used to persist inline API keys. The cleanup moves keyed
    /// blocks into the provider pool, clears the keys from the session, keeps
    /// empty-key blocks (Ollama / "use global default"), and is idempotent.
    #[tokio::test]
    async fn inline_session_keys_move_to_provider_pool() -> anyhow::Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "siku-inline-keys-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        let db = connect_with_crsqlite(&dir.join("test.db")).await?;

        sqlx::query(
            "CREATE TABLE llm_providers (
                id TEXT PRIMARY KEY NOT NULL,
                name TEXT NOT NULL DEFAULT '',
                provider TEXT NOT NULL DEFAULT '',
                model TEXT NOT NULL DEFAULT '',
                api_key TEXT NOT NULL DEFAULT '',
                base_url TEXT NOT NULL DEFAULT '',
                proxy TEXT,
                max_tokens INTEGER DEFAULT 4096,
                temperature REAL DEFAULT 0.7,
                extra_body TEXT,
                is_default INTEGER DEFAULT 0,
                is_vision INTEGER DEFAULT 0,
                sort_order INTEGER DEFAULT 0,
                created_at TEXT NOT NULL DEFAULT '',
                updated_at TEXT NOT NULL DEFAULT ''
            )",
        )
        .execute(&db)
        .await?;
        sqlx::query(
            "CREATE TABLE chat_sessions (
                id TEXT PRIMARY KEY,
                llm_models TEXT,
                llm_provider_ids TEXT
            )",
        )
        .execute(&db)
        .await?;
        sqlx::query(
            "INSERT INTO chat_sessions (id, llm_models, llm_provider_ids) VALUES ('s1', ?, '[]')",
        )
        .bind(
            r#"[{"provider":"deepseek","model":"deepseek-chat","api_key":"sk-inline","base_url":"https://api.deepseek.com/v1","max_tokens":4096,"temperature":0.7},{"provider":"ollama","model":"llama3","api_key":"","base_url":"http://localhost:11434"}]"#,
        )
        .execute(&db)
        .await?;

        super::migrate_inline_session_keys(&db).await?;

        let (count, id, key): (i64, String, String) = sqlx::query_as(
            "SELECT COUNT(*), id, api_key FROM llm_providers WHERE api_key = 'sk-inline'",
        )
        .fetch_one(&db)
        .await?;
        assert_eq!(count, 1);
        assert_eq!(
            id,
            crate::core::llm_provider_service::deterministic_id_for_key(
                "deepseek",
                "https://api.deepseek.com/v1",
                "deepseek-chat",
                "sk-inline"
            )
        );
        assert_eq!(key, "sk-inline");

        let (models, ids): (String, String) =
            sqlx::query_as("SELECT llm_models, llm_provider_ids FROM chat_sessions WHERE id = 's1'")
                .fetch_one(&db)
                .await?;
        assert!(!models.contains("sk-inline"), "session must not keep the key: {models}");
        let parsed: serde_json::Value = serde_json::from_str(&models)?;
        assert_eq!(parsed.as_array().map(|a| a.len()), Some(1), "{parsed}");
        assert_eq!(parsed[0]["provider"], serde_json::json!("ollama"));
        let parsed_ids: Vec<String> = serde_json::from_str(&ids)?;
        assert_eq!(parsed_ids, vec![id.clone()]);

        // Idempotent: the remaining block has no key, so nothing more happens.
        super::migrate_inline_session_keys(&db).await?;
        let (count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM llm_providers")
            .fetch_one(&db)
            .await?;
        assert_eq!(count, 1);

        sqlx::query("SELECT crsql_finalize()").execute(&db).await?;
        db.close().await;
        Ok(())
    }

    /// The legacy app_settings pointer folds into the pool's is_default star
    /// and is cleared, leaving one default source.
    #[tokio::test]
    async fn default_provider_pointer_migrates_to_star() -> anyhow::Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "siku-default-pointer-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        let db = connect_with_crsqlite(&dir.join("test.db")).await?;

        sqlx::query(
            "CREATE TABLE llm_providers (
                id TEXT PRIMARY KEY NOT NULL,
                name TEXT NOT NULL DEFAULT '',
                provider TEXT NOT NULL DEFAULT '',
                model TEXT NOT NULL DEFAULT '',
                api_key TEXT NOT NULL DEFAULT '',
                base_url TEXT NOT NULL DEFAULT '',
                proxy TEXT,
                max_tokens INTEGER DEFAULT 4096,
                temperature REAL DEFAULT 0.7,
                extra_body TEXT,
                is_default INTEGER DEFAULT 0,
                is_vision INTEGER DEFAULT 0,
                sort_order INTEGER DEFAULT 0,
                created_at TEXT NOT NULL DEFAULT '',
                updated_at TEXT NOT NULL DEFAULT ''
            )",
        )
        .execute(&db)
        .await?;
        sqlx::query(
            "CREATE TABLE settings (
                key TEXT PRIMARY KEY NOT NULL,
                value TEXT NOT NULL DEFAULT '',
                updated_at TEXT NOT NULL DEFAULT ''
            )",
        )
        .execute(&db)
        .await?;
        sqlx::query(
            "INSERT INTO llm_providers (id, name, provider, model, api_key, base_url, created_at, updated_at) \
             VALUES ('p1', 'P1', 'deepseek', 'deepseek-chat', 'sk-1', 'https://api.deepseek.com/v1', 't', 't'), \
                    ('p2', 'P2', 'openai', 'gpt-4o', 'sk-2', 'https://api.openai.com/v1', 't', 't')",
        )
        .execute(&db)
        .await?;
        let mut settings = crate::core::models::AppSettings::default();
        settings.default_llm_provider_id = Some("p1".to_string());
        let json = serde_json::to_string(&settings)?;
        sqlx::query("INSERT INTO settings (key, value, updated_at) VALUES ('app_settings', ?, 't')")
            .bind(json)
            .execute(&db)
            .await?;

        super::migrate_default_provider_pointer(&db).await?;

        let (p1_default,): (i64,) =
            sqlx::query_as("SELECT is_default FROM llm_providers WHERE id = 'p1'")
                .fetch_one(&db)
                .await?;
        let (p2_default,): (i64,) =
            sqlx::query_as("SELECT is_default FROM llm_providers WHERE id = 'p2'")
                .fetch_one(&db)
                .await?;
        assert_eq!(p1_default, 1);
        assert_eq!(p2_default, 0);
        let loaded = crate::core::settings_service::load_app_settings(&db)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;
        assert!(loaded.default_llm_provider_id.is_none());

        // Idempotent.
        super::migrate_default_provider_pointer(&db).await?;
        let (p1_default,): (i64,) =
            sqlx::query_as("SELECT is_default FROM llm_providers WHERE id = 'p1'")
                .fetch_one(&db)
                .await?;
        assert_eq!(p1_default, 1);

        sqlx::query("SELECT crsql_finalize()").execute(&db).await?;
        db.close().await;
        Ok(())
    }

    /// Crash recovery: if the app died between the RENAME and DROP of the
    /// attachments rebuild, the next startup has an empty FK-free
    /// `attachments` (recreated by schema_init's CREATE TABLE IF NOT EXISTS)
    /// plus a stranded `attachments_old` — and the `REFERENCES` guard no
    /// longer fires. The migration must merge the stranded rows back
    /// (OR IGNORE also covers rows already copied before a later crash point)
    /// and drop the old table.
    #[tokio::test]
    async fn sync_schema_v2_recovers_stranded_attachments_old() -> anyhow::Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "siku-attach-recover-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        let db = connect_with_crsqlite(&dir.join("test.db")).await?;

        sqlx::query(
            "CREATE TABLE papers (id TEXT PRIMARY KEY NOT NULL, title TEXT NOT NULL DEFAULT '')",
        )
        .execute(&db)
        .await?;
        sqlx::query("INSERT INTO papers (id, title) VALUES ('p1', 'Paper One')")
            .execute(&db)
            .await?;

        // Post-crash state: the FK-free table recreated by schema_init holds
        // only what the interrupted INSERT had already copied…
        sqlx::query(
            "CREATE TABLE attachments (
                id TEXT PRIMARY KEY NOT NULL,
                paper_id TEXT NOT NULL DEFAULT '',
                file_name TEXT NOT NULL DEFAULT '',
                file_path TEXT NOT NULL DEFAULT '',
                file_type TEXT NOT NULL DEFAULT '',
                description TEXT,
                created_at TEXT NOT NULL DEFAULT ''
            )",
        )
        .execute(&db)
        .await?;
        sqlx::query(
            "INSERT INTO attachments (id, paper_id, file_name, file_path, file_type, created_at) \
             VALUES ('att-copied', 'p1', 'main.pdf', 'blobs/x.pdf', 'pdf', '2026-01-01T00:00:00Z')",
        )
        .execute(&db)
        .await?;
        // …while the legacy table (still carrying the FK) holds everything.
        sqlx::query(
            "CREATE TABLE attachments_old (
                id TEXT PRIMARY KEY,
                paper_id TEXT NOT NULL REFERENCES papers(id) ON DELETE CASCADE,
                file_name TEXT NOT NULL,
                file_path TEXT NOT NULL,
                file_type TEXT NOT NULL,
                description TEXT,
                created_at TEXT NOT NULL
            )",
        )
        .execute(&db)
        .await?;
        sqlx::query(
            "INSERT INTO attachments_old (id, paper_id, file_name, file_path, file_type, created_at) \
             VALUES ('att-copied', 'p1', 'main.pdf', 'blobs/x.pdf', 'pdf', '2026-01-01T00:00:00Z'), \
                    ('att-stranded', 'p1', 'supp.pdf', 'blobs/y.pdf', 'pdf', '2026-01-01T00:00:00Z')",
        )
        .execute(&db)
        .await?;

        super::migrate_sync_schema_v2(&db).await?;

        let names: Vec<String> = sqlx::query_scalar(
            "SELECT file_name FROM attachments ORDER BY id",
        )
        .fetch_all(&db)
        .await?;
        assert_eq!(names, vec!["main.pdf", "supp.pdf"], "stranded rows must be merged back");
        let old_left: (i64,) = sqlx::query_as(
            "SELECT count(*) FROM sqlite_master WHERE type='table' AND name='attachments_old'",
        )
        .fetch_one(&db)
        .await?;
        assert_eq!(old_left.0, 0, "attachments_old must be dropped");

        // Idempotent: a second run leaves the data untouched.
        super::migrate_sync_schema_v2(&db).await?;
        let (count,): (i64,) = sqlx::query_as("SELECT count(*) FROM attachments")
            .fetch_one(&db)
            .await?;
        assert_eq!(count, 2);

        sqlx::query("SELECT crsql_finalize()").execute(&db).await?;
        db.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn core_tables_register_as_crr() -> anyhow::Result<()> {
        let dir = std::env::temp_dir().join(format!("siku-crr-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        let db_path = dir.join("test.db");
        let db = connect_with_crsqlite(&db_path).await?;

        sqlx::query(SCHEMA_INIT_SQL).execute(&db).await?;

        register_crr_tables(&db, CORE_SYNC_TABLES).await?;

        for table in CORE_SYNC_TABLES {
            let clock: (i64,) = sqlx::query_as(
                "SELECT count(*) FROM sqlite_master WHERE type='table' AND name = ?",
            )
            .bind(format!("{}__crsql_clock", table))
            .fetch_one(&db)
            .await?;
            assert_eq!(clock.0, 1, "{} should be a CRR", table);
        }

        // Idempotency: re-registering should succeed without error.
        register_crr_tables(&db, CORE_SYNC_TABLES).await?;

        // CR-SQLite requires explicit finalization before closing the connection.
        sqlx::query("SELECT crsql_finalize()").execute(&db).await?;
        db.close().await;

        Ok(())
    }

    #[tokio::test]
    async fn optional_tables_register_as_crr() -> anyhow::Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "siku-crr-optional-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        let db_path = dir.join("test.db");
        let db = connect_with_crsqlite(&db_path).await?;

        sqlx::query(SCHEMA_INIT_SQL).execute(&db).await?;
        register_crr_tables(&db, CORE_SYNC_TABLES).await?;
        register_crr_tables(&db, OPTIONAL_SYNC_TABLES).await?;

        for table in OPTIONAL_SYNC_TABLES {
            let clock: (i64,) = sqlx::query_as(
                "SELECT count(*) FROM sqlite_master WHERE type='table' AND name = ?",
            )
            .bind(format!("{}__crsql_clock", table))
            .fetch_one(&db)
            .await?;
            assert_eq!(clock.0, 1, "{} should be a CRR", table);
        }

        sqlx::query("SELECT crsql_finalize()").execute(&db).await?;
        db.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn crr_triggers_are_refreshed_after_schema_change() -> anyhow::Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "siku-crr-stale-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        let db_path = dir.join("test.db");
        let db = connect_with_crsqlite(&db_path).await?;

        sqlx::query(SCHEMA_INIT_SQL).execute(&db).await?;

        // Register chat_sessions while it has the original schema.
        register_crr_tables(&db, &["chat_sessions"]).await?;

        // Add a column after CRR registration, simulating a future migration.
        sqlx::query("ALTER TABLE chat_sessions ADD COLUMN new_test_col TEXT")
            .execute(&db)
            .await?;

        // Re-registering must detect the stale trigger and recreate it.
        register_crr_tables(&db, &["chat_sessions"]).await?;

        let trigger_sql: Option<(String,)> = sqlx::query_as(
            "SELECT sql FROM sqlite_master WHERE type='trigger' AND name = 'chat_sessions__crsql_utrig'",
        )
        .fetch_optional(&db)
        .await?;
        let trigger_sql = trigger_sql.expect("update trigger should exist").0;
        assert!(
            trigger_sql.contains("NEW.\"new_test_col\""),
            "update trigger should reference the newly added column: {trigger_sql}"
        );

        // An UPDATE on the migrated table must not fail with a value-count mismatch.
        sqlx::query("INSERT INTO chat_sessions (id, title) VALUES ('s1', 't')")
            .execute(&db)
            .await?;
        sqlx::query("UPDATE chat_sessions SET title = 'updated' WHERE id = 's1'")
            .execute(&db)
            .await?;

        sqlx::query("SELECT crsql_finalize()").execute(&db).await?;
        db.close().await;
        Ok(())
    }

    /// Regression test for the startup crash "migration failed for
    /// chat_sessions max_tokens resemantic: expected 59 values, got 57":
    /// a data-migration UPDATE on a table whose CRR triggers went stale
    /// (columns added after registration) must refresh the triggers first —
    /// register_crr_tables runs too late (after all migrations).
    #[tokio::test]
    async fn data_migration_update_refreshes_stale_crr_triggers() -> anyhow::Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "siku-crr-migration-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        let db_path = dir.join("test.db");
        let db = connect_with_crsqlite(&db_path).await?;

        sqlx::query(SCHEMA_INIT_SQL).execute(&db).await?;
        sqlx::query("INSERT INTO chat_sessions (id, title) VALUES ('s1', 't')")
            .execute(&db)
            .await?;

        // CRR registered against the current schema, then a later migration
        // adds a column — the update trigger is now stale.
        register_crr_tables(&db, &["chat_sessions"]).await?;
        sqlx::query("ALTER TABLE chat_sessions ADD COLUMN another_test_col TEXT")
            .execute(&db)
            .await?;

        // Without the refresh the UPDATE would fail inside the stale trigger.
        refresh_stale_crr_triggers(&db, "chat_sessions").await?;
        sqlx::query("UPDATE chat_sessions SET another_test_col = 'x' WHERE id = 's1'")
            .execute(&db)
            .await?;

        // No-op for a table that is not a CRR (must not register it).
        refresh_stale_crr_triggers(&db, "papers").await?;
        let clock: (i64,) = sqlx::query_as(
            "SELECT count(*) FROM sqlite_master WHERE type='table' AND name = 'papers__crsql_clock'",
        )
        .fetch_one(&db)
        .await?;
        assert_eq!(clock.0, 0, "refresh must not register a non-CRR table");

        sqlx::query("SELECT crsql_finalize()").execute(&db).await?;
        db.close().await;
        Ok(())
    }

    /// Regression test for the shutdown panic
    /// ("(code: 5) unable to close due to unfinalized statements or unfinished
    /// backups", sqlx handle.rs). finalize_db must wait for connections that
    /// are still checked out at shutdown (a background task that has not yet
    /// observed the shutdown signal), finalize them, and close the pool
    /// without sqlite3_close panicking.
    #[tokio::test]
    async fn finalize_db_waits_for_connections_returned_during_shutdown() -> anyhow::Result<()> {
        let dir = std::env::temp_dir().join(format!("siku-finalize-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        let db_path = dir.join("test.db");
        let db = connect_with_crsqlite_max(&db_path, 2).await?;

        sqlx::query(SCHEMA_INIT_SQL).execute(&db).await?;
        register_crr_tables(&db, CORE_SYNC_TABLES).await?;
        // Touch the CRR so the extension prepares (and caches) statements on
        // the pooled connections — exactly the state that panics on close if
        // crsql_finalize() is skipped.
        sqlx::query("INSERT INTO notes (id, title, content) VALUES ('n1', 't', 'c')")
            .execute(&db)
            .await?;

        // Occupy one connection, like a background task that has not yet
        // observed the shutdown signal.
        let held = db.acquire().await?;

        // Finalize while one connection is still checked out: the poll-acquire
        // loop must wait for the holder, finalize it too, and close the pool
        // without panicking inside ConnectionHandle::drop.
        let pool = db.clone();
        let finalize_task = tokio::spawn(async move {
            finalize_db(&pool).await.unwrap();
        });

        // Release the connection after the first acquire attempt has timed out.
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        drop(held);

        tokio::time::timeout(std::time::Duration::from_secs(40), finalize_task)
            .await
            .map_err(|_| anyhow::anyhow!("finalize_db did not complete in time"))??;

        Ok(())
    }

    /// A seed imported onto a NEW machine must recast the cr-sqlite site_id.
    /// The seed is a byte copy of the source machine's database — site
    /// identity included — so without the recast both machines share one
    /// site_id, their version vectors collide, and sync breaks in both
    /// directions (production incident; fixed live by hand at the time).
    #[tokio::test]
    async fn seed_import_recast_site_id_differs_from_source() -> anyhow::Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "siku-seed-siteid-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;

        // Source machine's database.
        let src_path = dir.join("source.db");
        let src = connect_with_crsqlite(&src_path).await?;
        sqlx::query(SCHEMA_INIT_SQL).execute(&src).await?;
        register_crr_tables(&src, CORE_SYNC_TABLES).await?;
        let src_site: Vec<u8> =
            sqlx::query_scalar("SELECT site_id FROM crsql_site_id WHERE ordinal = 0")
                .fetch_one(&src)
                .await?;
        sqlx::query("SELECT crsql_finalize()").execute(&src).await?;
        src.close().await;

        // The seed lands on the fresh machine as a copy of that database file.
        let imported_path = dir.join("imported.db");
        std::fs::copy(&src_path, &imported_path)?;
        let imported = connect_with_crsqlite(&imported_path).await?;
        let before: Vec<u8> =
            sqlx::query_scalar("SELECT site_id FROM crsql_site_id WHERE ordinal = 0")
                .fetch_one(&imported)
                .await?;
        assert_eq!(
            before, src_site,
            "an imported seed initially carries the source machine's site_id"
        );

        recast_crr_site_id(&imported).await?;
        let after: Vec<u8> =
            sqlx::query_scalar("SELECT site_id FROM crsql_site_id WHERE ordinal = 0")
                .fetch_one(&imported)
                .await?;
        assert_ne!(after, src_site, "a fresh machine must mint its own site_id");
        assert_eq!(after.len(), 16, "site_id is a 16-byte blob");

        sqlx::query("SELECT crsql_finalize()").execute(&imported).await?;
        imported.close().await;
        Ok(())
    }

    /// An old-style library: chunks with content and the trigram index, but no
    /// `search_text` column and no bigram index yet.
    async fn legacy_chunk_db() -> Db {
        let db = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("in-memory sqlite");
        sqlx::raw_sql(
            "CREATE TABLE chunks (
                 id TEXT PRIMARY KEY,
                 paper_id TEXT NOT NULL,
                 content TEXT NOT NULL,
                 chunk_index INTEGER NOT NULL,
                 token_count INTEGER,
                 created_at TEXT NOT NULL
             );
             CREATE VIRTUAL TABLE chunks_fts USING fts5(
                 content, tokenize='trigram', content='chunks', content_rowid='rowid'
             );
             INSERT INTO chunks (id, paper_id, content, chunk_index, created_at) VALUES
                 ('c0', 'p1', '本文提出了一种基于注意力的语义分割方法。', 0, 't'),
                 ('c1', 'p1', '实验使用公开数据集评测，评价指标为 mIoU。', 1, 't');",
        )
        .execute(&db)
        .await
        .expect("legacy schema");
        db
    }

    async fn bigram_hits(db: &Db, term: &str) -> Vec<String> {
        let expr = crate::ai::query::bigram_match_expr(&[term.to_string()]).expect("expr");
        sqlx::query_scalar::<_, String>(
            "SELECT c.id FROM chunks_fts_bi f JOIN chunks c ON c.rowid = f.rowid \
             WHERE chunks_fts_bi MATCH ?",
        )
        .bind(expr)
        .fetch_all(db)
        .await
        .expect("bigram query")
    }

    /// The migration must index rows that already exist. With the first
    /// version's `content_rowid='search_text'` this rebuild failed with
    /// SQLITE_CORRUPT_VTAB (267), which aborted app startup on every library
    /// that was not empty.
    #[tokio::test]
    async fn bigram_index_migrates_a_non_empty_library() {
        let db = legacy_chunk_db().await;
        migrate_chunk_bigram_index(&db).await.expect("migration");

        let sql: String =
            sqlx::query_scalar("SELECT sql FROM sqlite_master WHERE name = 'chunks_fts_bi'")
                .fetch_one(&db)
                .await
                .expect("definition");
        assert!(
            sql.contains("content_rowid='rowid'"),
            "content_rowid 必须是整数 rowid 列，实际: {sql}"
        );

        assert_eq!(bigram_hits(&db, "方法").await, vec!["c0".to_string()]);
        assert_eq!(bigram_hits(&db, "指标").await, vec!["c1".to_string()]);
    }

    /// The index must stay in sync through the delete path of its triggers.
    #[tokio::test]
    async fn bigram_index_follows_updates_and_deletes() {
        let db = legacy_chunk_db().await;
        migrate_chunk_bigram_index(&db).await.expect("migration");

        sqlx::query("UPDATE chunks SET content = '改成了图神经网络相关的内容。', search_text = ? WHERE id = 'c0'")
            .bind(crate::ai::query::bigram_index_text("改成了图神经网络相关的内容。"))
            .execute(&db)
            .await
            .expect("update");
        assert!(bigram_hits(&db, "方法").await.is_empty(), "旧词必须从索引里消失");
        assert_eq!(bigram_hits(&db, "网络").await, vec!["c0".to_string()]);

        sqlx::query("DELETE FROM chunks WHERE id = 'c1'")
            .execute(&db)
            .await
            .expect("delete");
        assert!(bigram_hits(&db, "指标").await.is_empty());
    }

    /// The exact shape of a library that hit the broken definition: schema init
    /// created the bigram table and its triggers with `content_rowid` pointing
    /// at a TEXT column, and `search_text` is still empty because the backfill
    /// died on its first UPDATE — the delete path of the broken trigger raises
    /// SQLITE_CORRUPT_VTAB there. The repair therefore has to happen BEFORE any
    /// write to `chunks`.
    #[tokio::test]
    async fn broken_definition_present_before_the_backfill_is_repaired() {
        let db = legacy_chunk_db().await;
        sqlx::raw_sql(
            "ALTER TABLE chunks ADD COLUMN search_text TEXT NOT NULL DEFAULT '';
             CREATE VIRTUAL TABLE chunks_fts_bi USING fts5(
                 search_text, tokenize='unicode61',
                 content='chunks', content_rowid='search_text'
             );
             CREATE TRIGGER chunks_fts_bi_ai AFTER INSERT ON chunks BEGIN
                 INSERT INTO chunks_fts_bi(rowid, search_text) VALUES (new.rowid, new.search_text);
             END;
             CREATE TRIGGER chunks_fts_bi_ad AFTER DELETE ON chunks BEGIN
                 INSERT INTO chunks_fts_bi(chunks_fts_bi, rowid, search_text) VALUES('delete', old.rowid, old.search_text);
             END;
             CREATE TRIGGER chunks_fts_bi_au AFTER UPDATE ON chunks BEGIN
                 INSERT INTO chunks_fts_bi(chunks_fts_bi, rowid, search_text) VALUES('delete', old.rowid, old.search_text);
                 INSERT INTO chunks_fts_bi(rowid, search_text) VALUES (new.rowid, new.search_text);
             END;",
        )
        .execute(&db)
        .await
        .expect("state after the broken schema init");

        // `search_text` is empty for every row: the backfill never ran.
        migrate_chunk_bigram_index(&db)
            .await
            .expect("迁移必须在回填前先修掉坏定义，否则 UPDATE 会撞 267");

        let empty: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM chunks WHERE search_text = ''")
            .fetch_one(&db)
            .await
            .expect("count");
        assert_eq!(empty, 0, "回填必须完成");
        assert_eq!(bigram_hits(&db, "方法").await, vec!["c0".to_string()]);
    }

    /// A database left behind by the broken migration (the virtual table was
    /// created before the rebuild failed) must be repaired, not just new ones
    /// created correctly.
    #[tokio::test]
    async fn broken_bigram_index_is_repaired() {
        let db = legacy_chunk_db().await;
        // Reproduce the state after the failing run: column added, values
        // backfilled, virtual table created with the wrong rowid column.
        sqlx::query("ALTER TABLE chunks ADD COLUMN search_text TEXT NOT NULL DEFAULT ''")
            .execute(&db)
            .await
            .expect("add column");
        for (id, content) in [("c0", "本文提出了一种基于注意力的语义分割方法。"), ("c1", "实验使用公开数据集评测，评价指标为 mIoU。")] {
            sqlx::query("UPDATE chunks SET search_text = ? WHERE id = ?")
                .bind(crate::ai::query::bigram_index_text(content))
                .bind(id)
                .execute(&db)
                .await
                .expect("backfill");
        }
        sqlx::raw_sql(
            "CREATE VIRTUAL TABLE chunks_fts_bi USING fts5(
                 search_text, tokenize='unicode61',
                 content='chunks', content_rowid='search_text'
             );",
        )
        .execute(&db)
        .await
        .expect("broken table");

        migrate_chunk_bigram_index(&db).await.expect("repair");

        let sql: String =
            sqlx::query_scalar("SELECT sql FROM sqlite_master WHERE name = 'chunks_fts_bi'")
                .fetch_one(&db)
                .await
                .expect("definition");
        assert!(sql.contains("content_rowid='rowid'"), "修复后仍用错列: {sql}");
        assert_eq!(bigram_hits(&db, "方法").await, vec!["c0".to_string()]);
    }

    /// A damaged full-text index must be rebuildable, and the rebuild must
    /// leave both indexes queryable — a corrupt index showing up at startup
    /// used to take the whole app down.
    #[tokio::test]
    async fn damaged_chunk_fts_is_rebuilt_from_chunks() {
        let db = legacy_chunk_db().await;
        migrate_chunk_bigram_index(&db).await.expect("migration");
        // Damage the index behind FTS5's back: drop one of its shadow tables.
        sqlx::query("DROP TABLE chunks_fts_bi_data")
            .execute(&db)
            .await
            .expect("drop shadow table");

        rebuild_chunk_fts(&db).await.expect("rebuild");

        assert_eq!(bigram_hits(&db, "方法").await, vec!["c0".to_string()]);
        let trigram: Vec<String> = sqlx::query_scalar(
            "SELECT c.id FROM chunks_fts f JOIN chunks c ON c.rowid = f.rowid \
             WHERE chunks_fts MATCH '语义分割'",
        )
        .fetch_all(&db)
        .await
        .expect("trigram query");
        assert_eq!(trigram, vec!["c0".to_string()]);
        // The rewrite must leave one trigger set per index, not duplicates.
        let triggers: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'trigger' AND name LIKE 'chunks_fts%'",
        )
        .fetch_one(&db)
        .await
        .expect("trigger count");
        assert_eq!(triggers, 6, "两个索引各 3 个触发器");
    }

    /// Only index damage justifies the rebuild detour; real problems must
    /// still surface.
    #[test]
    fn corruption_detection_does_not_swallow_other_errors() {
        for msg in [
            "error returned from database: (code: 267) database disk image is malformed",
            "fts5: corruption found in the index",
        ] {
            let err = anyhow::anyhow!("{}", msg);
            assert!(is_fts_corruption(&err), "应判为索引损坏: {msg}");
        }
        for msg in [
            "no such table: chunks",
            "attempt to write a readonly database",
            "UNIQUE constraint failed: chunks.id",
        ] {
            let err = anyhow::anyhow!("{}", msg);
            assert!(!is_fts_corruption(&err), "不应判为索引损坏: {msg}");
        }
    }
    async fn test_db() -> Db {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("in-memory sqlite");
        sqlx::raw_sql(include_str!("../../schema_init.sql"))
            .execute(&pool)
            .await
            .expect("schema");
        sqlx::query(
            "INSERT INTO papers (id, title, created_at, updated_at) VALUES ('p1', '测试', 't', 't')",
        )
        .execute(&pool)
        .await
        .unwrap();
        pool
    }

    /// The placeholder label must never collide with a real model name.
    ///
    /// It used to be `BAAI/bge-small-zh-v1.5`, which is exactly what a local
    /// endpoint serves: stale placeholder rows then looked up-to-date, were
    /// never re-embedded, and were scored against real query vectors.
    #[test]
    fn placeholder_label_is_disjoint_from_real_model_names() {
        use crate::ai::embedder::{model_label, PLACEHOLDER_MODEL, RECOMMENDED_LOCAL_MODEL};
        assert_eq!(model_label(false, RECOMMENDED_LOCAL_MODEL), PLACEHOLDER_MODEL);
        assert_ne!(model_label(false, RECOMMENDED_LOCAL_MODEL), RECOMMENDED_LOCAL_MODEL);
        assert_eq!(
            model_label(true, RECOMMENDED_LOCAL_MODEL),
            RECOMMENDED_LOCAL_MODEL,
            "真实后端必须用自己的模型名当标签"
        );
    }

    /// Existing placeholder rows are relabelled so the vector leg ignores them
    /// and the re-embed query picks them up; real vectors keep their label.
    #[tokio::test]
    async fn placeholder_embeddings_are_relabelled_and_real_ones_kept() {
        let db = test_db().await;
        let content = "本文提出了一种基于注意力的语义分割方法。";
        sqlx::query(
            "INSERT INTO chunks (id, paper_id, content, search_text, block_type, is_tail, chunk_index, created_at)
             VALUES ('c0', 'p1', ?, '', 'prose', 0, 0, 't')",
        )
        .bind(content)
        .execute(&db)
        .await
        .unwrap();

        let placeholder = crate::ai::embedder::generate_fallback_embedding(content);
        let real: Vec<f32> = (0..512).map(|i| i as f32 / 512.0).collect();
        for (chunk_id, vector) in [("c0", &placeholder)] {
            let blob: Vec<u8> = vector.iter().flat_map(|f| f.to_le_bytes()).collect();
            sqlx::query(
                "INSERT INTO embeddings (chunk_id, model, dimensions, vector, created_at)
                 VALUES (?, ?, 512, ?, 't')",
            )
            .bind(chunk_id)
            .bind(crate::ai::embedder::RECOMMENDED_LOCAL_MODEL)
            .bind(blob)
            .execute(&db)
            .await
            .unwrap();
        }
        let real_blob: Vec<u8> = real.iter().flat_map(|f| f.to_le_bytes()).collect();
        sqlx::query(
            "INSERT INTO chunks (id, paper_id, content, search_text, block_type, is_tail, chunk_index, created_at)
             VALUES ('c1', 'p1', '另一段内容', '', 'prose', 0, 1, 't')",
        )
        .execute(&db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO embeddings (chunk_id, model, dimensions, vector, created_at)
             VALUES ('c1', ?, 512, ?, 't')",
        )
        .bind(crate::ai::embedder::RECOMMENDED_LOCAL_MODEL)
        .bind(real_blob)
        .execute(&db)
        .await
        .unwrap();

        // Discriminating probes: is writing `settings` possible at all here?
        println!(
            "PROBE settings 裸写: {:?}",
            sqlx::query("INSERT INTO settings (key, value, updated_at) VALUES ('probe.bare', '1', 't')")
                .execute(&db)
                .await
                .map(|_| "ok")
                .map_err(|e| e.to_string())
        );
        let tx_probe = async {
            let mut tx = db.begin().await?;
            sqlx::query("INSERT INTO settings (key, value, updated_at) VALUES ('probe.tx', '1', 't')")
                .execute(&mut *tx)
                .await?;
            tx.commit().await
        };
        println!("PROBE settings 事务内写: {:?}", tx_probe.await.map(|_| "ok").map_err(|e: sqlx::Error| e.to_string()));
        let crr: Vec<(String,)> = sqlx::query_as("SELECT name FROM sqlite_master WHERE name LIKE 'crsql%'")
            .fetch_all(&db)
            .await
            .unwrap_or_default();
        println!("PROBE crsql 元数据表: {:?}", crr.iter().map(|r| r.0.as_str()).collect::<Vec<_>>());

        relabel_placeholder_embeddings(&db).await.expect("relabel");

        let placeholder_rows: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM embeddings WHERE model = ?")
                .bind(crate::ai::embedder::PLACEHOLDER_MODEL)
                .fetch_one(&db)
                .await
                .unwrap();
        let real_rows: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM embeddings WHERE model = ? AND chunk_id = 'c1'",
        )
        .bind(crate::ai::embedder::RECOMMENDED_LOCAL_MODEL)
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(placeholder_rows, 1, "占位向量应被改标");
        assert_eq!(real_rows, 1, "真实向量必须保持原标签");
    }

    /// Legacy (pre-CRR) research table shapes: FK + CHECK constraints and a
    /// nullable `TEXT PRIMARY KEY`.
    async fn setup_legacy_research_tables(db: &Db) -> anyhow::Result<()> {
        sqlx::query(
            "CREATE TABLE research_topics (id TEXT PRIMARY KEY, name TEXT NOT NULL, description TEXT, keywords TEXT NOT NULL DEFAULT '[]', status TEXT NOT NULL DEFAULT 'active' CHECK(status IN ('active','paused','completed','archived')), created_at TEXT NOT NULL, updated_at TEXT NOT NULL)",
        )
        .execute(db)
        .await?;
        sqlx::query(
            "CREATE TABLE research_sources (id TEXT PRIMARY KEY, topic_id TEXT NOT NULL REFERENCES research_topics(id) ON DELETE CASCADE, source_type TEXT NOT NULL CHECK(source_type IN ('arxiv','scholar','crossref','manual')), source_id TEXT, title TEXT, authors TEXT, url TEXT, doi TEXT, status TEXT NOT NULL DEFAULT 'discovered' CHECK(status IN ('discovered','downloaded','imported','read')), metadata TEXT NOT NULL DEFAULT '{}', discovered_at TEXT NOT NULL, processed_at TEXT)",
        )
        .execute(db)
        .await?;
        sqlx::query("INSERT INTO research_topics VALUES ('t1','AI safety',NULL,'[]','active','2026-01-01','2026-01-01')")
            .execute(db)
            .await?;
        sqlx::query("INSERT INTO research_sources (id, topic_id, source_type, source_id, title, authors, url, doi, status, metadata, discovered_at) VALUES ('s1','t1','arxiv','2501.0001','Paper','[]','http://x','','discovered','{}','2026-01-01')")
            .execute(db)
            .await?;
        Ok(())
    }

    async fn research_repro_db(tag: &str) -> anyhow::Result<(std::path::PathBuf, Db)> {
        let dir = std::env::temp_dir().join(format!(
            "siku-research-{}-{}-{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        let db = connect_with_crsqlite(&dir.join("r.db")).await?;
        Ok((dir, db))
    }

    /// The legacy tables are rebuilt into CRR-compatible shapes, rows survive,
    /// and the rebuilt tables register as CRRs without error.
    #[tokio::test]
    async fn research_rebuild_migrates_legacy_tables_and_keeps_rows() -> anyhow::Result<()> {
        let (_dir, db) = research_repro_db("legacy").await?;
        setup_legacy_research_tables(&db).await?;

        super::migrate_research_crr_tables(&db).await?;

        let (topic,): (String,) =
            sqlx::query_as("SELECT name FROM research_topics WHERE id = 't1'")
                .fetch_one(&db)
                .await?;
        assert_eq!(topic, "AI safety", "topic rows must survive the rebuild");
        let (title,): (String,) =
            sqlx::query_as("SELECT title FROM research_sources WHERE id = 's1'")
                .fetch_one(&db)
                .await?;
        assert_eq!(title, "Paper", "source rows must survive the rebuild");
        let topics_ddl: (String,) = sqlx::query_as(
            "SELECT sql FROM sqlite_master WHERE type='table' AND name='research_topics'",
        )
        .fetch_one(&db)
        .await?;
        assert!(topics_ddl.0.contains("PRIMARY KEY NOT NULL"));
        let sources_ddl: (String,) = sqlx::query_as(
            "SELECT sql FROM sqlite_master WHERE type='table' AND name='research_sources'",
        )
        .fetch_one(&db)
        .await?;
        assert!(!sources_ddl.0.contains("REFERENCES"), "FK must be gone");

        // Rebuilt tables must register as CRRs (legacy shapes were rejected).
        register_crr_tables(&db, &["research_topics", "research_sources"]).await?;

        // Idempotent: a second run is a no-op and keeps the data.
        super::migrate_research_crr_tables(&db).await?;
        let (count,): (i64,) = sqlx::query_as("SELECT count(*) FROM research_sources")
            .fetch_one(&db)
            .await?;
        assert_eq!(count, 1);

        sqlx::query("SELECT crsql_finalize()").execute(&db).await?;
        db.close().await;
        Ok(())
    }

    /// Legacy link tables carry checked FKs (REFERENCES ... ON DELETE
    /// CASCADE) that crsqlite refuses to register; the rebuild must strip
    /// them and keep the rows.
    #[tokio::test]
    async fn link_rebuild_strips_checked_fks_and_keeps_rows() -> anyhow::Result<()> {
        let (_dir, db) = research_repro_db("link-fks").await?;
        sqlx::query("CREATE TABLE notes (id TEXT PRIMARY KEY)")
            .execute(&db)
            .await?;
        sqlx::query("CREATE TABLE papers (id TEXT PRIMARY KEY)")
            .execute(&db)
            .await?;
        sqlx::query(
            "CREATE TABLE note_links (
                source_id TEXT NOT NULL REFERENCES notes(id) ON DELETE CASCADE,
                target_id TEXT NOT NULL REFERENCES notes(id) ON DELETE CASCADE,
                context TEXT,
                created_at TEXT NOT NULL,
                PRIMARY KEY (source_id, target_id)
            )",
        )
        .execute(&db)
        .await?;
        sqlx::query(
            "CREATE TABLE related_papers (
                paper_id TEXT NOT NULL REFERENCES papers(id) ON DELETE CASCADE,
                related_id TEXT NOT NULL REFERENCES papers(id) ON DELETE CASCADE,
                created_at TEXT NOT NULL,
                PRIMARY KEY (paper_id, related_id)
            )",
        )
        .execute(&db)
        .await?;
        sqlx::query(
            "CREATE TABLE paper_tags (
                paper_id TEXT NOT NULL REFERENCES papers(id) ON DELETE CASCADE,
                tag_id TEXT NOT NULL,
                PRIMARY KEY (paper_id, tag_id)
            )",
        )
        .execute(&db)
        .await?;
        sqlx::query(
            "CREATE TABLE paper_collections (
                paper_id TEXT NOT NULL REFERENCES papers(id) ON DELETE CASCADE,
                collection_id TEXT NOT NULL,
                PRIMARY KEY (paper_id, collection_id)
            )",
        )
        .execute(&db)
        .await?;
        sqlx::query("INSERT INTO notes VALUES ('a'), ('b')")
            .execute(&db)
            .await?;
        sqlx::query("INSERT INTO papers VALUES ('p1'), ('p2')")
            .execute(&db)
            .await?;
        sqlx::query("INSERT INTO note_links VALUES ('a', 'b', 'ctx', 'now')")
            .execute(&db)
            .await?;
        sqlx::query("INSERT INTO related_papers VALUES ('p1', 'p2', 'now')")
            .execute(&db)
            .await?;

        super::migrate_link_crr_tables(&db).await?;

        let (ctx,): (Option<String>,) =
            sqlx::query_as("SELECT context FROM note_links WHERE source_id = 'a'")
                .fetch_one(&db)
                .await?;
        assert_eq!(ctx.as_deref(), Some("ctx"), "rows must survive the rebuild");
        let (cnt,): (i64,) = sqlx::query_as("SELECT count(*) FROM related_papers")
            .fetch_one(&db)
            .await?;
        assert_eq!(cnt, 1);
        for t in ["note_links", "paper_tags", "paper_collections", "related_papers"] {
            let ddl: Option<(String,)> = sqlx::query_as(
                "SELECT sql FROM sqlite_master WHERE type='table' AND name = ?",
            )
            .bind(t)
            .fetch_optional(&db)
            .await?;
            if let Some((sql,)) = ddl {
                assert!(!sql.contains("REFERENCES"), "{t}: FK must be gone");
            }
        }
        // Rebuilt tables must register as CRRs (legacy shapes were rejected).
        register_crr_tables(&db, &["note_links", "paper_tags", "paper_collections", "related_papers"])
            .await?;

        // Idempotent: second run keeps the data.
        super::migrate_link_crr_tables(&db).await?;
        let (cnt,): (i64,) = sqlx::query_as("SELECT count(*) FROM note_links")
            .fetch_one(&db)
            .await?;
        assert_eq!(cnt, 1);

        sqlx::query("SELECT crsql_finalize()").execute(&db).await?;
        db.close().await;
        Ok(())
    }

    /// Crash recovery: a previous attempt died after DROP but before RENAME;
    /// schema_init then recreated an empty new-shaped main table while the
    /// stranded `<table>_new` still holds all rows. The migration must merge
    /// the stranded rows back instead of losing them or dying on the name
    /// collision.
    #[tokio::test]
    async fn research_rebuild_recovers_stranded_new_tables() -> anyhow::Result<()> {
        let (_dir, db) = research_repro_db("stranded").await?;

        // Main tables: new shape, empty (recreated by schema_init).
        sqlx::query(
            "CREATE TABLE research_topics (id TEXT PRIMARY KEY NOT NULL, name TEXT NOT NULL DEFAULT '', description TEXT, keywords TEXT NOT NULL DEFAULT '[]', status TEXT NOT NULL DEFAULT 'active', created_at TEXT NOT NULL DEFAULT '', updated_at TEXT NOT NULL DEFAULT '')",
        )
        .execute(&db)
        .await?;
        sqlx::query(
            "CREATE TABLE research_sources (id TEXT PRIMARY KEY NOT NULL, topic_id TEXT NOT NULL DEFAULT '', source_type TEXT NOT NULL DEFAULT '', source_id TEXT, title TEXT, authors TEXT, url TEXT, doi TEXT, status TEXT NOT NULL DEFAULT 'discovered', metadata TEXT NOT NULL DEFAULT '{}', relevance_score INTEGER, relevance_reason TEXT, discovered_at TEXT NOT NULL DEFAULT '', processed_at TEXT)",
        )
        .execute(&db)
        .await?;
        // Stranded copies holding the pre-crash data.
        sqlx::query(
            "CREATE TABLE research_topics_new (id TEXT PRIMARY KEY NOT NULL, name TEXT NOT NULL DEFAULT '', description TEXT, keywords TEXT NOT NULL DEFAULT '[]', status TEXT NOT NULL DEFAULT 'active', created_at TEXT NOT NULL DEFAULT '', updated_at TEXT NOT NULL DEFAULT '')",
        )
        .execute(&db)
        .await?;
        sqlx::query(
            "CREATE TABLE research_sources_new (id TEXT PRIMARY KEY NOT NULL, topic_id TEXT NOT NULL DEFAULT '', source_type TEXT NOT NULL DEFAULT '', source_id TEXT, title TEXT, authors TEXT, url TEXT, doi TEXT, status TEXT NOT NULL DEFAULT 'discovered', metadata TEXT NOT NULL DEFAULT '{}', relevance_score INTEGER, relevance_reason TEXT, discovered_at TEXT NOT NULL DEFAULT '', processed_at TEXT)",
        )
        .execute(&db)
        .await?;
        sqlx::query("INSERT INTO research_topics_new VALUES ('t1','AI safety',NULL,'[]','active','2026-01-01','2026-01-01')")
            .execute(&db)
            .await?;
        sqlx::query("INSERT INTO research_sources_new (id, topic_id, source_type, title, status, metadata, discovered_at) VALUES ('s1','t1','arxiv','Paper','discovered','{}','2026-01-01')")
            .execute(&db)
            .await?;
        // Plus a topic created after the crash — both must survive the merge.
        sqlx::query("INSERT INTO research_topics VALUES ('t2','Post-crash topic',NULL,'[]','active','2026-01-02','2026-01-02')")
            .execute(&db)
            .await?;

        super::migrate_research_crr_tables(&db).await?;

        let topic_names: Vec<String> =
            sqlx::query_scalar("SELECT name FROM research_topics ORDER BY id")
                .fetch_all(&db)
                .await?;
        assert_eq!(topic_names, vec!["AI safety", "Post-crash topic"]);
        let (count,): (i64,) = sqlx::query_as("SELECT count(*) FROM research_sources")
            .fetch_one(&db)
            .await?;
        assert_eq!(count, 1, "stranded source rows must be merged back");
        for t in ["research_topics_new", "research_sources_new"] {
            let (left,): (i64,) = sqlx::query_as(&format!(
                "SELECT count(*) FROM sqlite_master WHERE type='table' AND name='{t}'"
            ))
            .fetch_one(&db)
            .await?;
            assert_eq!(left, 0, "{t} must be gone");
        }

        sqlx::query("SELECT crsql_finalize()").execute(&db).await?;
        db.close().await;
        Ok(())
    }

    /// A stranded `<table>_new` over a still-legacy main table (a broken
    /// intermediate build crashed between CREATE and INSERT) must not kill
    /// startup with "there is already another table or index with this name":
    /// the partial copy is dropped and the legacy data rebuilt cleanly.
    #[tokio::test]
    async fn research_rebuild_discards_partial_new_over_legacy() -> anyhow::Result<()> {
        let (_dir, db) = research_repro_db("partial").await?;
        setup_legacy_research_tables(&db).await?;
        // Stranded EMPTY partial copies from the interrupted attempt.
        sqlx::query(
            "CREATE TABLE research_topics_new (id TEXT PRIMARY KEY NOT NULL, name TEXT NOT NULL DEFAULT '', description TEXT, keywords TEXT NOT NULL DEFAULT '[]', status TEXT NOT NULL DEFAULT 'active', created_at TEXT NOT NULL DEFAULT '', updated_at TEXT NOT NULL DEFAULT '')",
        )
        .execute(&db)
        .await?;
        sqlx::query(
            "CREATE TABLE research_sources_new (id TEXT PRIMARY KEY NOT NULL, topic_id TEXT NOT NULL DEFAULT '', source_type TEXT NOT NULL DEFAULT '', source_id TEXT, title TEXT, authors TEXT, url TEXT, doi TEXT, status TEXT NOT NULL DEFAULT 'discovered', metadata TEXT NOT NULL DEFAULT '{}', relevance_score INTEGER, relevance_reason TEXT, discovered_at TEXT NOT NULL DEFAULT '', processed_at TEXT)",
        )
        .execute(&db)
        .await?;

        super::migrate_research_crr_tables(&db).await?;

        let (topic,): (String,) =
            sqlx::query_as("SELECT name FROM research_topics WHERE id = 't1'")
                .fetch_one(&db)
                .await?;
        assert_eq!(topic, "AI safety");
        let (count,): (i64,) = sqlx::query_as("SELECT count(*) FROM research_sources")
            .fetch_one(&db)
            .await?;
        assert_eq!(count, 1);
        register_crr_tables(&db, &["research_topics", "research_sources"]).await?;

        sqlx::query("SELECT crsql_finalize()").execute(&db).await?;
        db.close().await;
        Ok(())
    }

    /// Rows written BEFORE crsql_as_crr are backfilled into crsql_changes on
    /// registration, so they reach peers through the normal full-history
    /// changeset (db_version 0 export). We rely on this when a table newly
    /// joins the CRR set (attachments 2026-08, research_* 2026-10-14,
    /// knowledge_* 2026-10-15): pre-existing rows sync without a snapshot.
    #[tokio::test]
    async fn pre_crr_rows_propagate_after_registration() -> anyhow::Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "siku-precrr-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        let db = connect_with_crsqlite(&dir.join("p.db")).await?;

        sqlx::query("CREATE TABLE probe_t (id TEXT PRIMARY KEY NOT NULL, v TEXT NOT NULL DEFAULT '')")
            .execute(&db)
            .await?;
        sqlx::query("INSERT INTO probe_t VALUES ('r1', 'before-registration')")
            .execute(&db)
            .await?;
        register_crr_tables(&db, &["probe_t"]).await?;

        let (in_changes,): (i64,) = sqlx::query_as(
            "SELECT count(*) FROM crsql_changes WHERE \"table\" = 'probe_t'",
        )
        .fetch_one(&db)
        .await?;
        assert_eq!(in_changes, 1, "crsql_as_crr must backfill pre-existing rows into crsql_changes");

        sqlx::query("SELECT crsql_finalize()").execute(&db).await?;
        db.close().await;
        Ok(())
    }

    /// Legacy knowledge tables (nullable PK + CHECK + FK) are rebuilt into
    /// CRR-compatible shapes, rows survive, and — because the rebuild drops
    /// and recreates knowledge_items — the FTS sync triggers are recreated
    /// and the external-content index remapped to the new rowids.
    #[tokio::test]
    async fn knowledge_rebuild_migrates_legacy_tables_and_repairs_fts() -> anyhow::Result<()> {
        let (_dir, db) = research_repro_db("knowledge").await?;

        // Legacy shapes.
        sqlx::query("CREATE TABLE knowledge_domains (id TEXT PRIMARY KEY, name TEXT NOT NULL, domain_type TEXT NOT NULL CHECK(domain_type IN ('research','learning','life','reading','notes')), icon TEXT, color TEXT DEFAULT '#3b82f6', sort_order INTEGER DEFAULT 0, created_at TEXT NOT NULL, updated_at TEXT NOT NULL)")
            .execute(&db)
            .await?;
        sqlx::query("CREATE TABLE knowledge_items (id TEXT PRIMARY KEY, domain_id TEXT NOT NULL REFERENCES knowledge_domains(id) ON DELETE CASCADE, title TEXT NOT NULL, content_type TEXT NOT NULL DEFAULT 'note', content TEXT, source_type TEXT, source_id TEXT, metadata TEXT NOT NULL DEFAULT '{}', tags TEXT NOT NULL DEFAULT '[]', created_at TEXT NOT NULL, updated_at TEXT NOT NULL)")
            .execute(&db)
            .await?;
        sqlx::query("INSERT INTO knowledge_domains VALUES ('dom-notes','个人笔记','notes','sticky-note','#95a5a6',4,'2026-01-01','2026-01-01')")
            .execute(&db)
            .await?;
        sqlx::query("INSERT INTO knowledge_items (id, domain_id, title, content, created_at, updated_at) VALUES ('k1','dom-notes','私域知识','legacy-body-xyz','2026-01-01','2026-01-01')")
            .execute(&db)
            .await?;

        // The FTS index + one sync trigger, as schema_init creates them.
        sqlx::query("CREATE VIRTUAL TABLE knowledge_items_fts USING fts5(title, content, content='knowledge_items', content_rowid='rowid')")
            .execute(&db)
            .await?;
        sqlx::query("CREATE TRIGGER knowledge_items_fts_ai AFTER INSERT ON knowledge_items BEGIN INSERT INTO knowledge_items_fts(rowid, title, content) VALUES (new.rowid, new.title, new.content); END")
            .execute(&db)
            .await?;
        sqlx::query("INSERT INTO knowledge_items_fts(knowledge_items_fts) VALUES('rebuild')")
            .execute(&db)
            .await?;

        super::migrate_knowledge_crr_tables(&db).await?;

        // Data survives; DDL is CRR-compliant.
        let (title,): (String,) =
            sqlx::query_as("SELECT title FROM knowledge_items WHERE id = 'k1'")
                .fetch_one(&db)
                .await?;
        assert_eq!(title, "私域知识", "knowledge rows must survive the rebuild");
        let items_ddl: (String,) = sqlx::query_as(
            "SELECT sql FROM sqlite_master WHERE type='table' AND name='knowledge_items'",
        )
        .fetch_one(&db)
        .await?;
        assert!(!items_ddl.0.contains("REFERENCES"), "FK must be gone");
        let domains_ddl: (String,) = sqlx::query_as(
            "SELECT sql FROM sqlite_master WHERE type='table' AND name='knowledge_domains'",
        )
        .fetch_one(&db)
        .await?;
        assert!(domains_ddl.0.contains("PRIMARY KEY NOT NULL"));

        // The FTS trigger was recreated: a post-migration insert is indexed…
        sqlx::query("INSERT INTO knowledge_items (id, domain_id, title, content, created_at, updated_at) VALUES ('k2','dom-notes','新条目','fresh-abc','2026-01-02','2026-01-02')")
            .execute(&db)
            .await?;
        let (hit,): (i64,) = sqlx::query_as(
            "SELECT count(*) FROM knowledge_items_fts WHERE knowledge_items_fts MATCH 'abc'",
        )
        .fetch_one(&db)
        .await?;
        assert_eq!(hit, 1, "FTS trigger must be recreated after the rebuild");
        // …and the index was rebuilt: the migrated row maps its NEW rowid.
        let (fts_rowid,): (i64,) = sqlx::query_as(
            "SELECT rowid FROM knowledge_items_fts WHERE knowledge_items_fts MATCH 'body'",
        )
        .fetch_one(&db)
        .await?;
        let (real_rowid,): (i64,) =
            sqlx::query_as("SELECT rowid FROM knowledge_items WHERE id = 'k1'")
                .fetch_one(&db)
                .await?;
        assert_eq!(fts_rowid, real_rowid, "FTS must map the post-rebuild rowid");

        // Rebuilt tables register as CRRs (legacy shapes were rejected).
        register_crr_tables(&db, &["knowledge_domains", "knowledge_items"]).await?;

        // Idempotent: a second run is a no-op and keeps the data.
        super::migrate_knowledge_crr_tables(&db).await?;
        let (count,): (i64,) = sqlx::query_as("SELECT count(*) FROM knowledge_items")
            .fetch_one(&db)
            .await?;
        assert_eq!(count, 2);

        sqlx::query("SELECT crsql_finalize()").execute(&db).await?;
        db.close().await;
        Ok(())
    }

    /// Legacy (pre-CRR) AI-feature tables carry bare NOT NULL columns without
    /// defaults; crsql_as_crr rejects them at startup (the 1.4.2 launch
    /// crash). The rebuild must preserve rows, add defaults, and leave every
    /// table registrable.
    #[tokio::test]
    async fn ai_feature_tables_rebuilt_for_crr() -> anyhow::Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "siku-ai-crr-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir)?;
        let db = tests::connect_with_crsqlite(&dir.join("t.db")).await?;

        // Legacy shapes (as shipped before the CRR registration).
        sqlx::raw_sql(
            "CREATE TABLE ai_table_cells (
                paper_id TEXT NOT NULL, column_key TEXT NOT NULL,
                value TEXT NOT NULL DEFAULT '', status TEXT NOT NULL DEFAULT 'done',
                edited INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL, updated_at TEXT NOT NULL,
                PRIMARY KEY (paper_id, column_key));
             INSERT INTO ai_table_cells VALUES ('p1','方法','访谈','done',0,'t','t');
             CREATE TABLE review_runs (
                id TEXT PRIMARY KEY NOT NULL,
                status TEXT NOT NULL DEFAULT 'created', stage TEXT NOT NULL DEFAULT 'read',
                question TEXT NOT NULL DEFAULT '', scope TEXT NOT NULL DEFAULT '',
                language TEXT NOT NULL DEFAULT '中文', target_words INTEGER NOT NULL DEFAULT 4000,
                provider_id TEXT, paper_ids_json TEXT NOT NULL DEFAULT '[]',
                synthesis_json TEXT, outline_json TEXT NOT NULL DEFAULT '[]',
                evidence_registry_json TEXT NOT NULL DEFAULT '[]', final_raw_markdown TEXT,
                audit_json TEXT, warnings_json TEXT NOT NULL DEFAULT '[]',
                note_id TEXT, error TEXT, cancelled INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL, updated_at TEXT NOT NULL);
             INSERT INTO review_runs (id, created_at, updated_at) VALUES ('r1','t','t');
             CREATE TABLE ai_classify_vocab (
                id TEXT PRIMARY KEY NOT NULL, dimension TEXT NOT NULL,
                target TEXT NOT NULL, path TEXT NOT NULL,
                status TEXT NOT NULL DEFAULT 'staged', source TEXT NOT NULL DEFAULT 'ai',
                created_at TEXT NOT NULL, updated_at TEXT NOT NULL,
                UNIQUE (dimension, target, path));
             INSERT INTO ai_classify_vocab VALUES ('v1','主题','collection','AI','staged','ai','t','t');
             -- Compliant empty table so the spec's index recreation has a target.
             CREATE TABLE review_paper_cards (
                run_id TEXT NOT NULL, paper_id TEXT NOT NULL,
                paper_index INTEGER NOT NULL DEFAULT 0,
                title TEXT NOT NULL DEFAULT '', authors TEXT NOT NULL DEFAULT '[]',
                year INTEGER, journal TEXT, doi TEXT, url TEXT,
                abstract_text TEXT NOT NULL DEFAULT '', source_chunks_json TEXT NOT NULL DEFAULT '[]',
                source_kind TEXT NOT NULL DEFAULT 'unusable', status TEXT NOT NULL DEFAULT 'pending',
                chunk_count INTEGER NOT NULL DEFAULT 0, abstract_chars INTEGER NOT NULL DEFAULT 0,
                card_json TEXT, cache_key TEXT NOT NULL DEFAULT '', index_fingerprint TEXT NOT NULL DEFAULT '',
                error TEXT, created_at TEXT NOT NULL DEFAULT '', updated_at TEXT NOT NULL DEFAULT '',
                PRIMARY KEY (run_id, paper_id));",
        )
        .execute(&db)
        .await?;

        super::migrate_ai_feature_crr_tables(&db).await?;

        // Rows survive the rebuild.
        let cell: (String,) = sqlx::query_as("SELECT value FROM ai_table_cells WHERE paper_id = 'p1'")
            .fetch_one(&db)
            .await?;
        assert_eq!(cell.0, "访谈");
        let run: (String,) = sqlx::query_as("SELECT id FROM review_runs")
            .fetch_one(&db)
            .await?;
        assert_eq!(run.0, "r1");
        let vocab: (String,) = sqlx::query_as("SELECT path FROM ai_classify_vocab")
            .fetch_one(&db)
            .await?;
        assert_eq!(vocab.0, "AI");
        // UNIQUE is gone (CRDT merges cannot enforce it).
        let mut conn = db.acquire().await?;
        let ddl = super::table_definition_sql(&mut *conn, "ai_classify_vocab").await?;
        drop(conn);
        assert!(!ddl.contains("UNIQUE"), "vocab UNIQUE must be dropped: {ddl}");

        // The actual startup assertion: rebuilt tables register as CRR.
        super::register_crr_tables(&db, &["ai_table_cells", "review_runs", "ai_classify_vocab"])
            .await?;

        // Idempotent: a second migrate + register cycle is a no-op.
        super::migrate_ai_feature_crr_tables(&db).await?;

        sqlx::query("SELECT crsql_finalize()").execute(&db).await?;
        db.close().await;
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}
