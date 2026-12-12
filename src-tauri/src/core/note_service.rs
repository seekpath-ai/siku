use sqlx::SqlitePool;
use tracing::instrument;

use crate::core::models::Note;
use crate::core::time;

/// Create a note
#[instrument(skip(db))]
/// Validate a target parent for creating/moving a note.
///
/// `require_folder` distinguishes the generic service (existing code allows
/// descendants under notes, and the lock tests rely on that) from the agent
/// tools, where `parent_id` is documented as a folder. The check also
/// prevents cross-vault parents, locked parents, and moving a folder into
/// itself or one of its descendants.
pub async fn validate_note_parent(
    db: &SqlitePool,
    vault_id: &str,
    moving_note_id: Option<&str>,
    parent_id: Option<&str>,
    require_folder: bool,
    require_unlocked: bool,
) -> Result<(), String> {
    let Some(parent_id) = parent_id.filter(|p| !p.trim().is_empty()) else {
        return Ok(());
    };

    let parent: Option<(String, i32)> = sqlx::query_as(
        "SELECT vault_id, is_folder FROM notes WHERE id = ?",
    )
    .bind(parent_id)
    .fetch_optional(db)
    .await
    .map_err(|e| format!("db: {e}"))?;
    let Some((parent_vault, is_folder)) = parent else {
        return Err(format!("目标文件夹不存在: {parent_id}"));
    };
    if parent_vault != vault_id {
        return Err("目标文件夹不属于当前知识库".to_string());
    }
    if require_folder && is_folder != 1 {
        return Err("目标不是文件夹".to_string());
    }
    if let Some(note_id) = moving_note_id {
        if note_id == parent_id {
            return Err("不能把笔记/文件夹移动到自身".to_string());
        }
        // Walk the moving note's subtree. If the target is in it, the move
        // would create a parent cycle.
        let in_subtree: Option<(i32,)> = sqlx::query_as(
            "WITH RECURSIVE subtree(id) AS (
                 SELECT id FROM notes WHERE id = ?
                 UNION
                 SELECT n.id FROM notes n JOIN subtree s ON n.parent_id = s.id
             )
             SELECT 1 FROM subtree WHERE id = ? LIMIT 1",
        )
        .bind(note_id)
        .bind(parent_id)
        .fetch_optional(db)
        .await
        .map_err(|e| format!("db: {e}"))?;
        if in_subtree.is_some() {
            return Err("不能把文件夹移动到自己的子目录".to_string());
        }
    }
    if require_unlocked && is_note_effectively_locked(db, parent_id).await? {
        return Err("目标文件夹已锁定，无法写入".to_string());
    }
    Ok(())
}

pub async fn create_note(
    db: &SqlitePool,
    title: &str,
    content: &str,
    paper_id: Option<&str>,
    parent_id: Option<&str>,
    vault_id: &str,
    is_folder: bool,
) -> Result<Note, String> {
    let parent_id = parent_id.filter(|p| !p.trim().is_empty());
    validate_note_parent(db, vault_id, None, parent_id, false, false).await?;
    let id = uuid::Uuid::new_v4().to_string();
    let now = time::now_iso();
    let content_plain = strip_markdown(content);
    let tags = parse_tags(content);

    sqlx::query(
        "INSERT INTO notes (id, vault_id, paper_id, title, content, content_plain, tags, aliases, is_folder, parent_id, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, '[]', ?, ?, ?, ?)"
    ).bind(&id).bind(vault_id).bind(paper_id).bind(title).bind(content).bind(&content_plain)
     .bind(&tags).bind(is_folder).bind(parent_id).bind(&now).bind(&now)
     .execute(db).await.map_err(|e| format!("db: {e}"))?;

    // Parse and create wiki links
    let links = parse_wiki_links(content);
    update_note_links(db, &id, &links).await?;

    get_note(db, &id).await
}

/// Get a note by ID
pub async fn get_note(db: &SqlitePool, id: &str) -> Result<Note, String> {
    sqlx::query_as::<_, Note>("SELECT * FROM notes WHERE id = ?")
        .bind(id).fetch_optional(db).await
        .map_err(|e| format!("db: {e}"))?
        .ok_or_else(|| format!("note not found: {id}"))
}

/// Duplicate a note: same content under the same parent, titled "标题 副本".
/// Only the note itself is copied (no subtree); folders and the system
/// library root are not duplicable. The copy is not favorited and its wiki
/// links are re-parsed by create_note.
pub async fn duplicate_note(db: &SqlitePool, id: &str) -> Result<Note, String> {
    let src = get_note(db, id).await?;
    if src.is_folder == 1 {
        return Err("文件夹不支持创建副本".to_string());
    }
    if src.is_system == 1 {
        return Err("系统目录不支持创建副本".to_string());
    }
    let copy = create_note(
        db,
        &format!("{} 副本", src.title),
        &src.content,
        src.paper_id.as_deref(),
        src.parent_id.as_deref(),
        &src.vault_id,
        false,
    )
    .await?;
    // The copy inherits the privacy lock of its source.
    if src.is_locked == 1 {
        sqlx::query("UPDATE notes SET is_locked = 1 WHERE id = ?")
            .bind(&copy.id)
            .execute(db)
            .await
            .map_err(|e| format!("db: {e}"))?;
        return get_note(db, &copy.id).await;
    }
    Ok(copy)
}

/// Update a note. When `touch` is `Some(false)` the `updated_at` timestamp is
/// left untouched so the note keeps its current position in the tree.
#[instrument(skip(db))]
pub async fn update_note(
    db: &SqlitePool,
    id: &str,
    title: Option<&str>,
    content: Option<&str>,
    paper_id: Option<&str>,
    aliases: Option<&str>,
    is_favorite: Option<i32>,
    touch: Option<bool>,
) -> Result<Note, String> {
    let touch = touch.unwrap_or(true);
    let now = time::now_iso();

    // System folders (e.g. the "我的图书馆" library root) cannot be renamed.
    if let Some(t) = title {
        let sys: Option<(i32,)> = sqlx::query_as("SELECT is_system FROM notes WHERE id = ?")
            .bind(id)
            .fetch_optional(db)
            .await
            .map_err(|e| format!("db: {e}"))?;
        if let Some((1,)) = sys {
            return Err("不能重命名系统目录「我的图书馆」".to_string());
        }
        if touch {
            sqlx::query("UPDATE notes SET title = ?, updated_at = ? WHERE id = ?")
                .bind(t).bind(&now).bind(id).execute(db).await.map_err(|e| format!("db: {e}"))?;
        } else {
            sqlx::query("UPDATE notes SET title = ? WHERE id = ?")
                .bind(t).bind(id).execute(db).await.map_err(|e| format!("db: {e}"))?;
        }
    }
    if let Some(c) = content {
        let plain = strip_markdown(c);
        let tags = parse_tags(c);
        if touch {
            sqlx::query("UPDATE notes SET content = ?, content_plain = ?, tags = ?, updated_at = ? WHERE id = ?")
                .bind(c).bind(&plain).bind(&tags).bind(&now).bind(id).execute(db).await.map_err(|e| format!("db: {e}"))?;
        } else {
            sqlx::query("UPDATE notes SET content = ?, content_plain = ?, tags = ? WHERE id = ?")
                .bind(c).bind(&plain).bind(&tags).bind(id).execute(db).await.map_err(|e| format!("db: {e}"))?;
        }

        let links = parse_wiki_links(c);
        update_note_links(db, id, &links).await?;
    }
    if let Some(pid) = paper_id {
        if touch {
            sqlx::query("UPDATE notes SET paper_id = ?, updated_at = ? WHERE id = ?")
                .bind(pid).bind(&now).bind(id).execute(db).await.map_err(|e| format!("db: {e}"))?;
        } else {
            sqlx::query("UPDATE notes SET paper_id = ? WHERE id = ?")
                .bind(pid).bind(id).execute(db).await.map_err(|e| format!("db: {e}"))?;
        }
    }
    if let Some(a) = aliases {
        if touch {
            sqlx::query("UPDATE notes SET aliases = ?, updated_at = ? WHERE id = ?")
                .bind(a).bind(&now).bind(id).execute(db).await.map_err(|e| format!("db: {e}"))?;
        } else {
            sqlx::query("UPDATE notes SET aliases = ? WHERE id = ?")
                .bind(a).bind(id).execute(db).await.map_err(|e| format!("db: {e}"))?;
        }
    }
    if let Some(f) = is_favorite {
        if touch {
            sqlx::query("UPDATE notes SET is_favorite = ?, updated_at = ? WHERE id = ?")
                .bind(f).bind(&now).bind(id).execute(db).await.map_err(|e| format!("db: {e}"))?;
        } else {
            sqlx::query("UPDATE notes SET is_favorite = ? WHERE id = ?")
                .bind(f).bind(id).execute(db).await.map_err(|e| format!("db: {e}"))?;
        }
    }

    get_note(db, id).await
}

