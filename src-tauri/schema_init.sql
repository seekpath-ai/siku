-- ============================================================
-- Siku Schema Init — 持久化版本，使用 IF NOT EXISTS 保留数据
-- ============================================================

-- papers
CREATE TABLE IF NOT EXISTS papers (
    id TEXT PRIMARY KEY NOT NULL,
    title TEXT NOT NULL DEFAULT '',
    authors TEXT NOT NULL DEFAULT '[]',
    year INTEGER,
    journal TEXT,
    doi TEXT,
    url TEXT,
    abstract TEXT,
    keywords TEXT NOT NULL DEFAULT '[]',
    citation_key TEXT,
    bibtex TEXT,
    file_path TEXT,
    file_size INTEGER,
    page_count INTEGER,
    language TEXT DEFAULT 'en',
    item_type TEXT DEFAULT 'journal',
    volume TEXT,
    issue TEXT,
    pages TEXT,
    conference_name TEXT,
    publisher TEXT,
    place TEXT,
    editor TEXT NOT NULL DEFAULT '[]',
    series TEXT,
    edition TEXT,
    isbn TEXT,
    issn TEXT,
    num_pages INTEGER,
    archive_location TEXT,
    call_number TEXT,
    rights TEXT,
    deleted_at TEXT,
    is_favorite INTEGER NOT NULL DEFAULT 0,
    read_status TEXT NOT NULL DEFAULT 'unread',
    last_read_at TEXT,
    created_at TEXT NOT NULL DEFAULT '',
    updated_at TEXT NOT NULL DEFAULT '',
    imported_at TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_papers_year ON papers(year);
CREATE INDEX IF NOT EXISTS idx_papers_journal ON papers(journal);
CREATE INDEX IF NOT EXISTS idx_papers_created ON papers(created_at);
CREATE INDEX IF NOT EXISTS idx_papers_citation_key ON papers(citation_key);

-- attachments (paper attachment files, incl. the main-PDF record at import).
-- No FK constraint: this is a CRR table and CR-SQLite forbids checked FKs on
-- them — paper cleanup deletes attachment rows explicitly (paper_service::
-- purge_paper), tracked as CRDT deletes.
CREATE TABLE IF NOT EXISTS attachments (
    id TEXT PRIMARY KEY NOT NULL,
    paper_id TEXT NOT NULL DEFAULT '',
    file_name TEXT NOT NULL DEFAULT '',
    file_path TEXT NOT NULL DEFAULT '',
    file_type TEXT NOT NULL DEFAULT '',
    description TEXT,
    created_at TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_attachments_paper ON attachments(paper_id);

-- tags
CREATE TABLE IF NOT EXISTS tags (
    id TEXT PRIMARY KEY NOT NULL,
    name TEXT NOT NULL DEFAULT '',
    color TEXT DEFAULT '#3b82f6',
    parent_id TEXT,
    created_at TEXT NOT NULL DEFAULT ''
);

-- paper_tags
CREATE TABLE IF NOT EXISTS paper_tags (
    paper_id TEXT NOT NULL,
    tag_id TEXT NOT NULL,
    PRIMARY KEY (paper_id, tag_id)
);

-- collections
CREATE TABLE IF NOT EXISTS collections (
    id TEXT PRIMARY KEY NOT NULL,
    name TEXT NOT NULL DEFAULT '',
    parent_id TEXT,
    sort_order INTEGER DEFAULT 0,
    created_at TEXT NOT NULL DEFAULT ''
);

-- paper_collections
CREATE TABLE IF NOT EXISTS paper_collections (
    paper_id TEXT NOT NULL,
    collection_id TEXT NOT NULL,
    PRIMARY KEY (paper_id, collection_id)
);

-- structured creators (role + name per paper; device-local overlay on the
-- sync-transport authors/editor JSON columns — write-through keeps them in sync)
CREATE TABLE IF NOT EXISTS creators (
    id TEXT PRIMARY KEY,
    paper_id TEXT NOT NULL REFERENCES papers(id) ON DELETE CASCADE,
    role TEXT NOT NULL DEFAULT 'author',
    last_name TEXT NOT NULL DEFAULT '',
    first_name TEXT NOT NULL DEFAULT '',
    name TEXT NOT NULL DEFAULT '',
    sort_order INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_creators_paper ON creators(paper_id);

-- related papers (bidirectional item links)
CREATE TABLE IF NOT EXISTS related_papers (
    paper_id TEXT NOT NULL,
    related_id TEXT NOT NULL,
    created_at TEXT NOT NULL DEFAULT '',
    PRIMARY KEY (paper_id, related_id)
);
CREATE INDEX IF NOT EXISTS idx_related_paper ON related_papers(paper_id);
CREATE INDEX IF NOT EXISTS idx_related_other ON related_papers(related_id);

-- saved searches (device-local; not synced)
CREATE TABLE IF NOT EXISTS saved_searches (
    id TEXT PRIMARY KEY NOT NULL,
    name TEXT NOT NULL DEFAULT '',
    params_json TEXT NOT NULL DEFAULT '{}',
    created_at TEXT NOT NULL DEFAULT ''
);

-- notes
CREATE TABLE IF NOT EXISTS notes (
    id TEXT PRIMARY KEY NOT NULL,
    vault_id TEXT NOT NULL DEFAULT '00000000-0000-0000-0000-000000000001',
    paper_id TEXT,
    title TEXT NOT NULL DEFAULT '',
    content TEXT NOT NULL DEFAULT '',
    content_plain TEXT NOT NULL DEFAULT '',
    tags TEXT NOT NULL DEFAULT '[]',
    aliases TEXT NOT NULL DEFAULT '[]',
    is_favorite INTEGER DEFAULT 0,
    is_folder INTEGER DEFAULT 0,
    is_system INTEGER DEFAULT 0,
    source_collection_id TEXT,
    is_excerpt INTEGER DEFAULT 0,
    agent_edited_at TEXT,
    agent_edit_count INTEGER DEFAULT 0,
    parent_id TEXT,
    sort_order INTEGER DEFAULT 0,
    is_literature_note INTEGER DEFAULT 0,
    is_locked INTEGER DEFAULT 0,
    created_at TEXT NOT NULL DEFAULT '',
    updated_at TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_notes_paper ON notes(paper_id);

-- note_versions: snapshots for AI-edited notes (version history / restore)
CREATE TABLE IF NOT EXISTS note_versions (
    id TEXT PRIMARY KEY NOT NULL,
    note_id TEXT NOT NULL DEFAULT '',
    title TEXT NOT NULL DEFAULT '',
    content TEXT NOT NULL DEFAULT '',
    edited_by TEXT NOT NULL DEFAULT 'agent',
    created_at TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_note_versions_note ON note_versions(note_id);

-- note_recovery: device-local draft of the editor buffer for crash recovery.
-- Deliberately NOT a CRR / sync table: drafts are per-device, and syncing
-- half-saved content would fight the note's own CRDT merges.
CREATE TABLE IF NOT EXISTS note_recovery (
    note_id TEXT PRIMARY KEY NOT NULL,
    title TEXT NOT NULL DEFAULT '',
    content TEXT NOT NULL DEFAULT '',
    saved_at TEXT NOT NULL DEFAULT ''
);

-- vaults (Obsidian-style note vaults). TEXT uuid PK for multi-device sync;
-- the default vault uses a fixed id so every device converges on one row.
-- name carries no UNIQUE constraint: CRDT merges cannot enforce uniqueness.
CREATE TABLE IF NOT EXISTS vaults (
    id TEXT PRIMARY KEY NOT NULL,
    name TEXT NOT NULL DEFAULT '',
    lock_hash TEXT,
    lock_salt TEXT,
    created_at TEXT NOT NULL DEFAULT '',
    updated_at TEXT NOT NULL DEFAULT ''
);

-- note_links
CREATE TABLE IF NOT EXISTS note_links (
    source_id TEXT NOT NULL,
    target_id TEXT NOT NULL,
    context TEXT,
    created_at TEXT NOT NULL DEFAULT '',
    PRIMARY KEY (source_id, target_id)
);

-- files: vault-level managed files (PDF/Word/Excel/images/...) shown in the
-- note tree alongside notes and folders. No FK constraints: this is a CRR
-- table and CRR tables may not have checked FKs — parent/vault cleanup is
-- done explicitly in note_service::delete_note / vault_service::delete_vault.
-- blob_path points into the content-addressed blob store (blobs/<sha256>.<ext>);
-- renaming a file only touches `name`, never the blob.
CREATE TABLE IF NOT EXISTS files (
    id TEXT PRIMARY KEY NOT NULL,
    vault_id TEXT NOT NULL DEFAULT '00000000-0000-0000-0000-000000000001',
    parent_id TEXT,
    name TEXT NOT NULL DEFAULT '',
    blob_path TEXT NOT NULL DEFAULT '',
    size INTEGER NOT NULL DEFAULT 0,
    mime_type TEXT,
    sort_order INTEGER DEFAULT 0,
    created_at TEXT NOT NULL DEFAULT '',
    updated_at TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_files_vault ON files(vault_id);
CREATE INDEX IF NOT EXISTS idx_files_parent ON files(parent_id);

-- annotations
CREATE TABLE IF NOT EXISTS annotations (
    id TEXT PRIMARY KEY NOT NULL,
    paper_id TEXT NOT NULL DEFAULT '',
    page INTEGER NOT NULL DEFAULT 0,
    type TEXT NOT NULL DEFAULT '',
    rect TEXT NOT NULL DEFAULT '',
    color TEXT DEFAULT '#ffeb3b',
    text TEXT,
    note TEXT,
    tags TEXT DEFAULT '[]',
    translation TEXT,
    created_at TEXT NOT NULL DEFAULT '',
    updated_at TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_annotations_paper ON annotations(paper_id);

-- chunks
CREATE TABLE IF NOT EXISTS chunks (
    id TEXT PRIMARY KEY,
    paper_id TEXT NOT NULL REFERENCES papers(id) ON DELETE CASCADE,
    content TEXT NOT NULL,
    page_start INTEGER,
    page_end INTEGER,
    section TEXT,
    -- Ancestor chain of the section ("A > B > C") and the kind of content, so
    -- retrieval can filter/prioritise without re-parsing the text.
    section_path TEXT,
    block_type TEXT NOT NULL DEFAULT 'prose',
    -- References/appendix tail: indexed, but down-weighted by default.
    is_tail INTEGER NOT NULL DEFAULT 0,
    -- Search form of the content: CJK runs expanded into bigrams so that
    -- two-character Chinese words are reachable (see ai/query.rs). Indexed by
    -- chunks_fts_bi below; ASCII keeps the trigram table.
    search_text TEXT NOT NULL DEFAULT '',
    chunk_index INTEGER NOT NULL,
    token_count INTEGER,
    created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_chunks_paper ON chunks(paper_id);

-- embeddings
CREATE TABLE IF NOT EXISTS embeddings (
    chunk_id TEXT PRIMARY KEY REFERENCES chunks(id) ON DELETE CASCADE,
    model TEXT NOT NULL,
    dimensions INTEGER NOT NULL,
    vector BLOB NOT NULL,
    created_at TEXT NOT NULL
);

-- projects: Codex-style project (a local folder the agent works in).
-- CRR shape (OPTIONAL_SYNC_TABLES): NOT NULL PK + defaults; `path` is
-- device-local (see non_syncable_column) so each device binds its own folder.
CREATE TABLE IF NOT EXISTS projects (
    id TEXT PRIMARY KEY NOT NULL,
    name TEXT NOT NULL DEFAULT '',
    path TEXT NOT NULL DEFAULT '',
    archived INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL DEFAULT '',
    updated_at TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_projects_path ON projects(path);

-- chat_sessions
CREATE TABLE IF NOT EXISTS chat_sessions (
    id TEXT PRIMARY KEY NOT NULL,
    title TEXT NOT NULL DEFAULT 'New Chat',
    mode TEXT NOT NULL DEFAULT 'qa',
    paper_ids TEXT NOT NULL DEFAULT '[]',
    agent_mode TEXT NOT NULL DEFAULT 'chat',
    project_id TEXT,
    working_dir TEXT,
    tools_enabled TEXT NOT NULL DEFAULT '[]',
    system_prompt TEXT,
    llm_models TEXT,
    llm_provider_ids TEXT,
    approval_config TEXT,
    max_loops INTEGER DEFAULT 10,
    -- Per-round OUTPUT cap sent to the LLM API; NULL = follow the model config.
    max_tokens INTEGER,
    -- Conversation context truncation budget (never sent to the API).
    context_budget INTEGER DEFAULT 28000,
    max_memory_rounds INTEGER DEFAULT 10,
    memory_file_path TEXT,
    memory_dir TEXT,
    skills_dir TEXT,
    -- Skills mounted on this session (JSON array of skill names). NULL/[] =
    -- none: external skills are invisible to the LLM until mounted.
    selected_skills TEXT,
    is_pinned INTEGER DEFAULT 0,
    sort_order INTEGER DEFAULT 0,
    -- Archived sessions hide from the sidebar list (restorable).
    archived INTEGER NOT NULL DEFAULT 0,
    icon TEXT,
    color TEXT,
    domain TEXT,
    context TEXT,
    created_at TEXT NOT NULL DEFAULT '',
    updated_at TEXT NOT NULL DEFAULT ''
);

-- agent_memories: per-agent long-term memory (1:1 with chat_sessions).
-- Manually curated by the user via the brain button in the chat input;
-- injected into the system prompt when active. No FK per CRR rules —
-- session deletion cascades explicitly in commands/chat.rs.
CREATE TABLE IF NOT EXISTS agent_memories (
    id TEXT PRIMARY KEY NOT NULL,
    content TEXT NOT NULL DEFAULT '',
    active INTEGER NOT NULL DEFAULT 1,
    created_at TEXT NOT NULL DEFAULT '',
    updated_at TEXT NOT NULL DEFAULT ''
);

-- agent_memories_local: device-scoped long-term memory, same shape as
-- agent_memories but intentionally NOT a CRR — facts about this machine
-- (OS, installed software, absolute paths, hardware) must never sync, or
-- they would be injected on other devices where they are false.
CREATE TABLE IF NOT EXISTS agent_memories_local (
    id TEXT PRIMARY KEY NOT NULL,
    content TEXT NOT NULL DEFAULT '',
    active INTEGER NOT NULL DEFAULT 1,
    created_at TEXT NOT NULL DEFAULT '',
    updated_at TEXT NOT NULL DEFAULT ''
);

-- llm_providers: unified LLM configuration pool (OPTIONAL_SYNC_TABLES).
-- CRR shape: NOT NULL PK + defaults; `is_default` and `proxy` are device-local
-- (see non_syncable_column) — each device keeps its own default and proxy.
-- API keys DO sync through the optional-data channel (same envelope as notes).
CREATE TABLE IF NOT EXISTS llm_providers (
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
);
CREATE INDEX IF NOT EXISTS idx_llm_providers_default ON llm_providers(is_default);

-- chat_messages
CREATE TABLE IF NOT EXISTS chat_messages (
    id TEXT PRIMARY KEY NOT NULL,
    session_id TEXT NOT NULL DEFAULT '',
    role TEXT NOT NULL DEFAULT '',
    content TEXT NOT NULL DEFAULT '',
    -- Human-facing body when content carries hidden agent context.
    display_content TEXT,
    reasoning_content TEXT,
    tool_calls TEXT,
    tool_call_id TEXT,
    tool_name TEXT,
    citations TEXT,
    model TEXT,
    tokens_used INTEGER,
    tokens_in INTEGER,
    tokens_in_hit INTEGER,
    tokens_out INTEGER,
    attachments TEXT,
    -- Synced historical metadata: which machine produced the message. Used
    -- only to warn the agent that earlier paths/environments belong to another
    -- device; never used as this device's sandbox root.
    origin_device_id TEXT NOT NULL DEFAULT '',
    origin_device_name TEXT NOT NULL DEFAULT '',
    origin_working_dir TEXT NOT NULL DEFAULT '',
    created_at TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_chat_messages_session ON chat_messages(session_id);

-- session_artifacts: files the agent produced in a turn. Content lives in
-- the blob store (content-addressed); this row is the synced index that lets
-- other devices learn about the artifact and request the blob. CRR shape:
-- NOT NULL PK + defaults, non-unique index.
CREATE TABLE IF NOT EXISTS session_artifacts (
    id TEXT PRIMARY KEY NOT NULL,
    session_id TEXT NOT NULL DEFAULT '',
    message_id TEXT NOT NULL DEFAULT '',
    hash TEXT NOT NULL DEFAULT '',
    ext TEXT NOT NULL DEFAULT '',
    name TEXT NOT NULL DEFAULT '',
    size INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_session_artifacts_session ON session_artifacts(session_id);

-- session_process_files: device-local index of generated process files. Unlike
-- session_artifacts, these rows are deliberately NOT synced and the bytes never
-- enter the blob store: the file already lives in the local working directory.
CREATE TABLE IF NOT EXISTS session_process_files (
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
);
CREATE INDEX IF NOT EXISTS idx_session_process_files_session
    ON session_process_files(session_id);
CREATE INDEX IF NOT EXISTS idx_session_process_files_message
    ON session_process_files(session_id, message_id);

-- agent_steps: one row per ReAct iteration (thought + tool_calls + observations)
-- CRR 形状（在 OPTIONAL_SYNC_TABLES 中）：主键 NOT NULL、无受检外键、
-- NOT NULL 列均带 DEFAULT；删除会话由删除路径显式级联。
CREATE TABLE IF NOT EXISTS agent_steps (
    id TEXT PRIMARY KEY NOT NULL,
    session_id TEXT NOT NULL DEFAULT '',
    message_id TEXT,
    step_index INTEGER NOT NULL DEFAULT 0,
    reasoning_content TEXT,
    tool_calls TEXT,
    narration TEXT,
    created_at TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_agent_steps_session ON agent_steps(session_id);
CREATE INDEX IF NOT EXISTS idx_agent_steps_message ON agent_steps(message_id);

-- translation_cache
CREATE TABLE IF NOT EXISTS translation_cache (
    id TEXT PRIMARY KEY NOT NULL,
    source_hash TEXT NOT NULL DEFAULT '',
    source_embedding BLOB,
    translation TEXT NOT NULL DEFAULT '',
    model TEXT NOT NULL DEFAULT '',
    created_at TEXT NOT NULL DEFAULT '',
    updated_at TEXT NOT NULL DEFAULT ''
);
-- 非唯一索引：CRR 表不允许主键以外的唯一索引（translation_cache 在
-- OPTIONAL_SYNC_TABLES 中）；去重由确定性主键 id（source_hash:model）承担。
CREATE INDEX IF NOT EXISTS idx_translation_cache_hash ON translation_cache(source_hash, model);

-- saved_items
CREATE TABLE IF NOT EXISTS saved_items (
    id TEXT PRIMARY KEY NOT NULL,
    title TEXT,
    url TEXT,
    doi TEXT,
    pdf_url TEXT,
    metadata TEXT,
    status TEXT NOT NULL DEFAULT 'pending',
    error TEXT,
    created_at TEXT NOT NULL DEFAULT '',
    processed_at TEXT
);
CREATE INDEX IF NOT EXISTS idx_saved_items_status ON saved_items(status);

-- settings (global, syncable)
CREATE TABLE IF NOT EXISTS settings (
    key TEXT PRIMARY KEY NOT NULL,
    value TEXT NOT NULL DEFAULT '',
    updated_at TEXT NOT NULL DEFAULT ''
);

-- device_settings (device-local, not synced)
CREATE TABLE IF NOT EXISTS device_settings (
    key TEXT PRIMARY KEY NOT NULL,
    value TEXT NOT NULL,
    updated_at TEXT NOT NULL DEFAULT ''
);

-- imports
CREATE TABLE IF NOT EXISTS imports (
    id TEXT PRIMARY KEY NOT NULL,
    file_path TEXT,
    source_url TEXT,
    paper_id TEXT,
    status TEXT NOT NULL DEFAULT '',
    error TEXT,
    created_at TEXT NOT NULL DEFAULT '',
    completed_at TEXT
);

-- paper_figures: per-paper figure/table metadata (page, caption label, image
-- bbox) for the agent's paper_snapshot tool. Device-local derived data,
-- rebuilt from the PDF when the paper is indexed — intentionally no FK, no
-- sync. bbox/caption_bbox are JSON [x0,y0,x1,y1] in display-frame PDF points
-- (y-up); bbox is NULL for captions without a matched image object (vector
-- figures, drawn tables); image_path is filled lazily by paper_snapshot.
CREATE TABLE IF NOT EXISTS paper_figures (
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
);
CREATE INDEX IF NOT EXISTS idx_paper_figures_paper ON paper_figures(paper_id);

-- paper_layouts: optional AI layout results (frontmatter + blocks + Markdown
-- anchors) keyed by paper and source/model/prompt version. Device-local derived
-- data, never synced; invalidated by source_hash or prompt_version.
CREATE TABLE IF NOT EXISTS paper_layouts (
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
);

-- paper_layout_pages: one row per generated page. This replaces the legacy
-- single layout_json blob for reads/writes; diagnostics and prompt/request
-- artifacts are kept separate so opening Markdown does not parse reasoning.
CREATE TABLE IF NOT EXISTS paper_layout_pages (
    paper_id TEXT NOT NULL,
    page INTEGER NOT NULL,
    status TEXT NOT NULL DEFAULT 'pending',
    page_json TEXT NOT NULL DEFAULT '{}',
    diagnostics_json TEXT NOT NULL DEFAULT '{}',
    request_json TEXT NOT NULL DEFAULT '{}',
    origin TEXT NOT NULL DEFAULT 'local-model',
    updated_at TEXT NOT NULL DEFAULT '',
    PRIMARY KEY (paper_id, page)
);
CREATE INDEX IF NOT EXISTS idx_paper_layout_pages_paper ON paper_layout_pages(paper_id, page);

-- paper_figure_scans: which papers have had a figure-index attempt and what it
-- produced. Separates "the index was never built" (backfill it) from "this paper
-- truly has no figure captions" (stop retrying). Device-local, no sync.
CREATE TABLE IF NOT EXISTS paper_figure_scans (
    paper_id TEXT PRIMARY KEY NOT NULL,
    figures INTEGER NOT NULL DEFAULT 0,
    scanned_at TEXT NOT NULL
);

-- tool_executions
CREATE TABLE IF NOT EXISTS tool_executions (
    id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL REFERENCES chat_sessions(id) ON DELETE CASCADE,
    message_id TEXT REFERENCES chat_messages(id) ON DELETE SET NULL,
    tool_name TEXT NOT NULL,
    tool_input TEXT NOT NULL,
    tool_output TEXT,
    status TEXT NOT NULL DEFAULT 'pending',
    duration_ms INTEGER,
    created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_te_session ON tool_executions(session_id);
CREATE INDEX IF NOT EXISTS idx_te_created ON tool_executions(created_at);

-- knowledge_domains
-- CRR table (synced): PK must be NOT NULL per CRR rules; the five built-in
-- domains use fixed ids so every device seeds and converges on the same rows.
CREATE TABLE IF NOT EXISTS knowledge_domains (
    id TEXT PRIMARY KEY NOT NULL,
    name TEXT NOT NULL DEFAULT '',
    domain_type TEXT NOT NULL DEFAULT '',
    icon TEXT,
    color TEXT DEFAULT '#3b82f6',
    sort_order INTEGER DEFAULT 0,
    created_at TEXT NOT NULL DEFAULT '',
    updated_at TEXT NOT NULL DEFAULT ''
);
INSERT OR IGNORE INTO knowledge_domains (id, name, domain_type, icon, color, sort_order, created_at, updated_at) VALUES
    ('dom-research', '学术研究', 'research', 'graduation-cap', '#3b82f6', 0, '2026-06-17T00:00:00Z', '2026-06-17T00:00:00Z'),
    ('dom-learning',  '学习提升', 'learning', 'book-open', '#27ae60', 1, '2026-06-17T00:00:00Z', '2026-06-17T00:00:00Z'),
    ('dom-life',      '生活记录', 'life', 'heart', '#e67e22', 2, '2026-06-17T00:00:00Z', '2026-06-17T00:00:00Z'),
    ('dom-reading',   '阅读笔记', 'reading', 'bookmark', '#8e44ad', 3, '2026-06-17T00:00:00Z', '2026-06-17T00:00:00Z'),
    ('dom-notes',     '个人笔记', 'notes', 'sticky-note', '#95a5a6', 4, '2026-06-17T00:00:00Z', '2026-06-17T00:00:00Z');

-- knowledge_items
-- knowledge_items
-- CRR table (synced): no FK and no CHECK constraints per CRR rules — the
-- domain cascade is explicit in commands/knowledge.rs::knowledge_delete_domain,
-- and domain_type/content_type values are enforced by the writers.
-- knowledge_items_fts stays device-local (rebuilt from this table).
CREATE TABLE IF NOT EXISTS knowledge_items (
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
);
CREATE INDEX IF NOT EXISTS idx_ki_domain ON knowledge_items(domain_id);
CREATE INDEX IF NOT EXISTS idx_ki_source ON knowledge_items(source_type, source_id);
CREATE INDEX IF NOT EXISTS idx_ki_created ON knowledge_items(created_at);

-- research_topics
-- CRR table (synced): PK must be NOT NULL per CRR rules; status values are
-- enforced by the writers, not a CHECK.
CREATE TABLE IF NOT EXISTS research_topics (
    id TEXT PRIMARY KEY NOT NULL,
    name TEXT NOT NULL DEFAULT '',
    description TEXT,
    keywords TEXT NOT NULL DEFAULT '[]',
    status TEXT NOT NULL DEFAULT 'active',
    created_at TEXT NOT NULL DEFAULT '',
    updated_at TEXT NOT NULL DEFAULT ''
);

-- research_sources
-- CRR table (synced): no FK and no CHECK constraints per CRR rules — the
-- topic cascade is explicit in commands/research.rs::research_delete_topic,
-- and source_type/status values are enforced by the writers.
CREATE TABLE IF NOT EXISTS research_sources (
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
    -- LLM relevance assessment (NULL = not scored): 0-10 score + one-line reason.
    relevance_score INTEGER,
    relevance_reason TEXT,
    discovered_at TEXT NOT NULL DEFAULT '',
    processed_at TEXT
);
CREATE INDEX IF NOT EXISTS idx_rs_topic ON research_sources(topic_id);
CREATE INDEX IF NOT EXISTS idx_rs_status ON research_sources(status);

-- system_events
CREATE TABLE IF NOT EXISTS system_events (
    id TEXT PRIMARY KEY,
    event_type TEXT NOT NULL,
    level TEXT NOT NULL DEFAULT 'info',
    message TEXT NOT NULL,
    metadata TEXT NOT NULL DEFAULT '{}',
    created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_se_type ON system_events(event_type);
CREATE INDEX IF NOT EXISTS idx_se_created ON system_events(created_at);

-- file_bookmarks
CREATE TABLE IF NOT EXISTS file_bookmarks (
    id TEXT PRIMARY KEY NOT NULL,
    name TEXT NOT NULL DEFAULT '',
    path TEXT NOT NULL DEFAULT '',
    created_at TEXT NOT NULL DEFAULT ''
);

-- bookmarks: user-saved routes / pages
CREATE TABLE IF NOT EXISTS bookmarks (
    id TEXT PRIMARY KEY NOT NULL,
    title TEXT NOT NULL DEFAULT '',
    route TEXT NOT NULL DEFAULT '',
    params_json TEXT NOT NULL DEFAULT '{}',
    created_at TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_bookmarks_route ON bookmarks(route);

-- FTS5 virtual tables
CREATE VIRTUAL TABLE IF NOT EXISTS papers_fts USING fts5(
    title, abstract, keywords,
    content='papers', content_rowid='rowid'
);
CREATE VIRTUAL TABLE IF NOT EXISTS notes_fts USING fts5(
    title, content_plain,
    content='notes', content_rowid='rowid'
);
CREATE VIRTUAL TABLE IF NOT EXISTS chunks_fts USING fts5(
    content,
    tokenize='trigram',
    content='chunks', content_rowid='rowid'
);
-- content_rowid must be the INTEGER rowid column of the content table: a TEXT
-- column here makes FTS5 read a string as a row id, and any rebuild or delete
-- then fails with SQLITE_CORRUPT_VTAB ("database disk image is malformed").
CREATE VIRTUAL TABLE IF NOT EXISTS chunks_fts_bi USING fts5(
    search_text,
    tokenize='unicode61',
    content='chunks', content_rowid='rowid'
);
CREATE VIRTUAL TABLE IF NOT EXISTS knowledge_items_fts USING fts5(
    title, content,
    content='knowledge_items', content_rowid='rowid'
);

-- FTS sync triggers (keep the external-content indexes in sync)
CREATE TRIGGER IF NOT EXISTS papers_fts_ai AFTER INSERT ON papers BEGIN
  INSERT INTO papers_fts(rowid, title, abstract, keywords) VALUES (new.rowid, new.title, new.abstract, new.keywords);
END;
CREATE TRIGGER IF NOT EXISTS papers_fts_ad AFTER DELETE ON papers BEGIN
  INSERT INTO papers_fts(papers_fts, rowid, title, abstract, keywords) VALUES('delete', old.rowid, old.title, old.abstract, old.keywords);
END;
CREATE TRIGGER IF NOT EXISTS papers_fts_au AFTER UPDATE ON papers BEGIN
  INSERT INTO papers_fts(papers_fts, rowid, title, abstract, keywords) VALUES('delete', old.rowid, old.title, old.abstract, old.keywords);
  INSERT INTO papers_fts(rowid, title, abstract, keywords) VALUES (new.rowid, new.title, new.abstract, new.keywords);
END;

CREATE TRIGGER IF NOT EXISTS notes_fts_ai AFTER INSERT ON notes BEGIN
  INSERT INTO notes_fts(rowid, title, content_plain) VALUES (new.rowid, new.title, new.content_plain);
END;
CREATE TRIGGER IF NOT EXISTS notes_fts_ad AFTER DELETE ON notes BEGIN
  INSERT INTO notes_fts(notes_fts, rowid, title, content_plain) VALUES('delete', old.rowid, old.title, old.content_plain);
END;
CREATE TRIGGER IF NOT EXISTS notes_fts_au AFTER UPDATE ON notes BEGIN
  INSERT INTO notes_fts(notes_fts, rowid, title, content_plain) VALUES('delete', old.rowid, old.title, old.content_plain);
  INSERT INTO notes_fts(rowid, title, content_plain) VALUES (new.rowid, new.title, new.content_plain);
END;

CREATE TRIGGER IF NOT EXISTS chunks_fts_ai AFTER INSERT ON chunks BEGIN
  INSERT INTO chunks_fts(rowid, content) VALUES (new.rowid, new.content);
END;
CREATE TRIGGER IF NOT EXISTS chunks_fts_ad AFTER DELETE ON chunks BEGIN
  INSERT INTO chunks_fts(chunks_fts, rowid, content) VALUES('delete', old.rowid, old.content);
END;
CREATE TRIGGER IF NOT EXISTS chunks_fts_au AFTER UPDATE ON chunks BEGIN
  INSERT INTO chunks_fts(chunks_fts, rowid, content) VALUES('delete', old.rowid, old.content);
  INSERT INTO chunks_fts(rowid, content) VALUES (new.rowid, new.content);
END;

CREATE TRIGGER IF NOT EXISTS chunks_fts_bi_ai AFTER INSERT ON chunks BEGIN
  INSERT INTO chunks_fts_bi(rowid, search_text) VALUES (new.rowid, new.search_text);
END;
CREATE TRIGGER IF NOT EXISTS chunks_fts_bi_ad AFTER DELETE ON chunks BEGIN
  INSERT INTO chunks_fts_bi(chunks_fts_bi, rowid, search_text) VALUES('delete', old.rowid, old.search_text);
END;
CREATE TRIGGER IF NOT EXISTS chunks_fts_bi_au AFTER UPDATE ON chunks BEGIN
  INSERT INTO chunks_fts_bi(chunks_fts_bi, rowid, search_text) VALUES('delete', old.rowid, old.search_text);
  INSERT INTO chunks_fts_bi(rowid, search_text) VALUES (new.rowid, new.search_text);
END;

CREATE TRIGGER IF NOT EXISTS knowledge_items_fts_ai AFTER INSERT ON knowledge_items BEGIN
  INSERT INTO knowledge_items_fts(rowid, title, content) VALUES (new.rowid, new.title, new.content);
END;
CREATE TRIGGER IF NOT EXISTS knowledge_items_fts_ad AFTER DELETE ON knowledge_items BEGIN
  INSERT INTO knowledge_items_fts(knowledge_items_fts, rowid, title, content) VALUES('delete', old.rowid, old.title, old.content);
END;
CREATE TRIGGER IF NOT EXISTS knowledge_items_fts_au AFTER UPDATE ON knowledge_items BEGIN
  INSERT INTO knowledge_items_fts(knowledge_items_fts, rowid, title, content) VALUES('delete', old.rowid, old.title, old.content);
  INSERT INTO knowledge_items_fts(rowid, title, content) VALUES (new.rowid, new.title, new.content);
END;

-- cron_jobs: scheduled agent prompts
CREATE TABLE IF NOT EXISTS cron_jobs (
    id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL REFERENCES chat_sessions(id) ON DELETE CASCADE,
    cron TEXT NOT NULL,
    prompt TEXT NOT NULL,
    recurring INTEGER DEFAULT 1,
    enabled INTEGER DEFAULT 1,
    last_fired TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_cron_jobs_session ON cron_jobs(session_id);

-- sync_outbox: encrypted changesets awaiting delivery to a peer (mailbox fallback)
CREATE TABLE IF NOT EXISTS sync_outbox (
    id TEXT PRIMARY KEY,
    to_device_id TEXT NOT NULL,
    ciphertext TEXT NOT NULL,
    nonce TEXT NOT NULL,
    ttl_seconds INTEGER NOT NULL,
    created_at TEXT NOT NULL,
    retry_count INTEGER DEFAULT 0,
    message_id TEXT,
    -- Troubleshooting metadata for the "待投递" UI. The payload stays
    -- encrypted; these are summaries captured at enqueue time.
    kind TEXT NOT NULL DEFAULT 'changeset',
    summary TEXT,
    last_error TEXT,
    last_attempt_at TEXT
);
CREATE INDEX IF NOT EXISTS idx_sync_outbox_peer ON sync_outbox(to_device_id);

-- AI 表格列 / 文献分类 / 综述：与 CORE_SYNC_TABLES 同步集对齐（含后续迁移新增列的最终形态）
CREATE TABLE IF NOT EXISTS ai_table_cells (
    paper_id TEXT NOT NULL,
    column_key TEXT NOT NULL,
    value TEXT NOT NULL DEFAULT '',
    status TEXT NOT NULL DEFAULT 'done',
    edited INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL DEFAULT '',
    updated_at TEXT NOT NULL DEFAULT '',
    meta_json TEXT NOT NULL DEFAULT '{}',
    PRIMARY KEY (paper_id, column_key)
);
CREATE TABLE IF NOT EXISTS ai_table_term_cache (
    column_key TEXT PRIMARY KEY NOT NULL,
    terms_json TEXT NOT NULL DEFAULT '[]',
    source TEXT NOT NULL DEFAULT 'ai',
    updated_at TEXT NOT NULL DEFAULT ''
);
CREATE TABLE IF NOT EXISTS ai_table_cell_evidence (
    paper_id TEXT NOT NULL,
    column_key TEXT NOT NULL,
    refs_json TEXT NOT NULL DEFAULT '[]',
    updated_at TEXT NOT NULL DEFAULT '',
    PRIMARY KEY (paper_id, column_key)
);
CREATE TABLE IF NOT EXISTS ai_table_presets (
    id TEXT PRIMARY KEY NOT NULL,
    name TEXT NOT NULL DEFAULT '',
    columns_json TEXT NOT NULL DEFAULT '[]',
    created_at TEXT NOT NULL DEFAULT '',
    updated_at TEXT NOT NULL DEFAULT ''
);
CREATE TABLE IF NOT EXISTS ai_classify_runs (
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
    threshold REAL NOT NULL DEFAULT 0.75,
    two_level INTEGER NOT NULL DEFAULT 0,
    skip_existing INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL DEFAULT '',
    applied_at TEXT,
    undone_at TEXT
);
CREATE TABLE IF NOT EXISTS ai_classify_items (
    run_id TEXT NOT NULL,
    paper_id TEXT NOT NULL,
    group_name TEXT NOT NULL DEFAULT '',
    confidence REAL NOT NULL DEFAULT 0,
    reason TEXT NOT NULL DEFAULT '',
    status TEXT NOT NULL DEFAULT 'proposed',
    edited INTEGER NOT NULL DEFAULT 0,
    labels_json TEXT NOT NULL DEFAULT '[]',
    created_at TEXT NOT NULL DEFAULT '',
    PRIMARY KEY (run_id, paper_id)
);
CREATE TABLE IF NOT EXISTS ai_classify_applied (
    run_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    target_id TEXT NOT NULL,
    target_name TEXT NOT NULL DEFAULT '',
    paper_id TEXT NOT NULL DEFAULT '',
    created_new INTEGER NOT NULL DEFAULT 0,
    link_created INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (run_id, kind, target_id, paper_id)
);
CREATE TABLE IF NOT EXISTS ai_classify_rules (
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
);
CREATE TABLE IF NOT EXISTS ai_classify_vocab (
    id TEXT PRIMARY KEY NOT NULL,
    dimension TEXT NOT NULL DEFAULT '',
    target TEXT NOT NULL DEFAULT '',
    path TEXT NOT NULL DEFAULT '',
    status TEXT NOT NULL DEFAULT 'staged',
    source TEXT NOT NULL DEFAULT 'ai',
    created_at TEXT NOT NULL DEFAULT '',
    updated_at TEXT NOT NULL DEFAULT ''
);
CREATE TABLE IF NOT EXISTS review_runs (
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
);
CREATE TABLE IF NOT EXISTS review_paper_cards (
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
);
CREATE INDEX IF NOT EXISTS idx_review_cards_cache ON review_paper_cards(paper_id, cache_key, status);
CREATE TABLE IF NOT EXISTS review_sections (
    run_id TEXT NOT NULL,
    section_index INTEGER NOT NULL,
    plan_json TEXT NOT NULL DEFAULT '{}',
    status TEXT NOT NULL DEFAULT 'pending',
    raw_markdown TEXT NOT NULL DEFAULT '',
    attempts INTEGER NOT NULL DEFAULT 0,
    error TEXT,
    updated_at TEXT NOT NULL DEFAULT '',
    PRIMARY KEY (run_id, section_index)
);

-- 远程接入配对/授权（OPTIONAL_SYNC_TABLES 成员，测试注册用）
CREATE TABLE IF NOT EXISTS remote_chats (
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
);

-- 远程入站消息跨设备去重（OPTIONAL_SYNC_TABLES 成员，测试注册用）
CREATE TABLE IF NOT EXISTS remote_msg_ids (
    id TEXT NOT NULL DEFAULT '',
    ts TEXT NOT NULL DEFAULT '',
    PRIMARY KEY (id)
);

-- Durable inbound turn ledger (replay/crash safety). States:
-- running | done | failed.
CREATE TABLE IF NOT EXISTS remote_inbound (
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
);

-- One durable turn per batch (sorted inbound ledger ids).
CREATE TABLE IF NOT EXISTS remote_turns (
    turn_key TEXT NOT NULL DEFAULT '',
    channel TEXT NOT NULL DEFAULT '',
    chat_id TEXT NOT NULL DEFAULT '',
    msg_ids TEXT NOT NULL DEFAULT '',
    state TEXT NOT NULL DEFAULT 'running',
    claimed_at TEXT NOT NULL DEFAULT '',
    updated_at TEXT NOT NULL DEFAULT '',
    PRIMARY KEY (turn_key)
);

-- Inbound remote files: bytes in blobs/<hash>.<ext>, this is the synced
-- device-independent reference + extracted text.
CREATE TABLE IF NOT EXISTS remote_artifacts (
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
);

-- Single-writer lease per remote channel; cursor is the latest checkpoint.
CREATE TABLE IF NOT EXISTS remote_channel_lease (
    channel TEXT NOT NULL DEFAULT '',
    owner_device_id TEXT NOT NULL DEFAULT '',
    owner_name TEXT NOT NULL DEFAULT '',
    epoch INTEGER NOT NULL DEFAULT 0,
    cursor TEXT NOT NULL DEFAULT '',
    state_epoch INTEGER NOT NULL DEFAULT 0,
    updated_at TEXT NOT NULL DEFAULT '',
    expires_at TEXT NOT NULL DEFAULT '',
    PRIMARY KEY (channel)
);

-- Persistent translation batch jobs (task-center restoration)
CREATE TABLE IF NOT EXISTS translation_jobs (
    request_id TEXT PRIMARY KEY NOT NULL,
    paper_id TEXT NOT NULL DEFAULT '',
    title TEXT NOT NULL DEFAULT '',
    target_lang TEXT NOT NULL DEFAULT '',
    total INTEGER NOT NULL DEFAULT 0,
    done INTEGER NOT NULL DEFAULT 0,
    failed INTEGER NOT NULL DEFAULT 0,
    status TEXT NOT NULL DEFAULT 'running',
    kind TEXT NOT NULL DEFAULT 'text',
    items_json TEXT NOT NULL DEFAULT '[]',
    created_at TEXT NOT NULL DEFAULT '',
    updated_at TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_translation_jobs_paper ON translation_jobs(paper_id);

CREATE TABLE IF NOT EXISTS translation_job_items (
    request_id TEXT NOT NULL,
    item_key TEXT NOT NULL,
    source_text TEXT NOT NULL DEFAULT '',
    translated_text TEXT NOT NULL DEFAULT '',
    status TEXT NOT NULL DEFAULT 'pending',
    error TEXT NOT NULL DEFAULT '',
    updated_at TEXT NOT NULL DEFAULT '',
    PRIMARY KEY (request_id, item_key)
);