/// Delete a note together with its whole subtree. When the target is a folder,
/// all descendant notes and subfolders are deleted too (file-manager/Obsidian
/// semantics) instead of being re-parented to the root.
pub async fn delete_note(db: &SqlitePool, id: &str) -> Result<(), String> {
    // System folders (e.g. the "我的图书馆" library root) are protected.
    let sys: Option<(i32,)> = sqlx::query_as("SELECT is_system FROM notes WHERE id = ?")
        .bind(id)
        .fetch_optional(db)
        .await
        .map_err(|e| format!("db: {e}"))?;
    if let Some((1,)) = sys {
        return Err("不能删除系统目录「我的图书馆」".to_string());
    }

    // Collect the note itself plus every descendant (child notes/folders).
    let ids: Vec<(String,)> = sqlx::query_as(
        "WITH RECURSIVE subtree(id) AS (
             SELECT ?1
             UNION
             SELECT n.id FROM notes n JOIN subtree s ON n.parent_id = s.id
         )
         SELECT id FROM subtree",
    )
    .bind(id)
    .fetch_all(db)
    .await
    .map_err(|e| format!("db: {e}"))?;

    // No ON DELETE CASCADE anymore (CRR tables may not have checked FKs) —
    // remove links, version history and managed files explicitly so the
    // deletions propagate via CRDT.
    for (nid,) in &ids {
        sqlx::query("DELETE FROM note_links WHERE source_id = ? OR target_id = ?")
            .bind(nid).bind(nid).execute(db).await.map_err(|e| format!("db: {e}"))?;
        sqlx::query("DELETE FROM note_versions WHERE note_id = ?")
            .bind(nid).execute(db).await.map_err(|e| format!("db: {e}"))?;
        // Older/minimal test databases may predate note_recovery; cleanup is
        // best-effort and must not fail the whole deletion.
        let _ = sqlx::query("DELETE FROM note_recovery WHERE note_id = ?")
            .bind(nid).execute(db).await;
        sqlx::query("DELETE FROM files WHERE parent_id = ?")
            .bind(nid).execute(db).await.map_err(|e| format!("db: {e}"))?;
        sqlx::query("DELETE FROM notes WHERE id = ?")
            .bind(nid).execute(db).await.map_err(|e| format!("db: {e}"))?;
    }
    Ok(())
}

/// Ids of all notes under the privacy lock in a vault: every `is_locked = 1`
/// row plus its whole descendant subtree (locking a folder locks its
/// contents). Cycles in parent_id cannot loop forever — UNION is distinct.
pub async fn effective_locked_ids(db: &SqlitePool, vault_id: &str) -> Result<Vec<String>, String> {
    let rows: Vec<(String,)> = sqlx::query_as(
        "WITH RECURSIVE locked_tree(id) AS (
             SELECT id FROM notes WHERE is_locked = 1 AND vault_id = ?
             UNION
             SELECT n.id FROM notes n JOIN locked_tree t ON n.parent_id = t.id
         )
         SELECT id FROM locked_tree",
    )
    .bind(vault_id)
    .fetch_all(db)
    .await
    .map_err(|e| format!("db: {e}"))?;
    Ok(rows.into_iter().map(|(id,)| id).collect())
}

/// Whether a note is behind the privacy lock: itself or any ancestor has
/// `is_locked = 1`.
pub async fn is_note_effectively_locked(db: &SqlitePool, id: &str) -> Result<bool, String> {
    let found: Option<(String,)> = sqlx::query_as(
        "WITH RECURSIVE ancestors(id, parent_id, is_locked) AS (
             SELECT id, parent_id, is_locked FROM notes WHERE id = ?
             UNION
             SELECT p.id, p.parent_id, p.is_locked FROM notes p JOIN ancestors a ON p.id = a.parent_id
         )
         SELECT id FROM ancestors WHERE is_locked = 1 LIMIT 1",
    )
    .bind(id)
    .fetch_optional(db)
    .await
    .map_err(|e| format!("db: {e}"))?;
    Ok(found.is_some())
}

/// Set the privacy-lock flag on a note or folder. System folders cannot be
/// locked. `updated_at` is deliberately untouched so locking never reorders
/// the note tree (which sorts by updated_at).
pub async fn set_note_locked(db: &SqlitePool, id: &str, locked: bool) -> Result<Note, String> {
    let sys: Option<(i32,)> = sqlx::query_as("SELECT is_system FROM notes WHERE id = ?")
        .bind(id)
        .fetch_optional(db)
        .await
        .map_err(|e| format!("db: {e}"))?;
    if let Some((1,)) = sys {
        return Err("系统目录不支持锁定".to_string());
    }
    sqlx::query("UPDATE notes SET is_locked = ? WHERE id = ?")
        .bind(locked as i32)
        .bind(id)
        .execute(db)
        .await
        .map_err(|e| format!("db: {e}"))?;
    get_note(db, id).await
}

/// Ids that must be hidden from search/list/backlink results: the subtrees of
/// every locked (`is_locked = 1`) node the caller has NOT unlocked this
/// session. Unlocking a folder releases its whole subtree — descendants that
/// are themselves locked stay hidden behind their own lock (their root is not
/// in `unlocked_ids`). Unlocking an individual note releases exactly itself.
async fn excluded_locked_ids(
    db: &SqlitePool,
    vault_id: &str,
    unlocked_ids: &[String],
) -> Result<Vec<String>, String> {
    let roots: Vec<String> = sqlx::query_as::<_, (String,)>(
        "SELECT id FROM notes WHERE is_locked = 1 AND vault_id = ?",
    )
    .bind(vault_id)
    .fetch_all(db)
    .await
    .map_err(|e| format!("db: {e}"))?
    .into_iter()
    .map(|(id,)| id)
    .filter(|id| !unlocked_ids.iter().any(|u| u == id))
    .collect();
    if roots.is_empty() {
        return Ok(Vec::new());
    }
    let placeholders = vec!["?"; roots.len()].join(", ");
    let sql = format!(
        "WITH RECURSIVE locked_tree(id) AS (
             SELECT id FROM notes WHERE id IN ({placeholders})
             UNION
             SELECT n.id FROM notes n JOIN locked_tree t ON n.parent_id = t.id
         )
         SELECT id FROM locked_tree"
    );
    let mut q = sqlx::query_as::<_, (String,)>(&sql);
    for r in &roots {
        q = q.bind(r);
    }
    let rows = q.fetch_all(db).await.map_err(|e| format!("db: {e}"))?;
    Ok(rows.into_iter().map(|(id,)| id).collect())
}

/// `AND <qualifier>.id NOT IN (?, ?, ...)` for the given excluded ids, or an
/// empty string when there is nothing to exclude.
pub(crate) fn not_in_clause(qualifier: &str, excluded: &[String]) -> String {
    if excluded.is_empty() {
        return String::new();
    }
    let placeholders = vec!["?"; excluded.len()].join(", ");
    format!(" AND {qualifier}.id NOT IN ({placeholders})")
}

/// List all notes regardless of parent, ordered by updated_at DESC
#[instrument(skip(db))]
pub async fn list_all_notes(db: &SqlitePool, vault_id: &str) -> Result<Vec<Note>, String> {
    sqlx::query_as::<_, Note>("SELECT * FROM notes WHERE vault_id = ? ORDER BY updated_at DESC")
        .bind(vault_id)
        .fetch_all(db)
        .await
        .map_err(|e| format!("db: {e}"))
}

/// Move a note: update parent_id and/or sort_order.
/// `parent_id = None` clears the parent (moves the note to the root level).
#[instrument(skip(db))]
pub async fn move_note(
    db: &SqlitePool,
    id: &str,
    parent_id: Option<&str>,
    sort_order: Option<i32>,
) -> Result<Note, String> {
    let now = time::now_iso();
    let parent_id = parent_id.filter(|p| !p.trim().is_empty());
    let note = get_note(db, id).await?;
    validate_note_parent(db, &note.vault_id, Some(id), parent_id, false, false).await?;

    // System folders cannot be moved (they stay at the tree root).
    if parent_id.is_some() && note.is_system == 1 {
        return Err("不能移动系统目录「我的图书馆」".to_string());
    }

    // Always apply parent_id (None binds SQL NULL → move to root).
    sqlx::query("UPDATE notes SET parent_id = ?, updated_at = ? WHERE id = ?")
        .bind(parent_id)
        .bind(&now)
        .bind(id)
        .execute(db)
        .await
        .map_err(|e| format!("db: {e}"))?;
    if let Some(so) = sort_order {
        sqlx::query("UPDATE notes SET sort_order = ?, updated_at = ? WHERE id = ?")
            .bind(so)
            .bind(&now)
            .bind(id)
            .execute(db)
            .await
            .map_err(|e| format!("db: {e}"))?;
    }

    get_note(db, id).await
}

/// List notes, optionally filtered by paper
pub async fn list_notes(
    db: &SqlitePool,
    paper_id: Option<&str>,
    search: Option<&str>,
    parent_id: Option<&str>,
    unlocked_ids: &[String],
) -> Result<Vec<Note>, String> {
    let mut sql = String::from("SELECT * FROM notes WHERE 1=1");
    let mut params: Vec<String> = Vec::new();

    if let Some(pid) = paper_id {
        sql.push_str(" AND paper_id = ?");
        params.push(pid.to_string());
    }
    if let Some(s) = search {
        sql.push_str(" AND (title LIKE ? OR content_plain LIKE ?)");
        let p = format!("%{}%", s);
        params.push(p.clone()); params.push(p);
        // Text search never surfaces locked notes unless the caller unlocked
        // them this session.
        let vault_id = crate::core::vault_service::get_current_vault_id(db).await?;
        let excluded = excluded_locked_ids(db, &vault_id, unlocked_ids).await?;
        sql.push_str(&not_in_clause("notes", &excluded));
        params.extend(excluded);
    }
    if let Some(pid) = parent_id {
        sql.push_str(" AND parent_id = ?");
        params.push(pid.to_string());
    } else if paper_id.is_none() {
        // No parent scope and no paper scope → root-level only (notes pane).
        // When filtering by paper, include notes at any depth (e.g. notes
        // created under the paper's collection folder tree).
        sql.push_str(" AND parent_id IS NULL");
    }

    sql.push_str(" ORDER BY updated_at DESC LIMIT 50");

    let mut q = sqlx::query_as::<_, Note>(&sql);
    for p in &params { q = q.bind(p); }

    q.fetch_all(db).await.map_err(|e| format!("db: {e}"))
}

/// Full-text search across all notes (FTS5 with LIKE fallback).
/// Returns ranked results with a snippet of the matched content.
/// Locked notes (and descendants of locked folders) are excluded unless their
/// id is in `unlocked_ids`.
#[instrument(skip(db))]
pub async fn search_notes(
    db: &SqlitePool,
    query: &str,
    limit: i64,
    vault_id: &str,
    unlocked_ids: &[String],
) -> Result<Vec<serde_json::Value>, String> {
    if query.trim().is_empty() {
        return Ok(Vec::new());
    }
    let match_expr = crate::core::fts::prefix_match_expr(query, " ");

    let excluded = excluded_locked_ids(db, vault_id, unlocked_ids).await?;

    let fts_sql = format!(
        "SELECT n.id, n.title, n.content, n.updated_at FROM notes_fts f JOIN notes n ON n.rowid = f.rowid \
         WHERE notes_fts MATCH ? AND n.vault_id = ?{} ORDER BY bm25(notes_fts) LIMIT ?",
        not_in_clause("n", &excluded)
    );
    let mut fts_q = sqlx::query_as::<_, (String, String, String, String)>(&fts_sql)
        .bind(&match_expr)
        .bind(vault_id);
    for id in &excluded {
        fts_q = fts_q.bind(id);
    }
    let rows: Vec<(String, String, String, String)> = match fts_q
        .bind(limit)
        .fetch_all(db)
        .await
    {
        Ok(rows) => rows,
        Err(_) => {
            let pattern = format!("%{}%", query);
            let like_sql = format!(
                "SELECT id, title, content, updated_at FROM notes \
                 WHERE vault_id = ? AND (title LIKE ? OR content_plain LIKE ?){} ORDER BY updated_at DESC LIMIT ?",
                not_in_clause("notes", &excluded)
            );
            let mut like_q = sqlx::query_as::<_, (String, String, String, String)>(&like_sql)
                .bind(vault_id)
                .bind(&pattern)
                .bind(&pattern);
            for id in &excluded {
                like_q = like_q.bind(id);
            }
            like_q
                .bind(limit)
                .fetch_all(db)
                .await
                .map_err(|e| format!("db: {e}"))?
        }
    };

    Ok(rows
        .into_iter()
        .map(|(id, title, content, updated_at)| {
            let snippet = make_snippet(&content, query, 160);
            serde_json::json!({ "id": id, "title": title, "snippet": snippet, "updated_at": updated_at })
        })
        .collect())
}

/// Round a byte offset down to the nearest char boundary (CJK-safe).
fn floor_char_boundary(s: &str, mut idx: usize) -> usize {
    idx = idx.min(s.len());
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

/// Build a short snippet around the first query match in content.
fn make_snippet(content: &str, query: &str, max_len: usize) -> String {
    let plain = strip_markdown(content);
    let lower = plain.to_lowercase();
    let q = query.to_lowercase();
    let pos = lower.find(&q).unwrap_or(0);
    let start = floor_char_boundary(&plain, pos.saturating_sub(40));
    // Ensure the snippet always covers the matched keyword.
    let end = floor_char_boundary(&plain, (start + max_len).max(pos + q.len()).min(plain.len()));
    let mut snippet = plain[start..end].to_string();
    if start > 0 {
        snippet.insert_str(0, "…");
    }
    if end < plain.len() {
        snippet.push('…');
    }
    snippet
}

/// Get backlinks (notes that link to this note) — restricted to the same vault.
/// Locked source notes are hidden unless their id is in `unlocked_ids`.
pub async fn get_backlinks(db: &SqlitePool, note_id: &str, vault_id: &str, unlocked_ids: &[String]) -> Result<Vec<(Note, String)>, String> {
    let rows = sqlx::query_as::<_, (String, String)>(
        "SELECT nl.source_id, nl.context FROM note_links nl \
         JOIN notes src ON src.id = nl.source_id \
         WHERE nl.target_id = ? AND src.vault_id = ?"
    ).bind(note_id).bind(vault_id).fetch_all(db).await.map_err(|e| format!("db: {e}"))?;

    let excluded = excluded_locked_ids(db, vault_id, unlocked_ids).await?;

    let mut results = Vec::new();
    for (source_id, context) in rows {
        if excluded.iter().any(|e| e == &source_id) {
            continue;
        }
        if let Ok(note) = get_note(db, &source_id).await {
            results.push((note, context));
        }
    }
    Ok(results)
}

/// Parse [[wiki-links]] from Markdown content. Byte-based scan so indices
/// always land on char boundaries (safe for CJK content).
fn parse_wiki_links(content: &str) -> Vec<String> {
    let bytes = content.as_bytes();
    let mut links = Vec::new();
    let mut i = 0;
    while i + 3 <= bytes.len() {
        if bytes[i] == b'[' && bytes[i + 1] == b'[' {
            let start = i + 2;
            let mut j = start;
            let mut found = false;
            while j + 1 < bytes.len() {
                if bytes[j] == b']' && bytes[j + 1] == b']' {
                    found = true;
                    break;
                }
                j += 1;
            }
            if found {
                let link = content[start..j].trim().to_string();
                if !link.is_empty() && !links.contains(&link) {
                    links.push(link);
                }
                i = j + 2;
                continue;
            }
        }
        i += 1;
    }
    links
}

/// Update note_links for a note
async fn update_note_links(db: &SqlitePool, source_id: &str, targets: &[String]) -> Result<(), String> {
    // Remove old links
    sqlx::query("DELETE FROM note_links WHERE source_id = ?")
        .bind(source_id).execute(db).await.map_err(|e| format!("db: {e}"))?;

    // Resolve targets by title within the source note's own vault only:
    // titles are not unique across vaults, and a cross-vault match would
    // silently link to the wrong note. Within a vault, prefer the most
    // recently updated note on duplicate titles so the result is stable.
    let vault_id: Option<String> =
        sqlx::query_scalar("SELECT vault_id FROM notes WHERE id = ?")
            .bind(source_id).fetch_optional(db).await.map_err(|e| format!("db: {e}"))?;

    // Find target note IDs by title
    for target in targets {
        let target_note: Option<(String,)> = match &vault_id {
            Some(v) => sqlx::query_as(
                "SELECT id FROM notes WHERE title = ? AND vault_id = ? ORDER BY updated_at DESC LIMIT 1"
            ).bind(target).bind(v).fetch_optional(db).await.map_err(|e| format!("db: {e}"))?,
            None => sqlx::query_as(
                "SELECT id FROM notes WHERE title = ? ORDER BY updated_at DESC LIMIT 1"
            ).bind(target).fetch_optional(db).await.map_err(|e| format!("db: {e}"))?,
        };

        let now = time::now_iso();
        if let Some((target_id,)) = target_note {
            sqlx::query(
                "INSERT OR IGNORE INTO note_links (source_id, target_id, context, created_at) VALUES (?, ?, ?, ?)"
            ).bind(source_id).bind(&target_id).bind(target).bind(&now)
             .execute(db).await.map_err(|e| format!("db: {e}"))?;
        }
    }
    Ok(())
}

/// Strip Markdown syntax to plain text
fn strip_markdown(content: &str) -> String {
    // Simple: just remove common markdown characters
    content
        .replace("**", "").replace("__", "").replace('*', "").replace('_', "")
        .replace("`", "").replace('#', "").replace("> ", "")
        .replace("[", "").replace("]", "").replace("(", "").replace(")", "")
}

/// CJK punctuation that (like ASCII punctuation) both terminates a tag token
/// and serves as a left boundary — `#阅读；#写作` must collect both tags.
fn is_cjk_punct(c: char) -> bool {
    matches!(
        c,
        '，' | '。' | '；' | '：' | '、' | '（' | '）' | '！' | '？' | '【' | '】' | '《' | '》'
            | '“' | '”' | '‘' | '’' | '…' | '—'
    )
}

/// A `#` starts a tag only at a word boundary: start-of-line, or after
/// whitespace / punctuation (Twitter-style; Obsidian is stricter and requires
/// whitespace, but CJK text commonly runs `#标签。` without spaces). `#` itself
/// is excluded so the `##` heading marker never starts a tag.
fn is_tag_boundary(c: char) -> bool {
    c.is_whitespace() || (c != '#' && (c.is_ascii_punctuation() || is_cjk_punct(c)))
}

/// Characters that end a tag token. Punctuation terminates instead of being
/// glued onto the token (`#tag。` collects `tag`), except `-`/`_`/`/` which
/// are legal inside tags (kebab and nested tags like `#tag-1`, `#a/b`).
fn is_tag_terminator(c: char) -> bool {
    c.is_whitespace()
        || c == '#'
        || (c.is_ascii_punctuation() && !matches!(c, '-' | '_' | '/'))
        || is_cjk_punct(c)
}

/// A `#token` only counts as a tag when it is unlikely to be something else:
/// - it must contain at least one non-digit character (`#123` is not a tag —
///   the Obsidian/Twitter rule);
/// - it must not look like a hex color literal (`#RGB`/`#RGBA`/`#RRGGBB`/
///   `#RRGGBBAA`), so color palettes in notes don't pollute the tag list.
fn is_plausible_tag(token: &str) -> bool {
    if !token.chars().any(|c| !c.is_ascii_digit()) {
        return false;
    }
    let is_hex_color =
        matches!(token.len(), 3 | 4 | 6 | 8) && token.bytes().all(|b| b.is_ascii_hexdigit());
    !is_hex_color
}

/// Parse `#tags` from content. A tag is a `#` at a word boundary (see
/// `is_tag_boundary`) followed by a plausible tag token (see
/// `is_plausible_tag`). Fenced code blocks are skipped so `#tag` inside code
/// is not collected.
fn parse_tags(content: &str) -> String {
    let mut tags: Vec<String> = Vec::new();
    let mut in_code = false;
    for line in content.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") {
            in_code = !in_code;
            continue;
        }
        if in_code {
            continue;
        }
        // Scan for `#tag` at word boundaries (char_indices so multi-byte
        // punctuation like `，` never splits a UTF-8 sequence).
        let chars: Vec<(usize, char)> = line.char_indices().collect();
        let mut k = 0;
        while k < chars.len() {
            if chars[k].1 != '#' {
                k += 1;
                continue;
            }
            let preceded_ok = chars[k].0 == 0 || is_tag_boundary(chars[k - 1].1);
            let mut m = k + 1;
            while m < chars.len() && !is_tag_terminator(chars[m].1) {
                m += 1;
            }
            let end = chars.get(m).map(|(b, _)| *b).unwrap_or(line.len());
            if preceded_ok && m > k + 1 {
                let tag = &line[chars[k].0 + 1..end];
                if is_plausible_tag(tag) && !tags.iter().any(|t| t == tag) {
                    tags.push(tag.to_string());
                }
            }
            k = m.max(k + 1);
        }
    }
    serde_json::to_string(&tags).unwrap_or_else(|_| "[]".to_string())
}

/// Reserved name for the system library folder (paper-mapped note tree root).
pub const SYSTEM_LIBRARY_NAME: &str = "我的图书馆";

/// Deterministic id for the system "我的图书馆" folder of a vault.
///
/// Every device must converge on the SAME row (the same pattern as
/// `DEFAULT_VAULT_ID`): with a random UUID each device creates its own folder
/// the first time it needs one — which usually happens BEFORE the synced
/// folder row arrives. Literature notes then hang off different parent ids,
/// and the folder shows up missing or empty on peers (notes with a dangling
/// `parent_id` are not rendered in the tree).
fn system_library_folder_id(vault_id: &str) -> String {
    use sha2::Digest as _;
    let mut hasher = sha2::Sha256::new();
    hasher.update(b"siku:system-library-folder:");
    hasher.update(vault_id.as_bytes());
    let digest = hasher.finalize();
    let hex_str = hex::encode(&digest[..16]); // 32 hex chars → uuid-like id
    format!(
        "{}-{}-{}-{}-{}",
        &hex_str[0..8],
        &hex_str[8..12],
        &hex_str[12..16],
        &hex_str[16..20],
        &hex_str[20..32]
    )
}

/// Find or create the system "我的图书馆" folder note for a vault.
///
/// Convergence rules (multi-device):
/// - A legacy system folder with a random id is RENAMED onto the deterministic
///   id (children and vault files are reparented, the old row is deleted), so
///   every device ends up with exactly one system folder and all literature
///   notes attach to it — even when the folder row itself never arrives via
///   sync (pre-CRR rows or a pruned mailbox archive).
/// - When no system folder exists, it is created with the deterministic id.
pub async fn ensure_system_library_folder(db: &SqlitePool, vault_id: &str) -> Result<String, String> {
    let deterministic = system_library_folder_id(vault_id);
    // Legacy random-id folders only — the deterministic row is excluded so it
    // is never treated as legacy. Multiple devices may each have created their
    // own random-id folder before sync converged them, so ALL legacy rows must
    // be converged (a bare `LIMIT 1` left the rest around forever: a later run
    // could hit the deterministic row first and early-return).
    let legacy: Vec<(String,)> = sqlx::query_as(
        "SELECT id FROM notes WHERE vault_id = ? AND is_system = 1 AND is_folder = 1 AND id != ?",
    )
    .bind(vault_id)
    .bind(&deterministic)
    .fetch_all(db)
    .await
    .map_err(|e| format!("db: {e}"))?;
    if legacy.is_empty() {
        let det: Option<(String,)> =
            sqlx::query_as("SELECT id FROM notes WHERE id = ? AND vault_id = ?")
                .bind(&deterministic)
                .bind(vault_id)
                .fetch_optional(db)
                .await
                .map_err(|e| format!("db: {e}"))?;
        return match det {
            Some((id,)) => Ok(id),
            None => create_system_library_folder(db, vault_id, &deterministic).await,
        };
    }
    // Legacy random-id folder(s): converge each onto the deterministic id in
    // one transaction per row — reparent children/vault files, delete the old
    // row, insert the deterministic one. Runs once per vault (subsequent calls
    // find no legacy rows and no-op).
    for (found_id,) in legacy {
        converge_system_library_folder(db, vault_id, &found_id, &deterministic).await?;
    }
    Ok(deterministic)
}

/// Insert the system "我的图书馆" folder row with a specific id (no random
/// UUID — the id is the convergence key across devices).
async fn create_system_library_folder(
    db: &SqlitePool,
    vault_id: &str,
    folder_id: &str,
) -> Result<String, String> {
    let now = crate::core::time::now_iso();
    sqlx::query(
        "INSERT OR IGNORE INTO notes \
         (id, vault_id, title, content, content_plain, tags, aliases, is_folder, is_system, parent_id, created_at, updated_at) \
         VALUES (?, ?, ?, '', '', '[]', '[]', 1, 1, NULL, ?, ?)",
    )
    .bind(folder_id)
    .bind(vault_id)
    .bind(SYSTEM_LIBRARY_NAME)
    .bind(&now)
    .bind(&now)
    .execute(db)
    .await
    .map_err(|e| format!("db: {e}"))?;
    Ok(folder_id.to_string())
}

/// Converge a legacy (random-id) system folder onto the deterministic id.
/// CR-SQLite records each step (reparent children, delete old row, insert new
/// row) as normal deltas, so peers converge to a single "我的图书馆" folder.
async fn converge_system_library_folder(
    db: &SqlitePool,
    vault_id: &str,
    old_id: &str,
    new_id: &str,
) -> Result<(), String> {
    let mut tx = db
        .begin()
        .await
        .map_err(|e| format!("db begin: {e}"))?;
    // Reparent direct children (notes) and vault files under the new id.
    sqlx::query("UPDATE notes SET parent_id = ?, updated_at = ? WHERE parent_id = ?")
        .bind(new_id)
        .bind(crate::core::time::now_iso())
        .bind(old_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| format!("db: {e}"))?;
    sqlx::query("UPDATE files SET parent_id = ? WHERE parent_id = ?")
        .bind(new_id)
        .bind(old_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| format!("db: {e}"))?;
    // Explicit delete + insert (never a PK rename): CR-SQLite propagates the
    // delete (delete-wins) and the insert, and `INSERT OR IGNORE` is a no-op
    // when another device already created the deterministic row.
    let now = crate::core::time::now_iso();
    sqlx::query("DELETE FROM notes WHERE id = ?")
        .bind(old_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| format!("db: {e}"))?;
    sqlx::query(
        "INSERT OR IGNORE INTO notes \
         (id, vault_id, title, content, content_plain, tags, aliases, is_folder, is_system, parent_id, created_at, updated_at) \
         VALUES (?, ?, ?, '', '', '[]', '[]', 1, 1, NULL, ?, ?)",
    )
    .bind(new_id)
    .bind(vault_id)
    .bind(SYSTEM_LIBRARY_NAME)
    .bind(&now)
    .bind(&now)
    .execute(&mut *tx)
    .await
    .map_err(|e| format!("db: {e}"))?;
    tx.commit().await.map_err(|e| format!("db commit: {e}"))?;
    Ok(())
}

/// Find or create a collection-mapped folder note under a parent, linked to the
/// collection so renames/moves can be synced later.
async fn ensure_collection_folder(
    db: &SqlitePool,
    vault_id: &str,
    parent_id: Option<String>,
    name: &str,
    collection_id: &str,
) -> Result<String, String> {
    let existing: Option<(String,)> = sqlx::query_as(
        "SELECT id FROM notes WHERE vault_id = ? AND is_folder = 1 \
         AND source_collection_id = ? AND parent_id IS ?"
    )
    .bind(vault_id)
    .bind(collection_id)
    .bind(&parent_id)
    .fetch_optional(db)
    .await
    .map_err(|e| format!("db: {e}"))?;
    if let Some((id,)) = existing {
        return Ok(id);
    }
    let folder = create_note(db, name, "", None, parent_id.as_deref(), vault_id, true).await?;
    sqlx::query("UPDATE notes SET source_collection_id = ?, updated_at = ? WHERE id = ?")
        .bind(collection_id)
        .bind(crate::core::time::now_iso())
        .bind(&folder.id)
        .execute(db)
        .await
        .map_err(|e| format!("db: {e}"))?;
    Ok(folder.id)
}

/// Resolve the deepest collection folder note for a paper, creating the
/// system library root and collection folders as needed. `None` = root.
pub async fn collection_parent_for_paper(
    db: &SqlitePool,
    paper_id: &str,
    vault_id: &str,
) -> Result<Option<String>, String> {
    // First collection of the paper (if any).
    let col: Option<(String, Option<String>, String)> = sqlx::query_as(
        "SELECT c.id, c.parent_id, c.name FROM paper_collections pc \
         JOIN collections c ON c.id = pc.collection_id \
         WHERE pc.paper_id = ? ORDER BY c.created_at LIMIT 1"
    )
    .bind(paper_id)
    .fetch_optional(db)
    .await
    .map_err(|e| format!("db: {e}"))?;

    let Some((col_id, col_parent, col_name)) = col else {
        // Even papers without a collection live under the system library root
        // so literature notes are grouped together instead of scattered at the
        // vault root.
        let sys = ensure_system_library_folder(db, vault_id).await?;
        return Ok(Some(sys));
    };

    // Build the collection path from root to leaf.
    let mut chain = vec![(col_id.clone(), col_name, col_parent.clone())];
    let mut cur = col_parent;
    let mut guard = 0;
    while let Some(pid) = cur {
        let row: Option<(String, Option<String>, String)> =
            sqlx::query_as("SELECT id, parent_id, name FROM collections WHERE id = ?")
                .bind(&pid)
                .fetch_optional(db)
                .await
                .map_err(|e| format!("db: {e}"))?;
        match row {
            Some((id, p, name)) => {
                chain.push((id, name, p.clone()));
                cur = p;
            }
            None => break,
        }
        guard += 1;
        if guard > 30 {
            break;
        }
    }
    chain.reverse();

    // Map each collection to a folder under the system library root.
    let sys = ensure_system_library_folder(db, vault_id).await?;
    let mut parent = Some(sys);
    for (cid, name, _) in chain {
        // The library root itself is already the system folder — skip it.
        if name == SYSTEM_LIBRARY_NAME {
            continue;
        }
        parent = Some(ensure_collection_folder(db, vault_id, parent, &name, &cid).await?);
    }

    Ok(parent)
}

/// Create a note under the paper's collection folder tree:
/// `我的图书馆/<集合1>/<集合2>/.../<笔记>`. Without a collection it goes to root.
pub async fn create_note_under_paper(
    db: &SqlitePool,
    paper_id: &str,
    title: &str,
    content: &str,
    vault_id: &str,
) -> Result<Note, String> {
    let parent = collection_parent_for_paper(db, paper_id, vault_id).await?;
    create_note(db, title, content, Some(paper_id), parent.as_deref(), vault_id, false).await
}

/// Append an excerpt to the paper's excerpt-collection note (titled with the
/// paper's title), creating it on first use. Multiple excerpts accumulate.
pub async fn add_excerpt_to_paper(
    db: &SqlitePool,
    paper_id: &str,
    excerpt: &str,
    vault_id: &str,
) -> Result<Note, String> {
    let paper_title: Option<(String,)> = sqlx::query_as("SELECT title FROM papers WHERE id = ?")
        .bind(paper_id)
        .fetch_optional(db)
        .await
        .map_err(|e| format!("db: {e}"))?;
    let title = paper_title
        .map(|(t,)| t)
        .unwrap_or_else(|| "文献摘录".to_string());

    let parent = collection_parent_for_paper(db, paper_id, vault_id).await?;
    let existing: Option<(String,)> = sqlx::query_as(
        "SELECT id FROM notes WHERE paper_id = ? AND is_excerpt = 1 AND parent_id IS ?"
    )
    .bind(paper_id)
    .bind(&parent)
    .fetch_optional(db)
    .await
    .map_err(|e| format!("db: {e}"))?;

    match existing {
        Some((id,)) => {
            let note = get_note(db, &id).await?;
            let new_content = format!("{}\n\n---\n\n{}", note.content, excerpt);
            update_note(db, &id, None, Some(&new_content), None, None, None, None).await
        }
        None => {
            let note = create_note(db, &title, excerpt, Some(paper_id), parent.as_deref(), vault_id, false).await?;
            sqlx::query("UPDATE notes SET is_excerpt = 1, updated_at = ? WHERE id = ?")
                .bind(crate::core::time::now_iso())
                .bind(&note.id)
                .execute(db)
                .await
                .map_err(|e| format!("db: {e}"))?;
            Ok(note)
        }
    }
}

/// Merge a standalone note's content into the paper's excerpt note
/// (`is_excerpt = 1`), then delete the standalone note.
#[instrument(skip(db))]
pub async fn merge_note_into_paper_note(
    db: &SqlitePool,
    note_id: &str,
    paper_id: &str,
    vault_id: &str,
) -> Result<Note, String> {
    let note = get_note(db, note_id).await?;
    if note.is_excerpt == 1 {
        return Err("该笔记已是摘录笔记".to_string());
    }
    if note.paper_id.as_deref() != Some(paper_id) {
        return Err("笔记与文献不匹配".to_string());
    }
    if note.content.trim().is_empty() {
        return Err("笔记内容为空，无需合并".to_string());
    }
    let target = add_excerpt_to_paper(db, paper_id, &note.content, vault_id).await?;
    delete_note(db, note_id).await?;
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_tags_collects_word_boundary_tags() {
        let content = "开头 #研究 中间\n正文#紧贴不算 #tag1,#tag2（#括号外）\n```\n#代码里的不算\n```";
        let tags: Vec<String> = serde_json::from_str(&parse_tags(content)).unwrap();
        assert_eq!(tags, vec!["研究", "tag1", "tag2", "括号外"]);
    }

    #[test]
    fn parse_tags_rejects_pure_numeric() {
        let content = "#123 不是标签 #2024计划 是标签";
        let tags: Vec<String> = serde_json::from_str(&parse_tags(content)).unwrap();
        assert_eq!(tags, vec!["2024计划"]);
    }

    #[test]
    fn parse_tags_rejects_hex_colors() {
        // 颜色表场景：整行十六进制颜色值一个都不该进标签列表。
        let content = "| #4A90D9 | #C9E8F5 | #FFF | #FFB36B，浓度 |\n#E89AB8（暮光下） #8A9A5B, 0.9";
        let tags: Vec<String> = serde_json::from_str(&parse_tags(content)).unwrap();
        assert!(tags.is_empty(), "colors leaked into tags: {tags:?}");
    }

    #[test]
    fn parse_tags_trailing_cjk_punctuation() {
        let content = "#笔记方法。 #阅读；#写作：正文";
        let tags: Vec<String> = serde_json::from_str(&parse_tags(content)).unwrap();
        assert_eq!(tags, vec!["笔记方法", "阅读", "写作"]);
    }

    #[test]
    fn parse_tags_keeps_kebab_and_nested_tags() {
        let content = "#tag-1 #研究/阅读 #snake_case";
        let tags: Vec<String> = serde_json::from_str(&parse_tags(content)).unwrap();
        assert_eq!(tags, vec!["tag-1", "研究/阅读", "snake_case"]);
    }

    #[test]
    fn parse_wiki_links_cjk() {
        let content = "开头[[中文链接]]中间[[英文 link]]结尾[[子目录/深层 链接]]。";
        let links = parse_wiki_links(content);
        assert_eq!(links, vec!["中文链接", "英文 link", "子目录/深层 链接"]);
    }

    #[test]
    fn parse_wiki_links_no_panic_on_plain_cjk() {
        // 无链接的纯中文内容，字符索引与字节索引不一致也不能 panic
        let content = "这是一段完全没有任何链接标记的中文内容，用于验证字节边界安全。";
        let links = parse_wiki_links(content);
        assert!(links.is_empty());
    }

    #[test]
    fn make_snippet_cjk() {
        let content = "这是一段很长的中文内容，其中包含一个需要搜索的关键词，后面还有更多文字用来拉长内容以便截断产生省略号前后缀。";
        let s = make_snippet(content, "关键词", 40);
        assert!(s.contains("关键词"));
    }

    /// The system "我的图书馆" folder must converge on a DETERMINISTIC id:
    /// - a legacy random-id folder is renamed onto it, children and vault
    ///   files reparented, the legacy row dropped;
    /// - a fresh device creates the same id for the same vault;
    /// - repeated calls are idempotent.
    /// This is what keeps literature notes from dangling under a folder the
    /// peer never received (the "我的图书馆 不同步/为空" symptom).
    #[tokio::test]
    async fn system_library_folder_converges_on_deterministic_id() -> anyhow::Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "siku-syslib-folder-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        let db = crate::core::db::tests::connect_with_crsqlite(&dir.join("a.db")).await?;
        sqlx::query(crate::core::db::SCHEMA_INIT_SQL).execute(&db).await?;
        crate::core::db::register_crr_tables(&db, crate::core::db::CORE_SYNC_TABLES).await?;

        let vault = crate::core::db::DEFAULT_VAULT_ID;
        let now = "2026-01-01T00:00:00Z";

        // Simulate a legacy install: random-id system folder + literature note
        // + vault file under it.
        sqlx::query(
            "INSERT INTO notes (id, vault_id, title, is_folder, is_system, created_at, updated_at) \
             VALUES ('legacy-syslib', ?, '我的图书馆', 1, 1, ?, ?)",
        )
        .bind(vault).bind(now).bind(now)
        .execute(&db).await?;
        sqlx::query(
            "INSERT INTO notes (id, vault_id, title, parent_id, is_literature_note, created_at, updated_at) \
             VALUES ('lit-note', ?, 'Some Paper Notes', 'legacy-syslib', 1, ?, ?)",
        )
        .bind(vault).bind(now).bind(now)
        .execute(&db).await?;
        sqlx::query(
            "INSERT INTO files (id, vault_id, parent_id, name, blob_path, created_at, updated_at) \
             VALUES ('vault-file', ?, 'legacy-syslib', 'paper.pdf', 'blobs/x.pdf', ?, ?)",
        )
        .bind(vault).bind(now).bind(now)
        .execute(&db).await?;

        let expected = system_library_folder_id(vault);
        let got = ensure_system_library_folder(&db, vault)
            .await
            .expect("ensure system library folder");
        assert_eq!(got, expected, "converged folder must use the deterministic id");

        // Exactly one system folder, with the deterministic id.
        let sys_folders: Vec<(String,)> = sqlx::query_as(
            "SELECT id FROM notes WHERE vault_id = ? AND is_system = 1 AND is_folder = 1",
        )
        .bind(vault)
        .fetch_all(&db)
        .await?;
        assert_eq!(
            sys_folders,
            vec![(expected.clone(),)],
            "legacy folder must be gone; only the deterministic folder remains"
        );
        // Children and vault files reparented.
        let parent: Option<String> =
            sqlx::query_scalar("SELECT parent_id FROM notes WHERE id = 'lit-note'")
                .fetch_one(&db)
                .await?;
        assert_eq!(
            parent,
            Some(expected.clone()),
            "literature note must attach to the deterministic folder"
        );
        let file_parent: Option<String> =
            sqlx::query_scalar("SELECT parent_id FROM files WHERE id = 'vault-file'")
                .fetch_one(&db)
                .await?;
        assert_eq!(
            file_parent,
            Some(expected.clone()),
            "vault file must be reparented"
        );

        // Idempotent: a second call is a no-op.
        let got2 = ensure_system_library_folder(&db, vault)
            .await
            .expect("ensure again");
        assert_eq!(got2, expected);
        let count: (i64,) = sqlx::query_as(
            "SELECT count(*) FROM notes WHERE vault_id = ? AND is_system = 1 AND is_folder = 1",
        )
        .bind(vault)
        .fetch_one(&db)
        .await?;
        assert_eq!(count.0, 1, "must not create duplicate folders");

        // A second "device" (fresh DB, no folder yet) must converge on the
        // SAME id, and a literature note created there attaches to it.
        let db_b = crate::core::db::tests::connect_with_crsqlite(&dir.join("b.db")).await?;
        sqlx::query(crate::core::db::SCHEMA_INIT_SQL)
            .execute(&db_b)
            .await?;
        crate::core::db::register_crr_tables(&db_b, crate::core::db::CORE_SYNC_TABLES).await?;
        let got_b = ensure_system_library_folder(&db_b, vault)
            .await
            .expect("fresh device folder");
        assert_eq!(got_b, expected, "fresh device must create the same folder id");

        sqlx::query("SELECT crsql_finalize()").execute(&db).await?;
        sqlx::query("SELECT crsql_finalize()").execute(&db_b).await?;
        db.close().await;
        db_b.close().await;
        Ok(())
    }

    /// Multi-device case: TWO legacy random-id system folders (each device
    /// created its own before sync) must BOTH converge onto the deterministic
    /// id — all children reparented, all legacy rows gone. A `LIMIT 1` legacy
    /// query would only ever converge one of them.
    #[tokio::test]
    async fn system_library_folder_converges_all_legacy_rows() -> anyhow::Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "siku-syslib-multi-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        let db = crate::core::db::tests::connect_with_crsqlite(&dir.join("a.db")).await?;
        sqlx::query(crate::core::db::SCHEMA_INIT_SQL).execute(&db).await?;
        crate::core::db::register_crr_tables(&db, crate::core::db::CORE_SYNC_TABLES).await?;

        let vault = crate::core::db::DEFAULT_VAULT_ID;
        let now = "2026-01-01T00:00:00Z";

        // Two legacy installs (two devices), each with its own literature note.
        for (folder, note) in [("legacy-a", "note-a"), ("legacy-b", "note-b")] {
            sqlx::query(
                "INSERT INTO notes (id, vault_id, title, is_folder, is_system, created_at, updated_at) \
                 VALUES (?, ?, '我的图书馆', 1, 1, ?, ?)",
            )
            .bind(folder).bind(vault).bind(now).bind(now)
            .execute(&db).await?;
            sqlx::query(
                "INSERT INTO notes (id, vault_id, title, parent_id, is_literature_note, created_at, updated_at) \
                 VALUES (?, ?, 'Paper Notes', ?, 1, ?, ?)",
            )
            .bind(note).bind(vault).bind(folder).bind(now).bind(now)
            .execute(&db).await?;
        }

        let expected = system_library_folder_id(vault);
        let got = ensure_system_library_folder(&db, vault)
            .await
            .expect("ensure system library folder");
        assert_eq!(got, expected, "converged folder must use the deterministic id");

        // Exactly ONE system folder remains — both legacy rows deleted.
        let sys_folders: Vec<(String,)> = sqlx::query_as(
            "SELECT id FROM notes WHERE vault_id = ? AND is_system = 1 AND is_folder = 1",
        )
        .bind(vault)
        .fetch_all(&db)
        .await?;
        assert_eq!(
            sys_folders,
            vec![(expected.clone(),)],
            "every legacy folder must be gone; only the deterministic folder remains"
        );
        // Children of BOTH legacy folders reparented.
        for note in ["note-a", "note-b"] {
            let parent: Option<String> =
                sqlx::query_scalar("SELECT parent_id FROM notes WHERE id = ?")
                    .bind(note)
                    .fetch_one(&db)
                    .await?;
            assert_eq!(
                parent,
                Some(expected.clone()),
                "{note} must attach to the deterministic folder"
            );
        }
        // Idempotent: a second call stays a no-op.
        let got2 = ensure_system_library_folder(&db, vault)
            .await
            .expect("ensure again");
        assert_eq!(got2, expected);
        let count: (i64,) = sqlx::query_as(
            "SELECT count(*) FROM notes WHERE vault_id = ? AND is_system = 1 AND is_folder = 1",
        )
        .bind(vault)
        .fetch_one(&db)
        .await?;
        assert_eq!(count.0, 1, "must not create duplicate folders");

        sqlx::query("SELECT crsql_finalize()").execute(&db).await?;
        db.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn delete_note_removes_whole_subtree() {
        let dir = std::env::temp_dir().join(format!(
            "siku-note-del-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = crate::core::db::tests::connect_with_crsqlite(&dir.join("m.db"))
            .await
            .unwrap();

        sqlx::query("CREATE TABLE notes (id TEXT PRIMARY KEY, parent_id TEXT, is_system INTEGER NOT NULL DEFAULT 0)")
            .execute(&db).await.unwrap();
        sqlx::query("CREATE TABLE note_links (source_id TEXT, target_id TEXT)")
            .execute(&db).await.unwrap();
        sqlx::query("CREATE TABLE note_versions (note_id TEXT)")
            .execute(&db).await.unwrap();
        sqlx::query("CREATE TABLE files (id TEXT PRIMARY KEY, parent_id TEXT)")
            .execute(&db).await.unwrap();

        // Tree: folder → child → grandchild; sibling stays at the root level.
        sqlx::query("INSERT INTO notes (id, parent_id) VALUES ('folder', NULL), ('child', 'folder'), ('grandchild', 'child'), ('sibling', NULL)")
            .execute(&db).await.unwrap();
        sqlx::query("INSERT INTO note_links (source_id, target_id) VALUES ('child', 'sibling'), ('sibling', 'grandchild')")
            .execute(&db).await.unwrap();
        sqlx::query("INSERT INTO note_versions (note_id) VALUES ('child'), ('grandchild'), ('sibling')")
            .execute(&db).await.unwrap();

        delete_note(&db, "folder").await.unwrap();

        let remaining: Vec<(String,)> = sqlx::query_as("SELECT id FROM notes")
            .fetch_all(&db).await.unwrap();
        assert_eq!(remaining, vec![("sibling".to_string(),)]);
        let links: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM note_links")
            .fetch_one(&db).await.unwrap();
        assert_eq!(links, 0, "links touching any deleted note must be gone");
        let versions: Vec<(String,)> = sqlx::query_as("SELECT note_id FROM note_versions")
            .fetch_all(&db).await.unwrap();
        assert_eq!(versions, vec![("sibling".to_string(),)]);

        // System folders stay protected.
        sqlx::query("INSERT INTO notes (id, parent_id, is_system) VALUES ('sysroot', NULL, 1)")
            .execute(&db).await.unwrap();
        assert!(delete_note(&db, "sysroot").await.is_err());
        let sys_alive: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM notes WHERE id = 'sysroot'")
            .fetch_one(&db).await.unwrap();
        assert_eq!(sys_alive, 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 创建副本：内容/目录归属与原笔记一致，标题加「副本」；文件夹与系统
    /// 目录拒绝复制。
    #[tokio::test]
    async fn duplicate_note_copies_content_under_same_parent() -> anyhow::Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "siku-note-dup-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        let db = crate::core::db::tests::connect_with_crsqlite(&dir.join("d.db")).await?;
        sqlx::query(crate::core::db::SCHEMA_INIT_SQL).execute(&db).await?;
        crate::core::db::register_crr_tables(&db, crate::core::db::CORE_SYNC_TABLES).await?;

        let vault = crate::core::db::DEFAULT_VAULT_ID;
        let folder = create_note(&db, "文件夹", "", None, None, vault, true)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;
        // 链接目标真实存在，wiki 链接才会解析入库
        create_note(&db, "某链接", "", None, None, vault, false)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;
        let src = create_note(&db, "原始笔记", "正文 [[某链接]]", None, Some(&folder.id), vault, false)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;

        let copy = duplicate_note(&db, &src.id).await.map_err(|e| anyhow::anyhow!(e))?;
        assert_eq!(copy.title, "原始笔记 副本");
        assert_eq!(copy.content, "正文 [[某链接]]");
        assert_eq!(copy.parent_id.as_deref(), Some(folder.id.as_str()));
        assert_eq!(copy.is_favorite, 0, "副本不继承收藏状态");
        assert_ne!(copy.id, src.id);
        // 副本内容里的 wiki 链接已重新解析入库
        let links: Vec<(String,)> =
            sqlx::query_as("SELECT target_id FROM note_links WHERE source_id = ?")
                .bind(&copy.id)
                .fetch_all(&db)
                .await?;
        assert_eq!(links.len(), 1, "copy must re-parse wiki links");

        // 文件夹与系统目录不可复制
        assert!(duplicate_note(&db, &folder.id).await.is_err());
        sqlx::query("UPDATE notes SET is_system = 1 WHERE id = ?")
            .bind(&src.id)
            .execute(&db)
            .await?;
        assert!(duplicate_note(&db, &src.id).await.is_err());

        sqlx::query("SELECT crsql_finalize()").execute(&db).await?;
        db.close().await;
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    /// 隐私锁：锁定文件夹后子/孙笔记全部生效；系统目录拒绝锁定；
    /// set_note_locked 不动 updated_at（避免树重排）；副本继承锁标记。
    #[tokio::test]
    async fn note_lock_covers_subtree() -> anyhow::Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "siku-note-lock-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        let db = crate::core::db::tests::connect_with_crsqlite(&dir.join("l.db")).await?;
        sqlx::query(crate::core::db::SCHEMA_INIT_SQL).execute(&db).await?;
        crate::core::db::register_crr_tables(&db, crate::core::db::CORE_SYNC_TABLES).await?;

        let vault = crate::core::db::DEFAULT_VAULT_ID;
        let folder = create_note(&db, "私密文件夹", "", None, None, vault, true)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;
        let child = create_note(&db, "子笔记", "秘密", None, Some(&folder.id), vault, false)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;
        let grandchild = create_note(&db, "孙笔记", "更秘密", None, Some(&child.id), vault, false)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;
        let outside = create_note(&db, "公开笔记", "随便看", None, None, vault, false)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;

        let locked = set_note_locked(&db, &folder.id, true)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;
        assert_eq!(locked.is_locked, 1);
        assert_eq!(
            locked.updated_at, folder.updated_at,
            "locking must not touch updated_at (tree order)"
        );

        let ids = effective_locked_ids(&db, vault)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;
        for expected in [&folder.id, &child.id, &grandchild.id] {
            assert!(ids.contains(expected), "subtree note {expected} must be effectively locked");
        }
        assert!(!ids.contains(&outside.id), "unrelated note must stay unlocked");
        assert!(is_note_effectively_locked(&db, &grandchild.id).await.unwrap());
        assert!(!is_note_effectively_locked(&db, &outside.id).await.unwrap());

        // 副本继承锁标记（仅自身 is_locked=1 时继承；仅靠祖先锁生效的副本
        // 仍通过父目录保持锁定，无需置位）
        set_note_locked(&db, &child.id, true)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;
        let copy = duplicate_note(&db, &child.id).await.map_err(|e| anyhow::anyhow!(e))?;
        assert_eq!(copy.is_locked, 1, "copy of a locked note must stay locked");

        // 系统目录不可锁定
        sqlx::query("UPDATE notes SET is_system = 1 WHERE id = ?")
            .bind(&outside.id)
            .execute(&db)
            .await?;
        assert!(set_note_locked(&db, &outside.id, true).await.is_err());

        // 解锁文件夹 → 仅靠祖先锁的孙笔记不再生效；自身锁定的子笔记与副本仍生效
        set_note_locked(&db, &folder.id, false)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;
        let ids = effective_locked_ids(&db, vault)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;
        assert!(!ids.contains(&folder.id));
        assert!(!ids.contains(&outside.id));
        for expected in [&child.id, &grandchild.id, &copy.id] {
            assert!(ids.contains(expected), "{expected} must remain effectively locked");
        }

        sqlx::query("SELECT crsql_finalize()").execute(&db).await?;
        db.close().await;
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    /// Parent ids must exist and moves must not create a directory cycle.
    #[tokio::test]
    async fn parent_validation_rejects_orphans_and_cycles() -> anyhow::Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "siku-note-parent-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        let db = crate::core::db::tests::connect_with_crsqlite(&dir.join("p.db")).await?;
        sqlx::query(crate::core::db::SCHEMA_INIT_SQL).execute(&db).await?;
        crate::core::db::register_crr_tables(&db, crate::core::db::CORE_SYNC_TABLES).await?;

        let vault = crate::core::db::DEFAULT_VAULT_ID;
        let a = create_note(&db, "A", "", None, None, vault, true)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;
        let b = create_note(&db, "B", "", None, Some(&a.id), vault, true)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;

        let missing = create_note(&db, "orphan", "", None, Some("missing-parent"), vault, false)
            .await
            .expect_err("missing parent must be rejected");
        assert!(missing.contains("不存在"), "{missing}");

        let cycle = move_note(&db, &a.id, Some(&b.id), None)
            .await
            .expect_err("moving a folder under its descendant must be rejected");
        assert!(cycle.contains("子目录"), "{cycle}");

        let moved = move_note(&db, &b.id, None, None)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;
        assert!(moved.parent_id.is_none());

        sqlx::query("SELECT crsql_finalize()").execute(&db).await?;
        db.close().await;
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    /// 搜索不返回锁定子树；unlocked_ids 里的锁定根节点放行其整棵子树。
    #[tokio::test]
    async fn search_notes_hides_locked_notes() -> anyhow::Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "siku-note-lock-search-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        let db = crate::core::db::tests::connect_with_crsqlite(&dir.join("s.db")).await?;
        sqlx::query(crate::core::db::SCHEMA_INIT_SQL).execute(&db).await?;
        crate::core::db::register_crr_tables(&db, crate::core::db::CORE_SYNC_TABLES).await?;

        let vault = crate::core::db::DEFAULT_VAULT_ID;
        let folder = create_note(&db, "锁住的目录", "", None, None, vault, true)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;
        let hidden = create_note(&db, "隐藏笔记", "zzzq 机密内容", None, Some(&folder.id), vault, false)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;
        let visible = create_note(&db, "可见笔记", "zzzq 公开内容", None, None, vault, false)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;
        set_note_locked(&db, &folder.id, true)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;

        let results = search_notes(&db, "zzzq", 10, vault, &[])
            .await
            .map_err(|e| anyhow::anyhow!(e))?;
        let ids: Vec<&str> = results.iter().filter_map(|r| r["id"].as_str()).collect();
        assert_eq!(ids, vec![visible.id.as_str()], "locked subtree must be hidden");

        // 子项自身不是锁根——把它放进 unlocked_ids 不放行（锁在文件夹上）。
        let results = search_notes(&db, "zzzq", 10, vault, &[hidden.id.clone()])
            .await
            .map_err(|e| anyhow::anyhow!(e))?;
        let ids: Vec<&str> = results.iter().filter_map(|r| r["id"].as_str()).collect();
        assert_eq!(ids, vec![visible.id.as_str()], "unlocking a non-root id must not release it");

        // 解锁锁定文件夹 → 放行整棵子树。
        let results = search_notes(&db, "zzzq", 10, vault, &[folder.id.clone()])
            .await
            .map_err(|e| anyhow::anyhow!(e))?;
        let ids: Vec<&str> = results.iter().filter_map(|r| r["id"].as_str()).collect();
        assert_eq!(ids.len(), 2, "unlocked folder must release its subtree");
        assert!(ids.contains(&hidden.id.as_str()));

        // 嵌套锁：文件夹解锁后，自己加过锁的子笔记仍然隐藏。
        let inner = create_note(&db, "内层锁笔记", "zzzq 更机密", None, Some(&folder.id), vault, false)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;
        set_note_locked(&db, &inner.id, true)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;
        let results = search_notes(&db, "zzzq", 10, vault, &[folder.id.clone()])
            .await
            .map_err(|e| anyhow::anyhow!(e))?;
        let ids: Vec<&str> = results.iter().filter_map(|r| r["id"].as_str()).collect();
        assert!(!ids.contains(&inner.id.as_str()), "individually locked child stays hidden");
        assert!(ids.contains(&hidden.id.as_str()));

        sqlx::query("SELECT crsql_finalize()").execute(&db).await?;
        db.close().await;
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}
