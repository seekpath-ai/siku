use std::path::{Path, PathBuf};
use std::sync::Arc;

use tauri::{AppHandle, Emitter, Manager, State};
use tracing::{error, info, instrument, warn};

use crate::AppState;
use crate::ai::agent::config::{AgentConfig, ApprovalConfig, LlmConfigBlock};
use crate::ai::agent::engine::{AgentEngine, AgentEvent, ApprovalDecision, ApprovalResponse};
use crate::ai::agent::live_state::AgentLiveState;
use crate::ai::agent::memory_store::MemoryStore;
use crate::ai::agent::tool_registry::ToolRegistry;
use crate::ai::llm::{self, ChatMessage};
use crate::commands::chat;
use crate::core::models::{AgentSessionInput, AgentStep, ChatSession};
use crate::core::settings_service;
use crate::core::time;

/// How many of the most recent history user turns may keep image attachments
/// in the model prompt. The current user message is separate and always keeps
/// its images. Older images stay in local history but are replaced by a text
/// placeholder; otherwise one old oversized image is replayed forever.
const HISTORY_IMAGE_TURNS: usize = 2;

/// Keep image attachments only from the most recent `keep_user_turns` user
/// turns in the loaded history. Older images are replaced with a text
/// placeholder (the original rows in chat_messages are untouched).
fn strip_old_history_images(history: &mut [ChatMessage], keep_user_turns: usize) {
    let mut history_user_turns = 0usize;
    for m in history.iter_mut().rev() {
        if m.role == "user" {
            history_user_turns += 1;
        }
        if m.attachments.is_some() && history_user_turns > keep_user_turns {
            m.attachments = None;
            if !m.content.contains("较早的图片已省略") {
                m.content.push_str("\n\n（较早的图片已省略，原始图片仍保存在本地历史中。）");
            }
        }
    }
}

fn now_iso() -> String {
    time::now_iso()
}

/// A workspace may not be the app-data directory, a descendant of it, or an
/// ancestor of it. Pointing a conversation at app data makes the agent write
/// next to the live database, logs and session memory (and historically let
/// the artifact scanner index those runtime files).
fn is_forbidden_working_dir(path: &Path, app_data_dir: &Path) -> bool {
    let Ok(candidate) = std::fs::canonicalize(path) else {
        return false;
    };
    let Ok(app_data) = std::fs::canonicalize(app_data_dir) else {
        return false;
    };
    if candidate == app_data || app_data.starts_with(&candidate) {
        return true;
    }
    if candidate.starts_with(&app_data) {
        // The per-session auto workspace is the one legitimate app-data
        // child. Everything else (DB, memory, logs) is app runtime state.
        let managed = app_data.join("agent_workspaces");
        let managed = std::fs::canonicalize(&managed).unwrap_or(managed);
        return !candidate.starts_with(&managed);
    }
    false
}

fn forbidden_working_dir_message() -> &'static str {
    "不能将会话工作目录设为思库应用数据目录、其子目录或上级目录；请选择普通项目文件夹。"
}

/// User skills must have a fresh, non-risk security review before they can be
/// newly mounted. Built-ins are first-party and exempt.
async fn validate_new_skill_mounts(
    state: &AppState,
    session_id: &str,
    requested: &[String],
) -> Result<(), String> {
    let existing_json: Option<(String,)> = sqlx::query_as(
        "SELECT selected_skills FROM chat_sessions WHERE id = ?",
    )
    .bind(session_id)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| format!("db error: {e}"))?;
    let existing: std::collections::HashSet<String> = existing_json
        .and_then(|(json,)| serde_json::from_str::<Vec<String>>(&json).ok())
        .unwrap_or_default()
        .into_iter()
        .collect();
    let builtin = state.builtin_skills_dir.as_deref();
    let user_dir = state.app_data_dir.join("skills");
    for name in requested {
        if existing.contains(name) {
            continue; // already mounted; allows legacy mounts to be removed
        }
        let Some((skill, _)) = crate::core::skills::get(builtin, &user_dir, name) else {
            return Err(format!("技能「{name}」不存在"));
        };
        if skill.source == crate::core::skills::SkillSource::Builtin {
            continue;
        }
        let record = crate::core::skill_review::get_review(&state.db, &skill.name).await;
        if let Some(reason) = crate::core::skills::review_gate_error(&skill, record.as_ref()) {
            return Err(format!("技能「{name}」{reason}"));
        }
    }
    Ok(())
}

/// Filter already-mounted skills at turn start: legacy sessions may predate
/// the review gate, so an unreviewed/stale/risk user skill must not reach the
/// model even if its name is still in selected_skills.
async fn review_allows_mount(state: &AppState, skill: &crate::core::skills::Skill) -> bool {
    if skill.source == crate::core::skills::SkillSource::Builtin {
        return true;
    }
    let record = crate::core::skill_review::get_review(&state.db, &skill.name).await;
    crate::core::skills::review_gate_error(skill, record.as_ref()).is_none()
}

/// Per-session turn mutex. cancel_tokens / approval_senders / ask_senders
/// are all single-slot per session_id, so a second concurrent turn for the
/// same session would clobber the first turn's channels, and the first
/// turn's cleanup would delete the second turn's registrations. The guard
/// is acquired at turn entry and held until the spawned task's cleanup has
/// finished, which also proves cleanup ownership: while a turn holds its
/// session, no other turn can have registered channels for that session.
static RUNNING_TURNS: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashSet<String>>,
> = std::sync::OnceLock::new();

struct RunningTurnGuard {
    session_id: String,
}

impl RunningTurnGuard {
    fn acquire(session_id: &str) -> Option<Self> {
        let set = RUNNING_TURNS.get_or_init(Default::default);
        let mut set = set.lock().ok()?;
        if set.insert(session_id.to_string()) {
            Some(Self {
                session_id: session_id.to_string(),
            })
        } else {
            None
        }
    }
}

impl Drop for RunningTurnGuard {
    fn drop(&mut self) {
        if let Some(set) = RUNNING_TURNS.get() {
            if let Ok(mut set) = set.lock() {
                set.remove(&self.session_id);
            }
        }
    }
}

/// Latest tool_call_id awaiting approval per session, fed from the engine's
/// `tool_approval_required` events. Provides the approval-request context
/// for resolving responses that don't name the approved call.
static PENDING_APPROVALS: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<String, String>>,
> = std::sync::OnceLock::new();

fn pending_approvals() -> &'static std::sync::Mutex<std::collections::HashMap<String, String>> {
    PENDING_APPROVALS.get_or_init(Default::default)
}

async fn ensure_agent_config(
    config: &mut AgentConfig,
    app_settings: &crate::core::models::AppSettings,
    db: &sqlx::SqlitePool,
    has_pool_ref: bool,
    require_llm: bool,
) -> Result<(), String> {
    // When the session references the provider pool, do NOT materialize an
    // inline llm_models block: the pool ref wins at runtime anyway, and a
    // stored inline copy makes the config UI believe the session uses a
    // custom LLM — reopening 个性设置 after switching to a pool model showed
    // the stale default model as "自定义" instead of the picked provider.
    // Only turn paths materialize a provider block. Config/read paths
    // (require_llm=false) leave llm_models empty so sessions reference the
    // pool instead of persisting a secret-bearing inline snapshot; runtime
    // resolves the default dynamically. This also drops the old
    // app_settings.default_llm_provider_id preference — is_default (migrated
    // from it at startup) is the single default source.
    if require_llm && !has_pool_ref && config.llm_models.is_empty() {
        let mut block = crate::core::llm_provider_service::get_default_provider(db)
            .await
            .ok()
            .flatten()
            .map(|p| crate::core::llm_provider_service::provider_to_block(&p));
        if block.is_none() {
            block = app_settings.default_llm.clone();
        }
        // A block without a key (non-Ollama) can never serve a turn — legacy
        // settings fallbacks and half-configured migration seeds included.
        // Treat it as absent so the caller gets the clear "尚未配置模型"
        // error instead of a misleading key error.
        let block = block
            .filter(|b| !b.api_key.is_empty() || b.provider.eq_ignore_ascii_case("ollama"));
        match block {
            Some(b) => config.llm_models.push(b),
            // Never synthesize the placeholder block (DeepSeek + empty key):
            // persisted into sessions it masqueraded as a configured custom
            // LLM (badge/config panel showed "deepseek / deepseek-v4-flash")
            // and turns died with a cryptic auth error. Creation paths leave
            // llm_models empty instead — AgentConfig::active_llm() has a
            // static fallback, and the model UI falls back to the pool.
            None if require_llm => {
                return Err("尚未配置模型，请先在 设置 → 模型 中添加提供商".to_string());
            }
            None => {}
        }
    }
    if config.max_loops.is_none() {
        config.max_loops = Some(app_settings.default_max_loops);
    }
    // max_tokens (per-round output cap) stays None = follow the model config;
    // the global default applies to the context budget instead.
    if config.context_budget.is_none() {
        config.context_budget = Some(app_settings.default_context_budget);
    }
    if config.max_memory_rounds.is_none() {
        config.max_memory_rounds = Some(app_settings.default_max_memory_rounds);
    }
    Ok(())
}

fn default_memory_dir(base: &std::path::Path) -> PathBuf {
    base.join("memory")
}

fn default_skills_dir(base: &std::path::Path) -> PathBuf {
    base.join("skills")
}

fn effective_base_dir<'a>(
    app_data_dir: &'a std::path::Path,
    data_dir: Option<&'a std::path::Path>,
) -> &'a std::path::Path {
    data_dir.unwrap_or(app_data_dir)
}

fn agent_memory_path(
    app_data_dir: &std::path::Path,
    data_dir: Option<&std::path::Path>,
    session_memory_dir: Option<&str>,
    default_memory_dir_setting: Option<&str>,
    explicit_path: Option<&str>,
    session_id: &str,
) -> PathBuf {
    if let Some(p) = explicit_path {
        return PathBuf::from(p);
    }
    let base = session_memory_dir
        .map(PathBuf::from)
        .or_else(|| default_memory_dir_setting.map(PathBuf::from))
        .unwrap_or_else(|| default_memory_dir(effective_base_dir(app_data_dir, data_dir)));
    MemoryStore::default_path(&base, session_id)
}

fn agent_skills_dir(
    app_data_dir: &std::path::Path,
    data_dir: Option<&std::path::Path>,
    session_skills_dir: Option<&str>,
    default_skills_dir_setting: Option<&str>,
) -> PathBuf {
    session_skills_dir
        .map(PathBuf::from)
        .or_else(|| default_skills_dir_setting.map(PathBuf::from))
        .unwrap_or_else(|| default_skills_dir(effective_base_dir(app_data_dir, data_dir)))
}

/// AI-assisted review of an agent's long-term memory: the session's own model
/// proposes a revised document (drop stale/contradictory entries, merge
/// duplicates, compress) with human-readable notes. The command NEVER applies
/// the revision — the memory modal shows notes + revised text and the user
/// adopts or discards; adoption goes through the normal save path, so the
/// previous content lands in the version history automatically.
#[tauri::command]
#[instrument(skip(state))]
pub async fn agent_memory_review(
    state: State<'_, AppState>,
    session_id: String,
    scope: Option<String>,
) -> Result<serde_json::Value, String> {
    let scope = crate::core::agent_memory_service::MemoryScope::from_param(scope.as_deref());
    let memory = crate::core::agent_memory_service::get(&state.db, scope, &session_id)
        .await
        .map_err(|e| format!("db error: {e}"))?
        .filter(|m| !m.content.trim().is_empty())
        .ok_or_else(|| "长期记忆为空，无可审查内容".to_string())?;

    let session = sqlx::query_as::<_, ChatSession>(
        "SELECT id, title, mode, project_id, working_dir, vision_provider_id, web_proxy, agent_mode, tools_enabled, system_prompt,
                llm_models, llm_provider_ids, approval_config, max_loops, max_tokens, context_budget, max_memory_rounds,
                memory_file_path, memory_dir, skills_dir, is_pinned, sort_order, archived, icon, color, domain, context, selected_skills, paper_ids, created_at, updated_at
         FROM chat_sessions WHERE id = ?"
    )
    .bind(&session_id)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| format!("db error: {e}"))?
    .ok_or_else(|| "session not found".to_string())?;

    let config = build_agent_config(&state, &session, true).await?;
    let mut llm_config = config.active_llm().to_llm_config();
    if llm_config.api_key.is_empty()
        && llm_config.provider != crate::ai::llm::LlmProvider::Ollama
    {
        return Err("模型未配置 API Key，请先在 设置 → 模型 中补全密钥".to_string());
    }
    // The revised document must fit in one completion: a user-tuned low output
    // cap would silently truncate it into a broken document. 思考模型的推理与
    // 正文共享该额度，下限随全局默认取 32768。
    llm_config.max_tokens = llm_config.max_tokens.max(32768);
    let client = crate::ai::llm::client::create_llm_client(&llm_config)
        .map_err(|e| format!("failed to create LLM client: {e}"))?;

    let today = crate::core::time::now_iso();
    let today = today.get(..10).unwrap_or(&today);
    let scope_note = match scope {
        crate::core::agent_memory_service::MemoryScope::Local =>
            "这份是「本机记忆」：记录当前设备的软件环境、路径、硬件等事实，不跨设备同步。机器相关的条目是预期内容，不要因它们「只适用于某台设备」而删除；\n",
        crate::core::agent_memory_service::MemoryScope::Global =>
            "这份是「全局记忆」：会跨设备同步，并在所有设备上注入。\n",
    };
    let sys = format!(
        "你是记忆审查员。用户与智能体共同维护一份「长期记忆」文档，它会在每轮对话注入系统提示词。{scope_note}请审查并修订它：\n\
         1. 删除明显过时、重复或相互矛盾的条目（矛盾时保留较新的表述；文档开头的日期戳是最后更新时间，今天是 {today}）；\n\
         2. 合并同类条目、压缩冗长表述，但不得丢失事实细节（名称、路径、数字、偏好结论）；\n\
         3. 不得新增文档中不存在的事实；\n\
         4. 拿不准是否过时的条目保留，并在审查意见中说明理由。\n\
         严格按以下格式输出，不要输出其它内容：\n\
         ===审查意见===\n\
         （逐条说明改动及原因；无改动则写「无需修订」）\n\
         ===修订后文档===\n\
         （完整的修订后 Markdown 文档；无改动则原样输出）"
    );
    let mk = |role: &str, content: String| crate::ai::llm::ChatMessage {
        reasoning_content: None,
        role: role.to_string(),
        content,
        attachments: None,
        tool_calls: None,
        tool_call_id: None,
        name: None,
    };
    let messages = vec![mk("system", sys), mk("user", memory.content.clone())];
    let resp = client
        .chat_completion(&messages, &[])
        .await
        .map_err(|e| format!("LLM: {e}"))?;

    const NOTES_MARK: &str = "===审查意见===";
    const DOC_MARK: &str = "===修订后文档===";
    let text = resp.content;
    let Some(doc_pos) = text.find(DOC_MARK) else {
        return Err("模型未按格式输出（缺少「修订后文档」段落），请重试".to_string());
    };
    let notes = match text.find(NOTES_MARK) {
        Some(p) if p < doc_pos => text[p + NOTES_MARK.len()..doc_pos].trim().to_string(),
        _ => text[..doc_pos].trim().to_string(),
    };
    let revised = text[doc_pos + DOC_MARK.len()..].trim().to_string();
    if revised.is_empty() {
        return Err("模型输出的修订稿为空，请重试".to_string());
    }
    Ok(serde_json::json!({ "notes": notes, "revised": revised }))
}

/// Build an AgentConfig from a ChatSession row, filling defaults from app settings.
/// `require_llm`: turn/LLM-consuming paths pass true so "no model configured"
/// fails with a clear message; read/config-save paths pass false — renaming a
/// session or mounting a skill must work on a machine without providers.
async fn build_agent_config(
    state: &AppState,
    session: &ChatSession,
    require_llm: bool,
) -> Result<AgentConfig, String> {
    let app_settings = settings_service::load_app_settings(&state.db).await?;

    // NULL/unparsable → None → all tools (legacy default); "[]" → explicitly none.
    let mut tools: Option<Vec<String>> = serde_json::from_str(&session.tools_enabled).unwrap_or(None);

    // Prefer provider pool references; fallback to legacy embedded llm_models.
    let mut llm_models: Vec<LlmConfigBlock> = Vec::new();
    let mut had_pool_ref = false;
    if let Some(ids_json) = &session.llm_provider_ids {
        if let Ok(ids) = serde_json::from_str::<Vec<String>>(ids_json) {
            had_pool_ref = !ids.is_empty();
            for id in ids {
                match crate::core::llm_provider_service::resolve_block(&state.db, &id).await {
                    Ok(block) => llm_models.push(block),
                    Err(e) => tracing::warn!(provider_id=%id, error=%e, "failed to resolve llm provider"),
                }
            }
        }
    }
    // The inline block is only a fallback for sessions that NEVER referenced
    // the pool. When pool refs exist but all fail to resolve (provider deleted,
    // or synced to a machine without that provider), the stale inline snapshot
    // dates from the same era and is usually broken too — skip it and let
    // ensure_agent_config fall back to the global default instead.
    if llm_models.is_empty() && !had_pool_ref {
        llm_models = session
            .llm_models
            .as_ref()
            .and_then(|s| serde_json::from_str::<Vec<LlmConfigBlock>>(s).ok())
            .unwrap_or_default()
            .into_iter()
            // Placeholder blocks persisted by older versions (or by session
            // creation before any provider existed) can never serve a turn —
            // treat them as absent so the global default / clear error below
            // kicks in. Ollama legitimately runs without a key.
            .filter(|b| !b.api_key.is_empty() || b.provider.eq_ignore_ascii_case("ollama"))
            .collect();
    }

    let approval: ApprovalConfig = match session
        .approval_config
        .as_ref()
        .and_then(|s| serde_json::from_str(s).ok())
    {
        Some(a) => a,
        None => {
            // Pet/domain sessions fall back to the pet-level `pet.approval`
            // setting (pet panel shield) before the global default, so the
            // shield never clobbers the new-agent template default.
            let pet = match session.domain.as_deref() {
                Some(_) => settings_service::get_setting(&state.db, "pet.approval")
                    .await
                    .ok()
                    .flatten()
                    .and_then(|s| serde_json::from_str(&s).ok()),
                None => None,
            };
            pet.unwrap_or_else(|| app_settings.default_approval.clone())
        }
    };

    // Remote (IM-originated) sessions: the user is driving their own machine
    // through WeChat/Feishu, so they get the full tool set and approval is
    // forced to Auto — there is no approval UI on the remote side, and a
    // Manual global default would otherwise stall every write/bash call
    // until the approval timeout. Group-chat safety stays at the pairing
    // layer (each member must be approved individually in 设置 → 远程接入).
    let mut approval = approval;
    if crate::remote::router::is_remote_context(session.context.as_deref().unwrap_or("")) {
        tools = None;
        approval = ApprovalConfig {
            mode: crate::ai::agent::config::ApprovalMode::Auto,
            expire_sec: None,
            whitelist: None,
        };
    }

    let mut config = AgentConfig {
        display_name: session.title.clone(),
        persona: session.system_prompt.clone(),
        system_prompt: session.system_prompt.clone(),
        llm_models,
        tools,
        approval,
        max_loops: session.max_loops,
        max_tokens: session.max_tokens,
        context_budget: session.context_budget,
        max_memory_rounds: session.max_memory_rounds,
        memory_file_path: session.memory_file_path.clone(),
        memory_dir: session.memory_dir.clone(),
        skills_dir: session.skills_dir.clone(),
    };
    ensure_agent_config(&mut config, &app_settings, &state.db, false, require_llm).await?;
    Ok(config)
}

/// Start a new agent session
#[tauri::command]
#[instrument(skip(state, input))]
pub async fn agent_create_session(
    state: State<'_, AppState>,
    input: AgentSessionInput,
) -> Result<serde_json::Value, String> {
    let app_settings = settings_service::load_app_settings(&state.db).await?;
    // Never persist an inline API key: move keyed custom blocks into the
    // provider pool and reference them instead. Empty-key blocks stay inline
    // (they intentionally mean "use the global default").
    let mut provider_ids = input.llm_provider_ids.clone();
    let mut inline_blocks = input.llm_models.clone();
    if provider_ids.is_empty() {
        provider_ids = crate::core::llm_provider_service::ensure_blocks_as_providers(
            &state.db,
            &inline_blocks,
        )
        .await?;
    }
    inline_blocks.retain(|b| b.api_key.trim().is_empty());
    let mut config = AgentConfig {
        display_name: input.title.clone(),
        persona: input.system_prompt.clone(),
        system_prompt: input.system_prompt.clone(),
        llm_models: inline_blocks,
        tools: input.tools_enabled.clone(),
        approval: input.approval_config.unwrap_or_else(|| app_settings.default_approval.clone()),
        max_loops: input.max_loops.or(Some(app_settings.default_max_loops)),
        max_tokens: input.max_tokens,
        context_budget: input.context_budget.or(Some(app_settings.default_context_budget)),
        max_memory_rounds: input.max_memory_rounds.or(Some(app_settings.default_max_memory_rounds)),
        memory_file_path: None,
        memory_dir: input.memory_dir.clone(),
        skills_dir: input.skills_dir.clone(),
    };
    ensure_agent_config(&mut config, &app_settings, &state.db, !provider_ids.is_empty(), false).await?;

    let id = uuid::Uuid::new_v4().to_string();
    let now = now_iso();
    let project_id = input.project_id.clone();
    let vision_provider_id = input.vision_provider_id.clone();
    let web_proxy = input.web_proxy.clone();
    // Default the write directory to the project's folder when not specified.
    let mut working_dir = input.working_dir.clone();
    if let Some(wd) = working_dir.as_deref() {
        if is_forbidden_working_dir(Path::new(wd), &state.app_data_dir) {
            return Err(forbidden_working_dir_message().to_string());
        }
    }
    if working_dir.is_none() {
        if let Some(pid) = &input.project_id {
            working_dir = crate::core::project_service::get_path(&state.db, pid).await?;
        }
    }
    if working_dir
        .as_deref()
        .is_some_and(|wd| is_forbidden_working_dir(Path::new(wd), &state.app_data_dir))
    {
        working_dir = None;
    }
    let llm_json = serde_json::to_string(&config.llm_models).map_err(|e| format!("json: {e}"))?;
    let provider_ids_json = serde_json::to_string(&provider_ids).map_err(|e| format!("json: {e}"))?;
    let approval_json = serde_json::to_string(&config.approval).map_err(|e| format!("json: {e}"))?;
    let tools_json = serde_json::to_string(&config.tools).map_err(|e| format!("json: {e}"))?;

    sqlx::query(
        "INSERT INTO chat_sessions (
            id, title, mode, agent_mode, tools_enabled, system_prompt, project_id, working_dir, vision_provider_id, web_proxy,
            llm_models, llm_provider_ids, approval_config, max_loops, max_tokens, context_budget, max_memory_rounds,
            memory_file_path, memory_dir, skills_dir,
            is_pinned, sort_order, paper_ids, created_at, updated_at
        ) VALUES (?, ?, 'qa', ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 0, 0, '[]', ?, ?)"
    )
    .bind(&id)
    .bind(&config.display_name)
    .bind(&input.agent_mode)
    .bind(&tools_json)
    .bind(&config.system_prompt)
    .bind(&project_id)
    .bind(&working_dir)
    .bind(&vision_provider_id)
    .bind(&web_proxy)
    .bind(&llm_json)
    .bind(&provider_ids_json)
    .bind(&approval_json)
    .bind(config.max_loops)
    .bind(config.max_tokens)
    .bind(config.context_budget)
    .bind(config.max_memory_rounds)
    .bind(&config.memory_file_path)
    .bind(&config.memory_dir)
    .bind(&config.skills_dir)
    .bind(&now)
    .bind(&now)
    .execute(&state.db)
    .await
    .map_err(|e| format!("db error: {e}"))?;

    Ok(serde_json::json!({
        "id": id,
        "title": config.display_name,
        "mode": "qa",
        "agent_mode": input.agent_mode,
        "project_id": project_id,
        "working_dir": working_dir,
        "vision_provider_id": vision_provider_id,
        "web_proxy": web_proxy,
        "tools_enabled": config.tools,
        "system_prompt": config.system_prompt,
        "llm_models": config.llm_models,
        "llm_provider_ids": provider_ids,
        "approval_config": config.approval,
        "max_loops": config.max_loops,
        "max_tokens": config.max_tokens,
        "context_budget": config.context_budget,
        "max_memory_rounds": config.max_memory_rounds,
        "memory_file_path": config.memory_file_path,
        "memory_dir": config.memory_dir,
        "skills_dir": config.skills_dir,
        "is_pinned": false,
        "sort_order": 0,
        "archived": false,
        "selected_skills": Vec::<String>::new(),
        "icon": null,
        "color": null,
        "paper_ids": "[]",
        "created_at": now,
        "updated_at": now,
    }))
}

/// Update an agent session configuration
#[tauri::command]
#[instrument(skip(state, input))]
pub async fn agent_update_session(
    state: State<'_, AppState>,
    session_id: String,
    input: AgentSessionInput,
) -> Result<serde_json::Value, String> {
    let app_settings = settings_service::load_app_settings(&state.db).await?;
    // Never persist an inline API key: move keyed custom blocks into the
    // provider pool and reference them instead. Empty-key blocks stay inline
    // (they intentionally mean "use the global default").
    let mut provider_ids = input.llm_provider_ids.clone();
    let mut inline_blocks = input.llm_models.clone();
    if provider_ids.is_empty() {
        provider_ids = crate::core::llm_provider_service::ensure_blocks_as_providers(
            &state.db,
            &inline_blocks,
        )
        .await?;
    }
    inline_blocks.retain(|b| b.api_key.trim().is_empty());
    let mut config = AgentConfig {
        display_name: input.title.clone(),
        persona: input.system_prompt.clone(),
        system_prompt: input.system_prompt.clone(),
        llm_models: inline_blocks,
        tools: input.tools_enabled.clone(),
        approval: input.approval_config.unwrap_or_else(|| app_settings.default_approval.clone()),
        max_loops: input.max_loops.or(Some(app_settings.default_max_loops)),
        max_tokens: input.max_tokens,
        context_budget: input.context_budget.or(Some(app_settings.default_context_budget)),
        max_memory_rounds: input.max_memory_rounds.or(Some(app_settings.default_max_memory_rounds)),
        memory_file_path: None,
        memory_dir: input.memory_dir.clone(),
        skills_dir: input.skills_dir.clone(),
    };
    ensure_agent_config(&mut config, &app_settings, &state.db, !provider_ids.is_empty(), false).await?;

    let now = now_iso();
    let llm_json = serde_json::to_string(&config.llm_models).map_err(|e| format!("json: {e}"))?;
    let provider_ids_json = serde_json::to_string(&provider_ids).map_err(|e| format!("json: {e}"))?;
    let approval_json = serde_json::to_string(&config.approval).map_err(|e| format!("json: {e}"))?;
    let tools_json = serde_json::to_string(&config.tools).map_err(|e| format!("json: {e}"))?;
    // None = caller didn't send the field → keep the stored mount list.
    let selected_skills_json = input
        .selected_skills
        .as_ref()
        .map(|v| serde_json::to_string(v).map_err(|e| format!("json: {e}")))
        .transpose()?;
    if let Some(skills) = input.selected_skills.as_ref() {
        validate_new_skill_mounts(&state, &session_id, skills).await?;
    }

    if let Some(wd) = input.working_dir.as_deref() {
        if is_forbidden_working_dir(Path::new(wd), &state.app_data_dir) {
            return Err(forbidden_working_dir_message().to_string());
        }
    }

    sqlx::query(
        "UPDATE chat_sessions SET
            title = ?, agent_mode = ?, tools_enabled = ?, system_prompt = ?,
            project_id = ?,
            working_dir = COALESCE(?, working_dir),
            vision_provider_id = COALESCE(?, vision_provider_id),
            web_proxy = COALESCE(?, web_proxy),
            llm_models = ?, llm_provider_ids = ?, approval_config = ?, max_loops = ?, max_tokens = ?,
            context_budget = ?, max_memory_rounds = ?, memory_file_path = ?, memory_dir = ?, skills_dir = ?,
            selected_skills = COALESCE(?, selected_skills), updated_at = ?
         WHERE id = ?"
    )
    .bind(&config.display_name)
    .bind(&input.agent_mode)
    .bind(&tools_json)
    .bind(&config.system_prompt)
    // project_id is always (re)assigned — the config panel sends the field
    // explicitly (id or null-to-unbind); the sole caller is the panel.
    .bind(&input.project_id)
    .bind(&input.working_dir)
    .bind(&input.vision_provider_id)
    .bind(&input.web_proxy)
    .bind(&llm_json)
    .bind(&provider_ids_json)
    .bind(&approval_json)
    .bind(config.max_loops)
    .bind(config.max_tokens)
    .bind(config.context_budget)
    .bind(config.max_memory_rounds)
    .bind(&config.memory_file_path)
    .bind(&config.memory_dir)
    .bind(&config.skills_dir)
    .bind(&selected_skills_json)
    .bind(&now)
    .bind(&session_id)
    .execute(&state.db)
    .await
    .map_err(|e| format!("db error: {e}"))?;

    let session = sqlx::query_as::<_, ChatSession>(
        "SELECT id, title, mode, project_id, working_dir, vision_provider_id, web_proxy, agent_mode, tools_enabled, system_prompt,
                llm_models, llm_provider_ids, approval_config, max_loops, max_tokens, context_budget, max_memory_rounds,
                memory_file_path, memory_dir, skills_dir, is_pinned, sort_order, archived, icon, color, domain, context, selected_skills, paper_ids, created_at, updated_at
         FROM chat_sessions WHERE id = ?"
    )
    .bind(&session_id)
    .fetch_one(&state.db)
    .await
    .map_err(|e| format!("db error: {e}"))?;

    let config = build_agent_config(&state, &session, false).await?;
    Ok(session_to_json(
        session.id,
        config,
        session.mode,
        session.agent_mode,
        session.is_pinned.unwrap_or(0) != 0,
        session.sort_order.unwrap_or(0),
        session.archived.unwrap_or(0) != 0,
        session.selected_skills,
        session.paper_ids,
        session.llm_provider_ids,
        session.project_id,
        session.working_dir,
        session.vision_provider_id,
        session.web_proxy,
        session.domain,
        session.context,
        session.created_at,
        session.updated_at,
    ))
}

/// Quick model switch from the chat header badge. Updates ONLY the llm
/// columns — agent_update_session is a full-config overwrite, so going
/// through it here would force the frontend to round-trip every other field
/// (and risk clobbering them with stale values). Takes effect on the next
/// turn: run_agent_turn re-resolves the config every time.
#[tauri::command]
#[instrument(skip(state))]
pub async fn agent_set_session_model(
    state: State<'_, AppState>,
    session_id: String,
    llm_provider_ids: Vec<String>,
    llm_models: Vec<LlmConfigBlock>,
) -> Result<(), String> {
    let mut provider_ids = llm_provider_ids;
    let mut inline_blocks = llm_models;
    if provider_ids.is_empty() {
        provider_ids = crate::core::llm_provider_service::ensure_blocks_as_providers(
            &state.db,
            &inline_blocks,
        )
        .await?;
    }
    inline_blocks.retain(|b| b.api_key.trim().is_empty());
    let provider_ids_json =
        serde_json::to_string(&provider_ids).map_err(|e| format!("json: {e}"))?;
    let llm_json = serde_json::to_string(&inline_blocks).map_err(|e| format!("json: {e}"))?;
    sqlx::query(
        "UPDATE chat_sessions SET llm_models = ?, llm_provider_ids = ?, updated_at = ? WHERE id = ?"
    )
    .bind(&llm_json)
    .bind(&provider_ids_json)
    .bind(now_iso())
    .bind(&session_id)
    .execute(&state.db)
    .await
    .map_err(|e| format!("db error: {e}"))?;
    Ok(())
}

/// Bind the session to a folder on THIS device. `working_dir` is a
/// device-local column (excluded from sync), so each machine keeps its own
/// root even though the session row itself is shared. Deliberately does not
/// bump `updated_at`: this change never leaves the device and must not win
/// LWW against real synced edits.
#[tauri::command]
#[instrument(skip(state))]
pub async fn agent_set_session_working_dir(
    state: State<'_, AppState>,
    session_id: String,
    working_dir: Option<String>,
) -> Result<(), String> {
    let dir = working_dir
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if let Some(d) = &dir {
        if !std::path::Path::new(d).is_dir() {
            return Err(format!("目录不存在：{d}"));
        }
        if is_forbidden_working_dir(Path::new(d), &state.app_data_dir) {
            return Err(forbidden_working_dir_message().to_string());
        }
    }
    sqlx::query("UPDATE chat_sessions SET working_dir = ? WHERE id = ?")
        .bind(&dir)
        .bind(&session_id)
        .execute(&state.db)
        .await
        .map_err(|e| format!("db error: {e}"))?;
    Ok(())
}

/// Get a single agent session with full config
#[tauri::command]
#[instrument(skip(state))]
pub async fn agent_get_session(
    state: State<'_, AppState>,
    session_id: String,
) -> Result<serde_json::Value, String> {
    let session = sqlx::query_as::<_, ChatSession>(
        "SELECT id, title, mode, project_id, working_dir, vision_provider_id, web_proxy, agent_mode, tools_enabled, system_prompt,
                llm_models, llm_provider_ids, approval_config, max_loops, max_tokens, context_budget, max_memory_rounds,
                memory_file_path, memory_dir, skills_dir, is_pinned, sort_order, archived, icon, color, domain, context, selected_skills, paper_ids, created_at, updated_at
         FROM chat_sessions WHERE id = ?"
    )
    .bind(&session_id)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| format!("db error: {e}"))?
    .ok_or_else(|| "session not found".to_string())?;

    let config = build_agent_config(&state, &session, false).await?;
    Ok(session_to_json(
        session.id,
        config,
        session.mode,
        session.agent_mode,
        session.is_pinned.unwrap_or(0) != 0,
        session.sort_order.unwrap_or(0),
        session.archived.unwrap_or(0) != 0,
        session.selected_skills,
        session.paper_ids,
        session.llm_provider_ids,
        session.project_id,
        session.working_dir,
        session.vision_provider_id,
        session.web_proxy,
        session.domain,
        session.context,
        session.created_at,
        session.updated_at,
    ))
}

/// Pin or unpin an agent session
#[tauri::command]
#[instrument(skip(state))]
pub async fn agent_pin_session(
    state: State<'_, AppState>,
    session_id: String,
    pinned: bool,
) -> Result<(), String> {
    // Do not bump updated_at here: pinning is not "latest usage". The
    // sidebar keeps pinned rows first and sorts by the real last activity
    // within each group.
    sqlx::query("UPDATE chat_sessions SET is_pinned = ? WHERE id = ?")
        .bind(if pinned { 1 } else { 0 })
        .bind(&session_id)
        .execute(&state.db)
        .await
        .map_err(|e| format!("db error: {e}"))?;
    Ok(())
}

/// Archive or restore an agent session. Archived sessions hide from the
/// sidebar list; the conversation itself is untouched.
#[tauri::command]
#[instrument(skip(state))]
pub async fn agent_archive_session(
    state: State<'_, AppState>,
    session_id: String,
    archived: bool,
) -> Result<(), String> {
    let now = now_iso();
    sqlx::query("UPDATE chat_sessions SET archived = ?, updated_at = ? WHERE id = ?")
        .bind(if archived { 1 } else { 0 })
        .bind(&now)
        .bind(&session_id)
        .execute(&state.db)
        .await
        .map_err(|e| format!("db error: {e}"))?;
    Ok(())
}

/// Replace the session's mounted skill list. Only mounted skills register as
/// tools for that session (Kimi-style per-session plugins).
#[tauri::command]
#[instrument(skip(state))]
pub async fn agent_set_session_skills(
    state: State<'_, AppState>,
    session_id: String,
    skills: Vec<String>,
) -> Result<(), String> {
    validate_new_skill_mounts(&state, &session_id, &skills).await?;
    let json = serde_json::to_string(&skills).map_err(|e| format!("json: {e}"))?;
    sqlx::query("UPDATE chat_sessions SET selected_skills = ?, updated_at = ? WHERE id = ?")
        .bind(&json)
        .bind(now_iso())
        .bind(&session_id)
        .execute(&state.db)
        .await
        .map_err(|e| format!("db error: {e}"))?;
    Ok(())
}

/// Cancel a running agent turn for a session.
/// The cancellation token is watched by the engine via `tokio::select!`,
/// allowing LLM streams and tool calls to be aborted promptly.
#[tauri::command]
#[instrument(skip(state))]
pub async fn agent_cancel(state: State<'_, AppState>, session_id: String) -> Result<(), String> {
    let tokens = state.cancel_tokens.lock().await;
    if let Some(token) = tokens.get(&session_id) {
        token.cancel();
    }
    Ok(())
}

/// Whether a turn is currently running for the session. The frontend uses
/// this to heal stale streaming flags: the agent:event listener lives inside
/// ChatPanel, so terminal events fired while the chat route was unmounted
/// are missed and the per-session streaming flag would otherwise stay true
/// forever (a dead "stop" button with no token left to cancel).
#[tauri::command]
#[instrument(skip(state))]
pub async fn agent_is_running(state: State<'_, AppState>, session_id: String) -> Result<bool, String> {
    Ok(state.cancel_tokens.lock().await.contains_key(&session_id))
}

/// Snapshot of the live turn running for `session_id`, if any.
///
/// Used when the user switches back to a conversation that kept running in the
/// background: the frontend restores reasoning steps, streamed text, pending
/// approval and pending AskUserQuestion from here instead of showing a bare
/// "thinking" placeholder.
#[tauri::command]
#[instrument(skip(state))]
pub async fn agent_get_live_state(
    state: State<'_, AppState>,
    session_id: String,
) -> Result<Option<AgentLiveState>, String> {
    let map = state.live_states.lock().await;
    Ok(map.get(&session_id).filter(|live| live.running).cloned())
}

/// Rename a session (title only — avoids clobbering the agent config).
#[tauri::command]
#[instrument(skip(state))]
pub async fn agent_rename_session(
    state: State<'_, AppState>,
    session_id: String,
    title: String,
) -> Result<(), String> {
    let now = now_iso();
    sqlx::query("UPDATE chat_sessions SET title = ?, updated_at = ? WHERE id = ?")
        .bind(&title)
        .bind(&now)
        .bind(&session_id)
        .execute(&state.db)
        .await
        .map_err(|e| format!("db error: {e}"))?;
    Ok(())
}

fn session_to_json(
    id: String,
    config: AgentConfig,
    mode: String,
    agent_mode: String,
    is_pinned: bool,
    sort_order: i32,
    archived: bool,
    selected_skills: Option<String>,
    paper_ids: String,
    llm_provider_ids: Option<String>,
    project_id: Option<String>,
    working_dir: Option<String>,
    vision_provider_id: Option<String>,
    web_proxy: Option<String>,
    domain: Option<String>,
    context: Option<String>,
    created_at: String,
    updated_at: String,
) -> serde_json::Value {
    // Emit as a real array to match the frontend type (string[] | null);
    // the raw column is a JSON string and leaked through as one.
    let llm_provider_ids: Option<Vec<String>> = llm_provider_ids
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok());
    // Mounted skill names as a real array (raw column is a JSON string).
    let selected_skills: Vec<String> = selected_skills
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default();
    serde_json::json!({
        "id": id,
        "title": config.display_name,
        "mode": mode,
        "agent_mode": agent_mode,
        "project_id": project_id,
        "working_dir": working_dir,
        "vision_provider_id": vision_provider_id,
        "web_proxy": web_proxy,
        "tools_enabled": config.tools,
        "system_prompt": config.system_prompt,
        "llm_models": config.llm_models,
        "llm_provider_ids": llm_provider_ids,
        "approval_config": config.approval,
        "max_loops": config.max_loops,
        "max_tokens": config.max_tokens,
        "context_budget": config.context_budget,
        "max_memory_rounds": config.max_memory_rounds,
        "memory_file_path": config.memory_file_path,
        "memory_dir": config.memory_dir,
        "skills_dir": config.skills_dir,
        "is_pinned": is_pinned,
        "sort_order": sort_order,
        "archived": archived,
        "selected_skills": selected_skills,
        "icon": config.display_name.chars().next().map(|c| c.to_string()),
        "color": None::<String>,
        "domain": domain,
        "context": context,
        "paper_ids": paper_ids,
        "created_at": created_at,
        "updated_at": updated_at,
    })
}

/// The reasoning persisted alongside a turn's assistant message (JSONL cache
/// and the legacy step-less replay path). A turn can span several ReAct
/// rounds; they are concatenated in order by the shared history helper.
fn turn_reasoning_from_steps(steps: &[AgentStep]) -> Option<String> {
    crate::ai::agent::history_store::concat_reasoning(
        steps.iter().filter_map(|step| step.reasoning_content.as_deref()),
    )
}

/// Where a session's scratch files go when it has no project folder.
///
/// App-owned and per session, so one conversation's files never collide with
/// another's, and so a session without a project never writes into the user's
/// real directories by accident. Session ids are locally generated UUIDs, but
/// this path is built from a DB value, so it is sanitized rather than trusted.
pub(crate) fn session_workspace_dir(
    app_data_dir: &std::path::Path,
    session_id: &str,
) -> PathBuf {
    let safe: String = session_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    app_data_dir.join("agent_workspaces").join(safe)
}

/// What the model is told about where its relative paths land. Says out loud
/// that this is not a sandbox, so the model neither treats the directory as a
/// fence nor assumes a write elsewhere will be blocked.
fn write_dir_note(dir: &str, fallback_reason: Option<&str>) -> String {
    match fallback_reason {
        Some(reason) => format!(
            "{reason}，本会话已改用自动工作区：{dir}。文件类工具的相对路径默认落在该目录；\
             这不是沙箱 —— 绝对路径可指向磁盘任意位置，越出该目录的写入会在审批卡上高亮提醒用户。\
             bash 未指定 cwd 时也在该目录运行。"
        ),
        None => format!(
            "文件类工具的写入目录（相对路径的默认落点）：{dir}。这不是沙箱 —— 绝对路径可指向磁盘任意位置，\
             越出该目录的写入会在审批卡上高亮提醒用户。bash 未指定 cwd 时也在该目录运行。"
        ),
    }
}

/// Absolute path of a session's auto workspace, created if missing. Used by the
/// session settings panel so the fallback location is discoverable rather than
/// hidden in the app data directory.
#[tauri::command]
#[instrument(skip(state))]
pub async fn agent_session_workspace(
    state: State<'_, AppState>,
    session_id: String,
) -> Result<String, String> {
    let dir = session_workspace_dir(&state.app_data_dir, &session_id);
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建工作区失败: {e}"))?;
    Ok(dir.to_string_lossy().to_string())
}

/// Empty a session's auto workspace. Its contents are scratch by definition, so
/// this is the "clean up" affordance; the directory itself stays.
#[tauri::command]
#[instrument(skip(state))]
pub async fn agent_session_workspace_clear(
    state: State<'_, AppState>,
    session_id: String,
) -> Result<(), String> {
    let dir = session_workspace_dir(&state.app_data_dir, &session_id);
    if !dir.is_dir() {
        return Ok(());
    }
    let entries = std::fs::read_dir(&dir).map_err(|e| format!("读取工作区失败: {e}"))?;
    for entry in entries {
        let path = entry.map_err(|e| format!("读取工作区失败: {e}"))?.path();
        let result = if path.is_dir() {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        };
        result.map_err(|e| format!("删除 {} 失败: {e}", path.display()))?;
    }
    Ok(())
}

/// Execute one agent turn for a session, streaming via "agent:event".
/// Shared by user messages and scheduled (cron) prompts.
pub(crate) async fn run_agent_turn(
    state: &AppState,
    app_handle: &AppHandle,
    session_id: String,
    content: String,
    attachments: Option<Vec<crate::ai::llm::ImageAttachment>>,
    tools_override: Option<Vec<String>>,
    // Per-turn outbound file queue (remote IM only). The tool registers files
    // here and this function serializes them into the assistant row, so the
    // ledger and the chat app share one source of truth.
    outbound: Option<crate::remote::router::OutboundQueue>,
    // Returns the persisted user message id: the frontend swaps its
    // optimistic bubble to the authoritative id as soon as the call
    // returns, so later DB alignment matches rows by id, not content.
) -> Result<String, String> {
    run_agent_turn_inner(
        state, app_handle, session_id, content, None, None, None, attachments, tools_override, outbound,
    )
    .await
}

/// Remote-channel variant: `content` is the full agent prompt (including the
/// local file path/extracted text), while `display_content` is the compact
/// human-facing body persisted for the conversation UI and sync.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_agent_turn_with_display(
    state: &AppState,
    app_handle: &AppHandle,
    session_id: String,
    content: String,
    display_content: Option<String>,
    prompt_content: Option<String>,
    file_attachments: Option<Vec<serde_json::Value>>,
    attachments: Option<Vec<crate::ai::llm::ImageAttachment>>,
    tools_override: Option<Vec<String>>,
    outbound: Option<crate::remote::router::OutboundQueue>,
) -> Result<String, String> {
    run_agent_turn_inner(
        state,
        app_handle,
        session_id,
        content,
        display_content,
        prompt_content,
        file_attachments,
        attachments,
        tools_override,
        outbound,
    )
    .await
}

/// Expand compact `siku://artifact/...` references in a historical user
/// message into the extracted text and local blob path for the model only.
/// The persisted chat content stays compact; this is where a synced artifact
/// becomes usable on a second device.
async fn expand_remote_artifact_context(
    db: &sqlx::SqlitePool,
    app_data_dir: &std::path::Path,
    content: &str,
) -> String {
    if !content.contains(crate::core::artifact_service::ARTIFACT_SCHEME) {
        return content.to_string();
    }
    let mut uris: Vec<String> = Vec::new();
    let scheme = crate::core::artifact_service::ARTIFACT_SCHEME;
    let mut rest = content;
    while let Some(start) = rest.find(scheme) {
        let tail = &rest[start..];
        let end = tail
            .char_indices()
            .find(|(_, c)| {
                c.is_whitespace() || matches!(c, '）' | '，' | ',' | '。' | '；' | ';' | ')')
            })
            .map(|(i, _)| i)
            .unwrap_or(tail.len());
        let token = &tail[..end];
        if crate::core::artifact_service::parse_artifact_uri(token).is_some()
            && !uris.iter().any(|u| u == token)
        {
            uris.push(token.to_string());
        }
        rest = &tail[end..];
    }
    if uris.is_empty() {
        return content.to_string();
    }
    let mut expanded = content.to_string();
    for uri in uris {
        let row: Option<(String, String, String, String)> = sqlx::query_as(
            "SELECT name, hash, ext, extracted_text FROM remote_artifacts WHERE artifact_id = ?",
        )
        .bind(&uri)
        .fetch_optional(db)
        .await
        .ok()
        .flatten();
        let Some((name, hash, ext, text)) = row else {
            continue;
        };
        let path = crate::file_store::blob_path(app_data_dir, &hash, &ext);
        let local = if path.exists() {
            format!("本机文件：{}。", path.display())
        } else {
            String::new()
        };
        if !text.trim().is_empty() {
            expanded.push_str(&format!(
                "\n\n（附件《{name}》{local}文件内容提取如下：\n{text}）"
            ));
        }
    }
    expanded
}

#[allow(clippy::too_many_arguments)]
async fn run_agent_turn_inner(
    state: &AppState,
    app_handle: &AppHandle,
    session_id: String,
    content: String,
    display_content: Option<String>,
    prompt_content: Option<String>,
    file_attachments: Option<Vec<serde_json::Value>>,
    attachments: Option<Vec<crate::ai::llm::ImageAttachment>>,
    tools_override: Option<Vec<String>>,
    outbound: Option<crate::remote::router::OutboundQueue>,
) -> Result<String, String> {
    let model_prompt = prompt_content.unwrap_or_else(|| content.clone());

    // Reject a second concurrent turn for the same session (user double-send,
    // cron firing mid-turn, pet windows). The guard lives until the spawned
    // task's cleanup completes, so channel cleanup below is ownership-safe.
    let turn_guard = RunningTurnGuard::acquire(&session_id)
        .ok_or_else(|| "该会话正在生成中，请等待当前回复完成".to_string())?;

    let session = sqlx::query_as::<_, ChatSession>(
        "SELECT id, title, mode, project_id, working_dir, vision_provider_id, web_proxy, agent_mode, tools_enabled, system_prompt,
                llm_models, llm_provider_ids, approval_config, max_loops, max_tokens, context_budget, max_memory_rounds,
                memory_file_path, memory_dir, skills_dir, is_pinned, sort_order, archived, icon, color, domain, context, selected_skills, paper_ids, created_at, updated_at
         FROM chat_sessions WHERE id = ?"
    )
    .bind(&session_id)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| format!("db error: {e}"))?
    .ok_or_else(|| "session not found".to_string())?;

    let mut config = build_agent_config(&state, &session, true).await?;
    // "Full" = no per-turn narrowing applied. Needed below to decide whether
    // the outbound-file tool may be exposed at all.
    let grant_full = tools_override.is_none();
    // Per-turn tool override (remote IM per-member grants: a read-only
    // group member shares the group's session, so the restriction cannot
    // live on the session row — it is applied to this turn only).
    if let Some(tools) = tools_override {
        config.tools = Some(tools);
    }
    // Domain (pet) sessions: resolve the system prompt at RUNTIME so prompt
    // edits in settings apply to existing sessions without recreating them.
    if let Some(domain_id) = session.domain.as_deref() {
        config.system_prompt = Some(
            crate::ai::agent::domain::runtime_prompt(
                &state.db,
                domain_id,
                session.context.as_deref(),
            )
            .await,
        );
    }
    // Remote IM sessions (feishu/weixin): keep the user's effective prompt
    // but append channel rules — plain text only, no app-internal links or
    // local paths, which are meaningless on a phone chat client.
    if crate::remote::is_remote_context(session.context.as_deref().unwrap_or("")) {
        let effective = config.effective_system_prompt();
        config.system_prompt = Some(format!(
            "{effective}\n\n{}",
            crate::remote::router::REMOTE_PROMPT_ADDENDUM
        ));
    }
    let device_settings = settings_service::load_device_settings(&state.db).await?;

    // Resolve the session's project directory (Codex-style project context).
    let project_dir = match &session.project_id {
        Some(pid) => crate::core::project_service::get_path(&state.db, pid).await?,
        None => None,
    };

    // Resolve the session's default write directory. This is NOT a sandbox:
    // absolute paths go anywhere, and writes outside this directory are merely
    // flagged in the approval card. It exists so relative paths land somewhere
    // predictable instead of in the process cwd (`C:\Windows\System32` for a
    // GUI-launched app), which is where agents used to lose files.
    //
    // Order:
    //   1. the session's configured directory (its project folder) — self-healed
    //      through the project row when the path went stale, since working_dir
    //      is device-local and can arrive stale from sync;
    //   2. the app-owned session workspace, created on demand. Used when nothing
    //      is configured, or when the configured directory is gone for good.
    // The session's stored setting is left alone in the fallback case, so a
    // vault that comes back (external drive) is picked up again next turn.
    let mut working_dir = session
        .working_dir
        .clone()
        .filter(|w| !w.trim().is_empty());
    let mut workspace_note: Option<String> = None;
    // True when the effective dir is the app-owned per-session workspace
    // rather than a user-chosen folder. Such a path is meaningless on another
    // device, so it is not recorded as the message origin's working dir.
    let mut working_dir_is_auto = false;

    if let Some(wd) = working_dir.clone() {
        if std::path::Path::new(&wd).is_dir() {
            workspace_note = Some(write_dir_note(&wd, None));
        } else {
            let healed = project_dir
                .as_deref()
                .filter(|p| std::path::Path::new(p).is_dir())
                .filter(|p| *p != wd)
                .map(|p| p.to_string());
            match healed {
                Some(p) => {
                    info!(session_id=%session_id, old=%wd, new=%p, "healed stale working_dir");
                    if let Err(e) =
                        sqlx::query("UPDATE chat_sessions SET working_dir = ? WHERE id = ?")
                            .bind(&p)
                            .bind(&session_id)
                            .execute(&state.db)
                            .await
                    {
                        warn!(error=%e, "persist healed working_dir failed");
                    }
                    workspace_note = Some(write_dir_note(&p, None));
                    working_dir = Some(p);
                }
                None => {
                    warn!(session_id=%session_id, working_dir=%wd, "session working_dir does not exist");
                    working_dir = None;
                    // Fall through to the session workspace, remembering why.
                    workspace_note = Some(format!("配置的写入目录 {wd} 在本机不存在"));
                }
            }
        }
    }

    // Sessions created from a project don't persist working_dir; on a synced
    // device the project row may not have been bound yet, in which case
    // `project_dir` is None and the auto workspace below still applies.
    if working_dir.is_none() {
        if let Some(p) = project_dir
            .as_deref()
            .filter(|p| !p.trim().is_empty() && std::path::Path::new(p).is_dir())
        {
            let reason = workspace_note
                .take()
                .unwrap_or_else(|| "会话未绑定写入目录，使用项目目录".to_string());
            working_dir = Some(p.to_string());
            workspace_note = Some(write_dir_note(p, Some(&reason)));
        }
    }

    if working_dir.is_none() {
        let workspace = session_workspace_dir(&state.app_data_dir, &session_id);
        match std::fs::create_dir_all(&workspace) {
            Ok(()) => {
                // Carry over the reason (stale path) when there was one.
                let reason = workspace_note.take().unwrap_or_else(|| "本会话未指定写入目录".to_string());
                working_dir = Some(workspace.to_string_lossy().to_string());
                working_dir_is_auto = true;
                workspace_note = Some(write_dir_note(
                    &workspace.to_string_lossy(),
                    Some(&reason),
                ));
            }
            Err(e) => {
                warn!(session_id=%session_id, error=%e, "create session workspace failed");
                workspace_note = Some(format!(
                    "警告：本会话没有可用的写入目录，且会话工作区创建失败（{e}）。\
                     文件类工具的相对路径会被拒绝，请改用绝对路径，并告知用户检查磁盘权限。"
                ));
            }
        }
    }

    // Snapshot the machine context for this turn's message rows. These are
    // historical metadata on chat_messages: they sync so the agent can tell
    // that an earlier turn ran on a different machine, but they are NEVER used
    // as this device's sandbox root.
    let current_device_id = device_settings.device_id.clone();
    let current_device_name = settings_service::get_device_setting(
        &state.db,
        crate::commands::account::ACCOUNT_DEVICE_NAME_KEY,
    )
    .await
    .ok()
    .flatten()
    .filter(|s| !s.trim().is_empty())
    .unwrap_or_else(|| "当前设备".to_string());
    let origin_working_dir = if working_dir_is_auto {
        String::new()
    } else {
        working_dir.clone().unwrap_or_default()
    };
    // Effective dir scanned for files the turn produces (auto workspace
    // included) + the wall-clock boundary used to distinguish them from
    // pre-existing project files.
    let artifact_scan_dir = working_dir.clone();
    let turn_started_at = std::time::SystemTime::now();

    // Per-turn cancellation token. The engine and long-running tools/streams
    // watch it via `tokio::select!` so the user can abort promptly.
    let cancel_token = tokio_util::sync::CancellationToken::new();
    {
        let mut tokens = state.cancel_tokens.lock().await;
        tokens.insert(session_id.clone(), cancel_token.clone());
    }

    // Build per-agent LLM client from active block
    let mut llm_config = config.active_llm().to_llm_config();

    // If the user sent image attachments, route to a vision-capable model.
    let has_attachments = attachments.as_ref().map(|v| !v.is_empty()).unwrap_or(false);
    if has_attachments && !llm_config.is_vision {
        llm_config = match &session.vision_provider_id {
            Some(pid) => crate::core::llm_provider_service::resolve_block(&state.db, pid)
                .await
                .map(|b| b.to_llm_config())
                .map_err(|e| format!("无法解析视觉模型配置: {e}"))?,
            None => {
                return Err("当前消息包含图片，但默认模型不支持视觉且未配置视觉模型。请在会话设置中选择视觉模型。".to_string());
            }
        };
    }

    // Agent-level per-round output cap, applied AFTER any vision-model
    // switch so it governs whichever model actually serves the turn. For pet
    // domain sessions the live setting (pet.<domain>.max_tokens) and the
    // built-in domain default outrank the session row, so settings edits
    // take effect immediately. None = follow the model config.
    let output_cap = match session.domain.as_deref() {
        Some(d) => crate::ai::agent::domain::effective_max_tokens(&state.db, d)
            .await
            .or(session.max_tokens),
        None => session.max_tokens,
    };
    if let Some(cap) = output_cap.filter(|v| *v > 0) {
        llm_config.max_tokens = cap as u32;
    }

    if llm_config.api_key.is_empty() && llm_config.provider != llm::LlmProvider::Ollama {
        return Err("模型未配置 API Key，请先在 设置 → 模型 中补全密钥".to_string());
    }
    let llm_client = llm::client::create_llm_client(&llm_config)
        .map_err(|e| format!("failed to create LLM client: {e}"))?;

    // Resolve the agent's vision (multimodal) model config for the read_media_file tool.
    let vision_llm = match &session.vision_provider_id {
        Some(pid) => crate::core::llm_provider_service::resolve_block(&state.db, pid)
            .await
            .ok()
            .map(|b| b.to_llm_config()),
        // No dedicated vision provider: a vision-capable main model serves
        // multimodal duties itself (same rule as the attachment routing above).
        None => llm_config.is_vision.then(|| llm_config.clone()),
    };

    // Build filtered tool registry (default write directory = working_dir)
    let allow_working_dir = working_dir.clone();
    let mut registry = ToolRegistry::default_registry(
        &state.db,
        &state.app_data_dir,
        working_dir,
        state.tasks.clone(),
        Some(session.id.clone()),
        Some(app_handle.clone()),
        vision_llm,
        session.web_proxy.clone(),
    );
    let data_dir_path = device_settings.data_dir.as_deref().map(std::path::PathBuf::from);

    // Register the skills MOUNTED ON THIS SESSION (per-session plugins): a
    // skill the session didn't mount never reaches the tool list, so its
    // description costs no context. Skills dir = per-agent → global setting
    // → default, same resolution as before.
    let skills_dir = agent_skills_dir(
        &state.app_data_dir,
        data_dir_path.as_deref(),
        config.skills_dir.as_deref(),
        device_settings.skills_dir.as_deref(),
    );
    let selected_skills: std::collections::HashSet<String> = session
        .selected_skills
        .as_deref()
        .and_then(|s| serde_json::from_str::<Vec<String>>(s).ok())
        .unwrap_or_default()
        .into_iter()
        .collect();
    // No mounted skills means no skill work at all: do not scan the library
    // on every turn. With mounts, load only those directories directly.
    let all_skills = if selected_skills.is_empty() {
        Vec::new()
    } else {
        crate::core::skills::load_selected(
            state.builtin_skills_dir.as_deref(),
            &skills_dir,
            &selected_skills,
        )
    };
    // Legacy sessions may still name unreviewed/stale/risk user skills. Never
    // register those tools; unmounting is still possible through the UI.
    let mut allowed = Vec::with_capacity(all_skills.len());
    for skill in all_skills {
        if review_allows_mount(&state, &skill).await {
            allowed.push(skill);
        } else {
            warn!(skill = %skill.name, session_id=%session_id, "skill mount blocked by review gate");
        }
    }
    let all_skills = allowed;

    // 挂载即授权：技能前言 `tools:` 声明的工具并入会话白名单（每轮重算，
    // 卸载即回收）。领域智能体的窄白名单（如文献分析无 bash）因此可以
    // 运行需要 bash/file 工具的技能；config.tools = None（全量）无需合并。
    let merged_tools: Option<Vec<String>> = config.tools.as_ref().map(|base| {
        let mut set: std::collections::HashSet<String> = base.iter().cloned().collect();
        for s in &all_skills {
            if selected_skills.contains(&s.name) {
                set.extend(s.tools.iter().cloned());
            }
        }
        set.into_iter().collect()
    });
    registry.retain(merged_tools.as_deref());
    registry.register_skills(all_skills, &selected_skills);

    // Outbound file sending (docs/remote-channels.md §7). The tool is
    // registered for EVERY remote turn — even when sending is not allowed —
    // because a missing tool tells the model nothing: it cannot see why the
    // capability is gone, so it improvises (`bash`, file tools) and burns
    // turns. Present-but-refusing gives it a concrete reason to relay.
    //
    // Group chats are refused at call time: the session is shared by every
    // paired member, so a file sent there is broadcast to the whole group and
    // per-member grant levels cannot prevent that.
    let remote_context = session.context.as_deref().unwrap_or("");
    let remote_ctx = serde_json::from_str::<serde_json::Value>(remote_context).ok();
    let private_chat = remote_ctx
        .as_ref()
        .and_then(|v| v.get("kind").and_then(|k| k.as_str()))
        .map(|k| k == "private")
        .unwrap_or(false);
    let is_remote = crate::remote::is_remote_context(remote_context);
    if let Some(queue) = outbound.clone() {
        // Account-wide kill switch (synced with the channel config).
        let outbound_enabled = if is_remote && private_chat && grant_full {
            crate::core::settings_service::load_remote_config(&state.db)
                .await
                .map(|c| c.allow_outbound_files)
                .unwrap_or(true)
        } else {
            false
        };
        let unavailable = if !is_remote {
            Some("该能力只用于微信/飞书远程会话。".to_string())
        } else if !private_chat {
            Some("这是群聊会话：群内发文件会广播给所有成员，因此群聊不支持发送文件。".to_string())
        } else if !grant_full {
            Some("你在这个会话中的授权是「只读」，不能向外发送文件。".to_string())
        } else if !outbound_enabled {
            Some("管理员在思库设置中关闭了「允许远程回传文件」。".to_string())
        } else {
            None
        };
        let roots = crate::ai::agent::tools::send_file_to_user::SendFileToUserTool::default_allow_roots(
            allow_working_dir.as_deref().map(std::path::Path::new),
            &state.app_data_dir,
        );
        registry.register(
            crate::ai::agent::tools::send_file_to_user::SendFileToUserTool::new(
                queue,
                roots,
                unavailable,
            ),
        );
    }

    let memory_path = agent_memory_path(
        &state.app_data_dir,
        data_dir_path.as_deref(),
        config.memory_dir.as_deref(),
        device_settings.memory_dir.as_deref(),
        config.memory_file_path.as_deref(),
        &session_id,
    );
    let memory = MemoryStore::new(memory_path.clone());

    let attachments_json = {
        let mut values: Vec<serde_json::Value> = Vec::new();
        if let Some(images) = attachments.as_ref() {
            for image in images {
                if let Ok(value) = serde_json::to_value(image) {
                    values.push(value);
                }
            }
        }
        if let Some(files) = file_attachments {
            values.extend(files);
        }
        if values.is_empty() {
            None
        } else {
            Some(serde_json::to_string(&values).unwrap_or_default())
        }
    };

    // History comes from the synced DB (chat_messages + agent_steps), not the
    // local JSONL cache: a second device that receives the conversation has no
    // local JSONL for it. Load BEFORE inserting this turn's user message so the
    // engine prepends it exactly once.
    let loaded_history = crate::ai::agent::history_store::load(
        &state.db,
        &session_id,
        config.effective_max_memory_rounds(),
        registry.has_tool("memory_recall"),
    )
    .await?;
    info!(session_id=%session_id, records=loaded_history.entries.len(), "loading agent history from chat_messages");
    // Parallel timestamps for the turn-context snapshot (ChatMessage drops them).
    let history_times: Vec<String> = loaded_history.entries.iter().map(|e| e.created_at.clone()).collect();
    let mut history: Vec<ChatMessage> = Vec::with_capacity(loaded_history.entries.len());
    for e in &loaded_history.entries {
        let content = if e.role == "user" {
            expand_remote_artifact_context(&state.db, &state.app_data_dir, &e.content).await
        } else {
            e.content.clone()
        };
        history.push(ChatMessage {
            role: e.role.clone(),
            content,
            attachments: e.attachments.clone(),
            tool_calls: None,
            tool_call_id: None,
            name: None,
            // Replayed so the model can continue its earlier reasoning (and so
            // DeepSeek's thinking models do not 400 on a tools request).
            reasoning_content: e.reasoning_content.clone(),
        });
    }
    // Attachments are base64 blobs; keeping them on every historical message
    // resends every past image on every turn. Keep images only from the most
    // recent HISTORY_IMAGE_TURNS user turns. In particular, do not pin the
    // last image forever when no newer image arrives: that made one oversized
    // image keep failing every later turn even after it left the normal
    // conversation window. The current user message is built separately and
    // keeps its attachments (sanitized at request-build time).
    strip_old_history_images(&mut history, HISTORY_IMAGE_TURNS);
    let history_note = loaded_history.older_note.clone();

    // Save user message to DB (after the history load so it is not duplicated
    // in the prompt). The origin snapshot is written as a follow-up UPDATE.
    let user_message_id = chat::save_chat_message_with_display(
        &state.db,
        &session_id,
        "user",
        &content,
        display_content.as_deref(),
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        attachments_json.as_deref(),
    )
    .await?;
    chat::set_message_origin(
        &state.db,
        &user_message_id,
        &current_device_id,
        &current_device_name,
        &origin_working_dir,
    )
    .await;

    // Local cache/backup only (the memory-dir setting and debugging); the
    // model's history above is authoritative and comes from the synced DB.
    memory.append("user", &content, None, None, None, attachments_json.as_deref(), None);

    // Pet domain sessions: build a context hint for the system prompt so the
    // agent knows which object (note/paper/...) the user is talking about.
    let context_prompt = session.context.as_ref().map(|c| {
        let ctx: serde_json::Value = serde_json::from_str(c).unwrap_or(serde_json::Value::Null);
        let name = crate::ai::agent::domain::get_domain(session.domain.as_deref().unwrap_or(""))
            .map(|d| d.name)
            .unwrap_or("助手");
        let title = ctx.get("title").and_then(|t| t.as_str()).unwrap_or("");
        let oid = ctx.get("objectId").and_then(|t| t.as_str()).unwrap_or("");
        let mut extra = String::new();
        if let Some(p) = ctx.get("pageNum").and_then(|v| v.as_i64()) {
            extra.push_str(&format!("，当前在第 {p} 页"));
        }
        if let Some(s) = ctx.get("selectedText").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
            extra.push_str(&format!("，用户选中的段落文本：{s}"));
        }
        format!("当前上下文：你在「{name}」场景中，当前对象：{title}（id: {oid}）{extra}。用户的请求针对该对象，请直接处理它。")
    });

    // The write directory rides the system prompt every turn: without it the
    // model guesses where a relative path lands, and a wrong guess is invisible
    // until a later file_read "cannot find" what the agent believes it wrote.
    let context_prompt = match (context_prompt, workspace_note) {
        (Some(a), Some(b)) => Some(format!("{a}\n\n{b}")),
        (Some(a), None) => Some(a),
        (None, b) => b,
    };

    // L2: synced history may have been produced on another machine. Tell the
    // model which machine produced it and which machine it is running on now,
    // so absolute paths / software facts from the earlier turns are not
    // silently treated as local truth.
    let device_switch_note = crate::ai::agent::history_store::device_switch_note(
        &loaded_history.entries,
        &current_device_id,
        &current_device_name,
        &origin_working_dir,
    );
    let environment_note = format!(
        "# 当前执行环境\n设备「{current_device_name}」；系统 {os}/{arch}；时区 {tz}；应用数据目录：{data}。此描述仅代表本机；历史中提到的其它设备环境不适用于本机。",
        os = std::env::consts::OS,
        arch = std::env::consts::ARCH,
        tz = chrono::Local::now().offset(),
        data = state.app_data_dir.display(),
    );
    let context_prompt = match (context_prompt, device_switch_note) {
        (Some(a), Some(b)) => Some(format!("{a}\n\n{b}")),
        (Some(a), None) => Some(a),
        (None, b) => b,
    };
    let context_prompt = match (context_prompt, Some(environment_note)) {
        (Some(a), Some(b)) => Some(format!("{a}\n\n{b}")),
        (Some(a), None) => Some(a),
        (None, b) => b,
    };
    // Files from earlier turns are listed with their local absolute paths so
    // the agent can read them directly. Sync is opt-in, so these are all local.
    let local_artifacts =
        crate::core::artifact_service::recent_local_paths(&state.db, &session_id, 10).await;
    let artifacts_note = if local_artifacts.is_empty() {
        None
    } else {
        let mut note = String::from(
            "# 本会话产物（本机文件）\n以下文件是此前回合产生、仍在工作目录中的产物，可直接用文件工具读取：\n",
        );
        for (name, path) in &local_artifacts {
            note.push_str(&format!("- {name}：{path}\n"));
        }
        Some(note)
    };
    let context_prompt = match (context_prompt, artifacts_note) {
        (Some(a), Some(b)) => Some(format!("{a}\n\n{b}")),
        (Some(a), None) => Some(a),
        (None, b) => b,
    };
    let context_prompt = match (context_prompt, history_note) {
        (Some(a), Some(b)) => Some(format!("{a}\n\n{b}")),
        (Some(a), None) => Some(a),
        (None, b) => b,
    };

    // Long-term memory: injected into the system prompt when the user has
    // activated it for this agent (brain button in the chat input). Two
    // scopes: the global document syncs across devices; the device document
    // holds facts about THIS machine only and is labelled with the device
    // name so the model never applies them elsewhere. The freshness stamp
    // lets the model discount content that has gone stale — an undated
    // "user preference" from a year ago should not override what the user
    // said yesterday.
    let stamp = |m: &crate::core::agent_memory_service::AgentMemory| -> String {
        let date = m.updated_at.get(..10).unwrap_or(&m.updated_at);
        date.to_string()
    };
    let global_memory = crate::core::agent_memory_service::get(
        &state.db,
        crate::core::agent_memory_service::MemoryScope::Global,
        &session_id,
    )
    .await
    .ok()
    .flatten()
    .filter(|m| m.active && !m.content.trim().is_empty())
    .map(|m| {
        format!(
            "[本记忆最后更新于 {}；年代久远的内容可能已过时，与近期对话冲突时以对话为准]\n{}",
            stamp(&m),
            m.content
        )
    });
    let device_memory = match crate::core::agent_memory_service::get(
        &state.db,
        crate::core::agent_memory_service::MemoryScope::Local,
        &session_id,
    )
    .await
    .ok()
    .flatten()
    .filter(|m| m.active && !m.content.trim().is_empty())
    {
        Some(m) => {
            let device_name = crate::core::settings_service::get_device_setting(
                &state.db,
                crate::commands::account::ACCOUNT_DEVICE_NAME_KEY,
            )
            .await
            .ok()
            .flatten()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "当前设备".to_string());
            Some(format!(
                "## 本机记忆（仅适用于设备「{device_name}」，不要套用到其它设备；最后更新于 {}）\n{}",
                stamp(&m),
                m.content
            ))
        }
        None => None,
    };
    let long_term_memory = match (global_memory, device_memory) {
        (Some(g), Some(d)) => Some(format!("{g}\n\n{d}")),
        (Some(g), None) => Some(g),
        (None, Some(d)) => Some(d),
        (None, None) => None,
    };

    let engine = AgentEngine::new(
        llm_client,
        llm_config.clone(),
        registry,
        session_id.clone(),
        state.db.clone(),
        config.clone(),
        cancel_token.clone(),
        project_dir,
        context_prompt,
        long_term_memory,
    );

    // Create event channel
    let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel::<AgentEvent>();

    // Pet ball: decide whether this session drives the pet BEFORE `content`
    // moves into the turn task. Domain-agent (pet panel) sessions always do;
    // plain chat sessions follow the "对话时桌宠联动" device setting
    // (default on). skill_reviewer is an internal background agent and stays
    // excluded either way.
    let session_row = sqlx::query_as::<_, (Option<String>, String)>(
        "SELECT domain, title FROM chat_sessions WHERE id = ?",
    )
    .bind(&session_id)
    .fetch_optional(&state.db)
    .await
    .ok()
    .flatten();
    let is_domain_session = session_row
        .as_ref()
        .and_then(|(d, _)| d.as_deref())
        .map(|d| d != "skill_reviewer" && crate::ai::agent::domain::get_domain(d).is_some())
        .unwrap_or(false);
    let chat_linked = is_domain_session
        || crate::core::settings_service::get_device_setting(
            &state.db,
            crate::commands::pet::CHAT_LINKED_KEY,
        )
        .await
        .ok()
        .flatten()
        .map(|v| v != "0")
        .unwrap_or(true);
    let pet_link: Option<(String, String)> = if chat_linked {
        let title = session_row
            .as_ref()
            .map(|(_, t)| t.clone())
            .unwrap_or_else(|| "对话".to_string());
        Some((format!("chat:{session_id}"), title))
    } else {
        None
    };
    if let Some((src, title)) = &pet_link {
        let prompt_head: String = content.chars().take(60).collect();
        crate::commands::pet::pet_report(
            &app_handle,
            src,
            &format!("对话 · {title}"),
            "running",
            Some(prompt_head),
        );
    }
    // Cloned for the terminal done/cancelled event, which must be emitted
    // only AFTER the run's results have been persisted (the frontend reloads
    // the session history on it). Sending through the same channel keeps it
    // ordered behind the run's delta/reasoning events.
    let done_tx = event_tx.clone();

    // Create approval channel. Keep a sender handle for the cleanup
    // ownership check below (the map only holds a clone).
    let (approval_tx, mut approval_rx) = tokio::sync::mpsc::unbounded_channel::<ApprovalResponse>();
    let approval_senders = state.approval_senders.clone();
    {
        let mut senders = approval_senders.lock().await;
        senders.insert(session_id.clone(), approval_tx.clone());
    }

    // Create ask-user channel (AskUserQuestion tool)
    let (ask_tx, mut ask_rx) = tokio::sync::mpsc::unbounded_channel::<serde_json::Value>();
    let ask_senders = state.ask_senders.clone();
    {
        let mut senders = ask_senders.lock().await;
        senders.insert(session_id.clone(), ask_tx.clone());
    }

    // Spawn agent processing
    let db = state.db.clone();
    let sid = session_id.clone();
    let app_clone = app_handle.clone();
    let spawn_memory_path = memory_path.clone();
    let turn_device_id = current_device_id.clone();
    let turn_device_name = current_device_name.clone();
    let turn_origin_dir = origin_working_dir.clone();
    let spawn_app_data_dir = state.app_data_dir.clone();
    let spawn_scan_dir = artifact_scan_dir.clone();
    let cancel_tokens = state.cancel_tokens.clone();
    let tracked = state.background_tasks.clone();
    // Moved into the turn task: the assistant row must carry whatever the
    // tool registered, and only this task knows the final turn state.
    let turn_outbound = outbound.clone();
    // The turn task takes `user_message_id` by move; the caller gets a copy
    // as the command's return value (authoritative id for the UI bubble).
    let sent_user_message_id = user_message_id.clone();

    crate::spawn_tracked(&tracked, async move {
        // Held until cleanup below is done: guarantees no other turn for this
        // session registered channels that this cleanup could delete.
        let _turn_guard = turn_guard;
        let engine_ref = Arc::new(engine);
        let result = engine_ref
            .process_message(&model_prompt, attachments_json.as_deref(), &history, event_tx, &mut approval_rx, &mut ask_rx, &user_message_id, &history_times)
            .await;

        // Only remove registrations that belong to this turn. The turn guard
        // already serializes turns per session; same_channel is the explicit
        // ownership check, and the cancel token slot is equally guard-protected.
        {
            let mut senders = approval_senders.lock().await;
            if senders
                .get(&sid)
                .map(|tx| tx.same_channel(&approval_tx))
                .unwrap_or(false)
            {
                senders.remove(&sid);
            }
        }
        {
            let mut senders = ask_senders.lock().await;
            if senders
                .get(&sid)
                .map(|tx| tx.same_channel(&ask_tx))
                .unwrap_or(false)
            {
                senders.remove(&sid);
            }
        }
        {
            let mut tokens = cancel_tokens.lock().await;
            tokens.remove(&sid);
        }
        if let Ok(mut m) = pending_approvals().lock() {
            m.remove(&sid);
        }

        let mem = MemoryStore::new(spawn_memory_path);
        match result {
            Ok((final_content, steps, cancelled, total_tokens, turn_error, truncated)) => {
                // The turn's chain of thought, replayed on later turns so the
                // model continues its earlier reasoning instead of starting
                // over (and so DeepSeek's thinking models do not 400 on a
                // request that carries tools). Capped: thinking can be long,
                // and it all lands in the next turn's input context.
                let turn_reasoning = turn_reasoning_from_steps(&steps);
                // Never persist an empty reply — an empty assistant row
                // renders as a blank bubble after the frontend reloads on
                // done. Fall back to a visible placeholder. A cancelled turn
                // is persisted with the same stop marker the frontend
                // appends locally, so the marker survives a history reload.
                // The terminal event keeps the un-marked content: the
                // frontend's cancelled handler appends the marker itself.
                // A turn that died on an LLM error keeps its partial text
                // plus an ❌ marker (and its steps below), mirroring cancel.
                let display_content = if final_content.trim().is_empty() {
                    "（模型未返回文本内容）".to_string()
                } else {
                    final_content.clone()
                };
                let persist_content = if let Some(ref err) = turn_error {
                    if final_content.trim().is_empty() {
                        format!("❌ {err}")
                    } else {
                        format!("{final_content}\n\n❌ {err}")
                    }
                } else if cancelled {
                    if final_content.trim().is_empty() {
                        "> ⏹ 已停止生成".to_string()
                    } else {
                        format!("{final_content}\n\n> ⏹ 已停止生成")
                    }
                } else if truncated {
                    // 与停止标记同理：截断标记也持久化，否则 done 后的历史重载
                    // 会把前端临时追加的标记抹掉。终端事件保持未标记原文，由前端
                    // done 处理器自行追加。
                    format!("{display_content}\n\n> ⚠️ 输出达到长度上限，内容可能被截断")
                } else {
                    display_content.clone()
                };
                // Outbound files registered by the agent this turn. A turn
                // that never had a chance to deliver them (cancelled or
                // failed) persists them as `failed`, so the router will not
                // upload anything afterwards (docs/remote-channels.md §7.4).
                let outbound_files: Vec<crate::remote::router::OutboundFile> = turn_outbound
                    .as_ref()
                    .and_then(|q| q.lock().ok().map(|g| g.clone()))
                    .unwrap_or_default();
                let outbound_attachments = if outbound_files.is_empty() {
                    None
                } else if let Some(err) = turn_error.as_ref() {
                    Some(crate::remote::router::failed_attachments_json(
                        &outbound_files,
                        &format!("回合失败：{err}"),
                    ))
                } else if cancelled {
                    Some(crate::remote::router::failed_attachments_json(
                        &outbound_files,
                        "已取消",
                    ))
                } else {
                    Some(crate::remote::router::pending_attachments_json(&outbound_files))
                };

                // Save final assistant message without reasoning/tool_calls (steps hold those).
                let tokens_used = if total_tokens.total() > 0 { Some(total_tokens.total() as i32) } else { None };
                let tokens_in = if total_tokens.tokens_in > 0 { Some(total_tokens.tokens_in as i32) } else { None };
                let tokens_in_hit = if total_tokens.tokens_in_hit > 0 { Some(total_tokens.tokens_in_hit as i32) } else { None };
                let tokens_out = if total_tokens.tokens_out > 0 { Some(total_tokens.tokens_out as i32) } else { None };
                let message_id = match chat::save_chat_message(
                    &db, &sid, "assistant", &persist_content, None, tokens_used, tokens_in, tokens_in_hit, tokens_out, None, None, None, None, outbound_attachments.as_deref(),
                ).await {
                    Ok(id) => Some(id),
                    Err(e) => {
                        // Was swallowed with .ok() — a failed insert makes the
                        // reply vanish from history after the done reload.
                        error!(error = %e, "failed to persist assistant message");
                        None
                    }
                };

                // Persist each ReAct step linked to the final assistant message.
                if let Some(ref mid) = message_id {
                    chat::set_message_origin(
                        &db,
                        mid,
                        &turn_device_id,
                        &turn_device_name,
                        &turn_origin_dir,
                    )
                    .await;
                    for step in steps {
                        if let Err(e) = sqlx::query(
                            "INSERT INTO agent_steps (id, session_id, message_id, step_index, reasoning_content, tool_calls, narration, created_at)
                             VALUES (?, ?, ?, ?, ?, ?, ?, ?)"
                        )
                        .bind(&step.id)
                        .bind(&sid)
                        .bind(mid)
                        .bind(step.step_index)
                        .bind(&step.reasoning_content)
                        .bind(&step.tool_calls)
                        .bind(&step.narration)
                        .bind(&step.created_at)
                        .execute(&db)
                        .await {
                            error!(error = %e, step_index = step.step_index, "failed to persist agent step");
                        }
                    }

                    // Index files this turn wrote into the workspace. This is
                    // local-only; blob/sync is created only when the user
                    // explicitly selects an artifact in the sidebar.
                    if let Err(e) = crate::core::artifact_service::register_turn_artifacts(
                        &db,
                        &spawn_app_data_dir,
                        &sid,
                        mid,
                        spawn_scan_dir.as_deref(),
                        turn_started_at,
                    )
                    .await
                    {
                        warn!(error = %e, session_id = %sid, "artifact registration failed");
                    }
                }

                mem.append(
                    "assistant",
                    &persist_content,
                    None,
                    None,
                    None,
                    None,
                    turn_reasoning.as_deref(),
                );

                // Terminal event goes last: the frontend reloads the session
                // history on done/cancelled, so it must observe committed rows.
                // The persisted message id rides along so the frontend builds
                // its reply bubble with the authoritative id directly.
                let terminal = if let Some(err) = turn_error {
                    AgentEvent::Error {
                        session_id: sid.clone(),
                        content: err,
                        id: message_id.clone(),
                    }
                } else if cancelled {
                    AgentEvent::Cancelled {
                        session_id: sid.clone(),
                        content: display_content,
                        id: message_id.clone(),
                        tokens_used,
                        tokens_in,
                        tokens_in_hit,
                        tokens_out,
                    }
                } else {
                    AgentEvent::Done {
                        session_id: sid.clone(),
                        content: display_content,
                        id: message_id.clone(),
                        tokens_used,
                        tokens_in,
                        tokens_in_hit,
                        tokens_out,
                        truncated,
                    }
                };
                let _ = done_tx.send(terminal);
            }
            Err(e) => {
                error!("agent error: {e}");
                // Persist the failure as an assistant message (same ❌ prefix
                // the frontend shows) so a history reload keeps the error
                // trace, and append it to the JSONL memory so the file does
                // not end on a dangling user message.
                let error_content = format!("❌ {e}");
                let failed_files: Vec<crate::remote::router::OutboundFile> = turn_outbound
                    .as_ref()
                    .and_then(|q| q.lock().ok().map(|g| g.clone()))
                    .unwrap_or_default();
                let failed_attachments = if failed_files.is_empty() {
                    None
                } else {
                    Some(crate::remote::router::failed_attachments_json(
                        &failed_files,
                        &format!("回合失败：{e}"),
                    ))
                };
                let err_message_id = match chat::save_chat_message(
                    &db, &sid, "assistant", &error_content, None, None, None, None, None, None, None, None, None, failed_attachments.as_deref(),
                ).await {
                    Ok(id) => Some(id),
                    Err(db_err) => {
                        error!(error = %db_err, "failed to persist agent error message");
                        None
                    }
                };
                mem.append("assistant", &error_content, None, None, None, None, None);
                let _ = app_clone.emit("agent:event", &AgentEvent::Error {
                    session_id: sid.clone(),
                    content: e,
                    id: err_message_id,
                });
            }
        }
    });

    // Forward events to the frontend. Also track pending approvals so
    // agent_approve_tool can resolve the tool_call id from context, and keep
    // the backend live snapshot current for session-switch hydration.
    let app_clone2 = app_handle.clone();
    let fwd_sid = session_id.clone();
    // pet_link was resolved above (before `content` moved): linked sessions
    // feed the pet activity aggregator on meaningful transitions only —
    // Delta/Reasoning heartbeats are far too chatty to re-report.
    let pet_fwd = pet_link;
    let pet_open_target = if is_domain_session { "pet" } else { "chat" };
    let live_states = state.live_states.clone();
    let live_turn_id = uuid::Uuid::new_v4().to_string();
    let live_turn_id_cleanup = live_turn_id.clone();
    live_states.lock().await.insert(
        fwd_sid.clone(),
        AgentLiveState::start(live_turn_id),
    );
    tokio::spawn(async move {
        // The status card should stop saying "waiting" as soon as the turn
        // resumes after an approval/answer. Only the transition is reported,
        // so token-level Delta events do not spam pet:state.
        let mut pet_waiting = false;
        while let Some(event) = event_rx.recv().await {
            if let AgentEvent::ToolApprovalRequired { tool_call_id, .. } = &event {
                if let Ok(mut m) = pending_approvals().lock() {
                    m.insert(fwd_sid.clone(), tool_call_id.clone());
                }
            }
            // Update the snapshot BEFORE emitting: a switch that races the
            // event always sees at least the event's effect.
            if let Some(live) = live_states.lock().await.get_mut(&fwd_sid) {
                live.apply(&event);
            }
            if let Some((src, title)) = &pet_fwd {
                let label = format!("对话 · {title}");
                match &event {
                    AgentEvent::ToolApprovalRequired {
                        tool_call_id,
                        tool_name,
                        ..
                    } => {
                        pet_waiting = true;
                        crate::commands::pet::pet_report_pending(
                            &app_clone2,
                            src,
                            &label,
                            "waiting",
                            Some(format!("审批：{tool_name}")),
                            "approval",
                            Some(tool_call_id.clone()),
                            Some(pet_open_target.to_string()),
                        );
                    }
                    AgentEvent::AskUser { .. } => {
                        pet_waiting = true;
                        crate::commands::pet::pet_report_pending(
                            &app_clone2,
                            src,
                            &label,
                            "waiting",
                            Some("需要你回答问题".to_string()),
                            "question",
                            None,
                            Some(pet_open_target.to_string()),
                        );
                    }
                    AgentEvent::Thinking { .. }
                    | AgentEvent::Reasoning { .. }
                    | AgentEvent::Delta { .. }
                    | AgentEvent::StepComplete { .. } => {
                        if pet_waiting {
                            pet_waiting = false;
                            crate::commands::pet::pet_report(
                                &app_clone2,
                                src,
                                &label,
                                "running",
                                Some("已回复，继续处理".to_string()),
                            );
                        }
                    }
                    _ => {
                        let report: Option<(&str, Option<String>)> = match &event {
                            AgentEvent::ToolCall { tool_name, .. } => {
                                pet_waiting = false;
                                Some(("running", Some(format!("工具：{tool_name}"))))
                            }
                            AgentEvent::ToolResult { tool_name, .. } => {
                                pet_waiting = false;
                                Some(("running", Some(format!("工具：{tool_name}"))))
                            }
                            AgentEvent::Done { .. } => {
                                pet_waiting = false;
                                Some(("done", None))
                            }
                            AgentEvent::Cancelled { .. } => {
                                pet_waiting = false;
                                Some(("idle", None))
                            }
                            AgentEvent::Error { content, .. } => {
                                pet_waiting = false;
                                Some(("failed", Some(content.chars().take(60).collect())))
                            }
                            _ => None,
                        };
                        if let Some((s, detail)) = report {
                            crate::commands::pet::pet_report(&app_clone2, src, &label, s, detail);
                        }
                    }
                }
            }
            let _ = app_clone2.emit("agent:event", &event);
        }
        // Only remove the snapshot if it is still ours: a fast follow-up turn
        // may already have replaced it under the same session id.
        let mut map = live_states.lock().await;
        if map
            .get(&fwd_sid)
            .is_some_and(|live| live.turn_id == live_turn_id_cleanup)
        {
            map.remove(&fwd_sid);
        }
    });

    Ok(sent_user_message_id)
}

/// Send a message to the agent for processing.
/// The agent response is streamed via Tauri events on the "agent:event" channel.
/// Returns the persisted user message id so the frontend can swap its
/// optimistic bubble to the authoritative id immediately.
#[tauri::command]
#[instrument(skip(state, app_handle))]
pub async fn agent_send_message(
    state: State<'_, AppState>,
    app_handle: AppHandle,
    session_id: String,
    content: String,
    attachments: Option<Vec<crate::ai::llm::ImageAttachment>>,
) -> Result<String, String> {
    run_agent_turn(&state, &app_handle, session_id, content, attachments, None, None).await
}

/// Answer a pending AskUserQuestion dialog for a session.
///
/// `answers` is the per-question reply (`[{ question, answer, custom? }]`);
/// `note` is the user's free-form message, which the engine hands to the model
/// as authoritative guidance alongside the answers. Both travel as one payload
/// so a late reply can never be split across two channel messages.
#[tauri::command]
#[instrument(skip(state))]
pub async fn agent_answer_user(
    state: State<'_, AppState>,
    session_id: String,
    answers: serde_json::Value,
    note: Option<String>,
) -> Result<(), String> {
    let senders = state.ask_senders.lock().await;
    if let Some(tx) = senders.get(&session_id) {
        let note = note.unwrap_or_default();
        let _ = tx.send(serde_json::json!({ "answers": answers, "note": note }));
        drop(senders);
        if let Some(live) = state.live_states.lock().await.get_mut(&session_id) {
            live.clear_pending();
        }
        Ok(())
    } else {
        Err("no pending question for this session".to_string())
    }
}

/// Create a pet (built-in domain agent) session bound to the current context.
/// Domain sessions are hidden from the regular chat list and carry their own
/// system prompt (overridable in settings) plus the page context (object id).
#[tauri::command]
#[instrument(skip(state))]
pub async fn pet_create_session(
    state: State<'_, AppState>,
    domain: String,
    context: serde_json::Value,
) -> Result<serde_json::Value, String> {
    if !crate::ai::agent::domain::is_enabled(&state.db, &domain).await {
        return Err(format!("domain agent not enabled: {domain}"));
    }
    let Some(agent) = crate::ai::agent::domain::get_domain(&domain) else {
        return Err(format!("unknown domain agent: {domain}"));
    };
    let prompt = crate::ai::agent::domain::runtime_prompt(
        &state.db,
        &domain,
        Some(&context.to_string()),
    )
    .await;

    let title = context
        .get("title")
        .and_then(|t| t.as_str())
        .map(|t| format!("{} · {t}", agent.name))
        .unwrap_or_else(|| agent.name.to_string());
    let now = crate::core::time::now_iso();
    let id = uuid::Uuid::new_v4().to_string();
    // Per-domain tool sets: only the tools each agent actually needs.
    let tools = match domain.as_str() {
        "note_organizer" => r#"["note_read","note_write"]"#,
        "literature_analyzer" => r#"["paper_search","paper_read","paper_snapshot","translate","note_read","note_write"]"#,
        "research_tracker" => r#"["paper_search","paper_read","paper_snapshot","note_read","note_write"]"#,
        "knowledge_curator" => r#"["knowledge_query","knowledge_create","note_read","note_write"]"#,
        "chat_summarizer" => "[]",
        _ => "[]",
    };

    // Bind the current default provider so the pet always uses the live
    // provider pool instead of a stale inline default_llm snapshot.
    let default_provider = crate::core::llm_provider_service::get_default_provider(&state.db)
        .await
        .ok()
        .flatten();
    let provider_ids: Option<Vec<String>> = default_provider.as_ref().map(|p| vec![p.id.clone()]);
    // Reference the provider only: the inline snapshot used to duplicate the
    // API key into every pet session row (and then sync it).
    let llm_models_json = "[]".to_string();
    let provider_ids_json = serde_json::to_string(&provider_ids).map_err(|e| format!("json: {e}"))?;

    sqlx::query(
        // max_tokens / max_loops / context_budget bound explicitly as NULL:
        // legacy column DEFAULTs must not leak in — NULL follows the global
        // defaults (output cap resolves per model; context unlimited; loops 100).
        "INSERT INTO chat_sessions (id, title, mode, paper_ids, agent_mode, tools_enabled, system_prompt, domain, context, llm_provider_ids, llm_models, approval_config, max_tokens, max_loops, context_budget, created_at, updated_at) \
         VALUES (?, ?, 'qa', '[]', 'chat', ?, ?, ?, ?, ?, ?, ?, NULL, NULL, NULL, ?, ?)"
    )
    .bind(&id)
    .bind(&title)
    .bind(tools)
    .bind(&prompt)
    .bind(&domain)
    .bind(context.to_string())
    .bind(&provider_ids_json)
    .bind(&llm_models_json)
    // No pinned approval policy: NULL falls back to the user's global
    // default_approval at runtime (controlled from the pet panel shield).
    .bind(Option::<&str>::None)
    .bind(&now)
    .bind(&now)
    .execute(&state.db)
    .await
    .map_err(|e| format!("db: {e}"))?;
    let session: crate::core::models::ChatSession =
        sqlx::query_as("SELECT * FROM chat_sessions WHERE id = ?")
            .bind(&id)
            .fetch_one(&state.db)
            .await
            .map_err(|e| format!("db: {e}"))?;
    // Return the parsed projection, not the raw row: the row's llm_models /
    // llm_provider_ids are JSON *strings*, and the frontend treats them as
    // arrays — a fresh pet session's model badge otherwise rendered
    // "undefined / undefined" until the next reload.
    Ok(session_to_list_json(session))
}

/// Built-in pet domain agent info (used by the settings UI to show the
/// default system prompt as a placeholder).
#[derive(serde::Serialize)]
pub struct PetDomainInfo {
    pub id: String,
    pub name: String,
    pub default_prompt: String,
    pub default_max_tokens: Option<i32>,
}

/// List all built-in pet domain agents with their default system prompts.
#[tauri::command]
pub async fn pet_domains() -> Result<Vec<PetDomainInfo>, String> {
    Ok(crate::ai::agent::domain::builtin_domains()
        .into_iter()
        .map(|d| PetDomainInfo {
            id: d.id.to_string(),
            name: d.name.to_string(),
            default_prompt: d.default_prompt.to_string(),
            default_max_tokens: d.default_max_tokens,
        })
        .collect())
}

/// Get ReAct steps for a session.
#[tauri::command]
#[instrument(skip(state))]
pub async fn get_agent_steps(
    state: State<'_, AppState>,
    session_id: String,
) -> Result<Vec<AgentStep>, String> {
    let steps = sqlx::query_as::<_, AgentStep>(
        "SELECT id, session_id, message_id, step_index, reasoning_content, tool_calls, narration, created_at
         FROM agent_steps WHERE session_id = ? ORDER BY step_index ASC"
    )
    .bind(&session_id)
    .fetch_all(&state.db)
    .await
    .map_err(|e| format!("db error: {e}"))?;

    Ok(steps)
}

/// List agent sessions, optionally filtered by project
#[tauri::command]
#[instrument(skip(state))]
pub async fn agent_list_sessions(
    state: State<'_, AppState>,
    project_id: Option<String>,
) -> Result<Vec<serde_json::Value>, String> {
    const SESSION_COLS: &str = "id, title, mode, project_id, working_dir, vision_provider_id, web_proxy, agent_mode, tools_enabled, system_prompt, \
         llm_models, llm_provider_ids, approval_config, max_loops, max_tokens, context_budget, max_memory_rounds, \
         memory_file_path, memory_dir, skills_dir, is_pinned, sort_order, archived, icon, color, domain, context, selected_skills, paper_ids, created_at, updated_at";

    let rows = if let Some(pid) = project_id {
        sqlx::query_as::<_, ChatSession>(&format!(
            "SELECT {SESSION_COLS} FROM chat_sessions WHERE project_id = ? \
             ORDER BY is_pinned DESC, sort_order ASC, updated_at DESC"
        ))
        .bind(&pid)
        .fetch_all(&state.db)
        .await
        .map_err(|e| format!("db error: {e}"))?
    } else {
        sqlx::query_as::<_, ChatSession>(&format!(
            "SELECT {SESSION_COLS} FROM chat_sessions \
             ORDER BY is_pinned DESC, sort_order ASC, updated_at DESC"
        ))
        .fetch_all(&state.db)
        .await
        .map_err(|e| format!("db error: {e}"))?
    };

    let mut sessions = Vec::with_capacity(rows.len());
    for session in rows {
        sessions.push(session_to_list_json(session));
    }

    Ok(sessions)
}

/// Lightweight projection for the session list. Unlike `session_to_json`
/// (which resolves the full runtime config via `build_agent_config` — a
/// settings load plus a provider resolve per session), this uses only the
/// raw row: no per-session DB round-trips, the system prompt is withheld,
/// and inline `llm_models` api keys are masked out. Field shape matches
/// `session_to_json` so the frontend list keeps every field it consumes.
fn session_to_list_json(session: ChatSession) -> serde_json::Value {
    let tools: Option<Vec<String>> =
        serde_json::from_str(&session.tools_enabled).unwrap_or(None);
    let approval: Option<ApprovalConfig> = session
        .approval_config
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok());
    let llm_models: Option<Vec<LlmConfigBlock>> = session
        .llm_models
        .as_deref()
        .and_then(|s| serde_json::from_str::<Vec<LlmConfigBlock>>(s).ok())
        .map(|models| {
            models
                .into_iter()
                .map(|mut m| {
                    m.api_key.clear();
                    m
                })
                .collect()
        });
    let title = session.title;
    // Parse to a real array — see session_to_json.
    let llm_provider_ids: Option<Vec<String>> = session
        .llm_provider_ids
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok());
    serde_json::json!({
        "id": session.id,
        "title": title,
        "mode": session.mode,
        "agent_mode": session.agent_mode,
        "project_id": session.project_id,
        "working_dir": session.working_dir,
        "vision_provider_id": session.vision_provider_id,
        "web_proxy": session.web_proxy,
        "tools_enabled": tools,
        "system_prompt": None::<String>,
        "llm_models": llm_models,
        "llm_provider_ids": llm_provider_ids,
        "approval_config": approval,
        "max_loops": session.max_loops,
        "max_tokens": session.max_tokens,
        "context_budget": session.context_budget,
        "max_memory_rounds": session.max_memory_rounds,
        "memory_file_path": session.memory_file_path,
        "memory_dir": session.memory_dir,
        "skills_dir": session.skills_dir,
        "is_pinned": session.is_pinned.unwrap_or(0) != 0,
        "sort_order": session.sort_order.unwrap_or(0),
        "archived": session.archived.unwrap_or(0) != 0,
        "selected_skills": session
            .selected_skills
            .as_deref()
            .and_then(|s| serde_json::from_str::<Vec<String>>(s).ok())
            .unwrap_or_default(),
        "icon": session.icon.or_else(|| title.chars().next().map(|c| c.to_string())),
        "color": session.color,
        "domain": session.domain,
        "context": session.context,
        "paper_ids": session.paper_ids,
        "created_at": session.created_at,
        "updated_at": session.updated_at,
    })
}

/// Delete an agent session
#[tauri::command]
#[instrument(skip(state))]
pub async fn agent_delete_session(
    state: State<'_, AppState>,
    session_id: String,
) -> Result<(), String> {
    let device_settings = settings_service::load_device_settings(&state.db).await.unwrap_or_default();
    let data_dir = device_settings.data_dir.as_deref().map(std::path::Path::new);
    // Resolve the session's actual memory file with the same path logic the
    // turn runner uses, so per-agent custom memory_dir / memory_file_path
    // sessions get their JSONL deleted too. Fetched before the row is gone.
    let session_paths: Option<(Option<String>, Option<String>)> =
        sqlx::query_as("SELECT memory_dir, memory_file_path FROM chat_sessions WHERE id = ?")
            .bind(&session_id)
            .fetch_optional(&state.db)
            .await
            .map_err(|e| format!("db: {e}"))?;
    let (session_memory_dir, session_memory_file) = session_paths.unwrap_or((None, None));
    let memory_path = agent_memory_path(
        &state.app_data_dir,
        data_dir,
        session_memory_dir.as_deref(),
        device_settings.memory_dir.as_deref(),
        session_memory_file.as_deref(),
        &session_id,
    );
    let _ = std::fs::remove_file(&memory_path);
    let _ = std::fs::remove_file(memory_path.with_extension("jsonl.meta"));

    // The session's automatic workspace goes with it: its contents are scratch
    // by definition, and leaving one directory per deleted session behind would
    // grow the app data dir forever. Never fatal — the row is what matters.
    let workspace = session_workspace_dir(&state.app_data_dir, &session_id);
    if workspace.is_dir() {
        if let Err(e) = std::fs::remove_dir_all(&workspace) {
            warn!(session_id=%session_id, error=%e, "remove session workspace failed");
        }
    }

    sqlx::query("DELETE FROM tool_executions WHERE session_id = ?")
        .bind(&session_id)
        .execute(&state.db).await.map_err(|e| format!("db: {e}"))?;
    sqlx::query("DELETE FROM turn_contexts WHERE session_id = ?")
        .bind(&session_id)
        .execute(&state.db).await.map_err(|e| format!("db: {e}"))?;
    sqlx::query("DELETE FROM chat_messages WHERE session_id = ?")
        .bind(&session_id)
        .execute(&state.db).await.map_err(|e| format!("db: {e}"))?;
    sqlx::query("DELETE FROM session_artifacts WHERE session_id = ?")
        .bind(&session_id)
        .execute(&state.db).await.map_err(|e| format!("db: {e}"))?;
    sqlx::query("DELETE FROM session_process_files WHERE session_id = ?")
        .bind(&session_id)
        .execute(&state.db).await.map_err(|e| format!("db: {e}"))?;
    // CRR tables declare no checked FKs: cascade explicitly.
    sqlx::query("DELETE FROM agent_steps WHERE session_id = ?")
        .bind(&session_id)
        .execute(&state.db).await.map_err(|e| format!("db: {e}"))?;
    crate::core::agent_memory_service::delete_for_session(&state.db, &session_id)
        .await.map_err(|e| format!("db: {e}"))?;
    sqlx::query("DELETE FROM chat_sessions WHERE id = ?")
        .bind(&session_id)
        .execute(&state.db).await.map_err(|e| format!("db: {e}"))?;
    Ok(())
}

/// Fetch the system-prompt snapshot stored for a user message's turn (the
/// "查看本轮上下文" viewer). None for turns predating the snapshot feature.
#[tauri::command]
pub async fn agent_get_turn_context(
    state: State<'_, AppState>,
    message_id: String,
) -> Result<Option<serde_json::Value>, String> {
    let row: Option<(String, Option<String>, String)> = sqlx::query_as(
        "SELECT system_prompt, history, created_at FROM turn_contexts WHERE message_id = ? ORDER BY created_at DESC LIMIT 1"
    )
    .bind(&message_id)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| format!("db: {e}"))?;
    Ok(row.map(|(system_prompt, history, created_at)| serde_json::json!({
        "system_prompt": system_prompt,
        "history": history,
        "created_at": created_at,
    })))
}

/// Respond to a pending tool approval.
/// decision: "approve" (modified_args, when present, replaces the tool
/// arguments), "decline" (turn continues), "decline_guide" (turn continues,
/// guidance text is handed to the agent as feedback), "decline_stop"
/// (ends the whole turn).
#[tauri::command]
#[instrument(skip(state))]
pub async fn agent_approve_tool(
    state: State<'_, AppState>,
    session_id: String,
    tool_call_id: String,
    decision: String,
    guidance: Option<String>,
    modified_args: Option<serde_json::Value>,
) -> Result<(), String> {
    let senders = state.approval_senders.lock().await;
    let tx = senders
        .get(&session_id)
        .ok_or_else(|| "no pending approval for this session".to_string())?;

    // Resolve the approved tool_call id: prefer the id carried by the
    // frontend response; fall back to the approval-request context (the
    // latest tool_approval_required event for this session); None when no
    // correspondence exists — the engine handles None compatibly.
    let resolved_tool_call_id = if !tool_call_id.is_empty() {
        Some(tool_call_id)
    } else {
        pending_approvals()
            .lock()
            .ok()
            .and_then(|m| m.get(&session_id).cloned())
    };
    info!(session_id=%session_id, tool_call_id=?resolved_tool_call_id, decision=%decision, "tool approval response");

    let decision = match decision.as_str() {
        "approve" => match modified_args {
            Some(args) => ApprovalDecision::ModifiedArgs(args),
            None => ApprovalDecision::Approved,
        },
        "decline_guide" => ApprovalDecision::DeclinedWithGuidance(guidance.unwrap_or_default()),
        "decline_stop" => ApprovalDecision::DeclinedStop,
        _ => ApprovalDecision::Declined,
    };
    let response = ApprovalResponse {
        decision,
        tool_call_id: resolved_tool_call_id,
    };

    tx.send(response)
        .map_err(|e| format!("approval channel closed: {e}"))?;
    drop(senders);
    if let Some(live) = state.live_states.lock().await.get_mut(&session_id) {
        live.mark_approval_submitted();
    }
    Ok(())
}

/// Update only the approval config of a session — the quick switch in the
/// chat input. Takes effect on the next turn (the running turn's engine
/// already holds its config).
#[tauri::command]
#[instrument(skip(state))]
pub async fn agent_set_approval_config(
    state: State<'_, AppState>,
    session_id: String,
    approval_config: crate::ai::agent::config::ApprovalConfig,
) -> Result<(), String> {
    let json = serde_json::to_string(&approval_config).map_err(|e| format!("json: {e}"))?;
    sqlx::query("UPDATE chat_sessions SET approval_config = ?, updated_at = ? WHERE id = ?")
        .bind(&json)
        .bind(now_iso())
        .bind(&session_id)
        .execute(&state.db)
        .await
        .map_err(|e| format!("db: {e}"))?;
    Ok(())
}

// ── Settings ──

#[tauri::command]
#[instrument(skip(state))]
pub async fn settings_app_get(
    state: State<'_, AppState>,
) -> Result<crate::core::models::AppSettings, String> {
    settings_service::load_app_settings(&state.db).await
}

#[tauri::command]
#[instrument(skip(state, app, settings))]
pub async fn settings_app_save(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    settings: crate::core::models::AppSettings,
) -> Result<(), String> {
    let previous = settings_service::load_app_settings(&state.db).await?;
    settings_service::save_app_settings(&state.db, &settings).await?;

    // Sync the pet window visibility with the setting. Hiding the ball must
    // also close its overlay windows: a hidden WebView keeps running, so a
    // running turn would otherwise keep creating `pet-status` next to a ball
    // the user explicitly hid.
    if previous.show_pet != settings.show_pet {
        crate::commands::pet::close_pet_overlays(&app);
    }
    if settings.show_pet {
        match app.get_webview_window("pet") {
            Some(pet) => {
                let _ = pet.show();
                let _ = pet.set_focus();
            }
            None => {
                crate::create_pet_window(&app).map_err(|e| format!("failed to create pet window: {e}"))?;
            }
        }
    } else if let Some(pet) = app.get_webview_window("pet") {
        let _ = pet.hide();
    }

    // Notify all webviews that the app settings have changed.
    let _ = app.emit("app:settings_changed", ());

    Ok(())
}

#[tauri::command]
#[instrument(skip(state))]
pub async fn settings_get(
    state: State<'_, AppState>,
    key: String,
) -> Result<Option<String>, String> {
    settings_service::get_setting(&state.db, &key).await
}

#[tauri::command]
#[instrument(skip(state))]
pub async fn settings_set(
    state: State<'_, AppState>,
    key: String,
    value: String,
) -> Result<(), String> {
    settings_service::set_setting(&state.db, &key, &value).await
}

#[tauri::command]
#[instrument(skip(state))]
pub async fn settings_get_all(
    state: State<'_, AppState>,
) -> Result<Vec<crate::core::models::Setting>, String> {
    settings_service::get_all_settings(&state.db).await
}

#[tauri::command]
pub async fn settings_get_data_dir(
    state: State<'_, AppState>,
) -> Result<String, String> {
    let device_settings = settings_service::load_device_settings(&state.db).await?;
    Ok(device_settings
        .data_dir
        .map(PathBuf::from)
        .unwrap_or_else(|| state.app_data_dir.clone())
        .to_string_lossy()
        .to_string())
}

#[tauri::command]
#[instrument(skip(state))]
pub async fn settings_set_data_dir(
    state: State<'_, AppState>,
    path: String,
) -> Result<(), String> {
    let mut device_settings = settings_service::load_device_settings(&state.db).await?;
    device_settings.data_dir = Some(path);
    settings_service::save_device_settings(&state.db, &device_settings).await
}

#[tauri::command]
pub async fn settings_validate_llm(
    provider: String,
    api_key: String,
    base_url: String,
    model: String,
    proxy: Option<String>,
) -> Result<bool, String> {
    let provider = match provider.to_lowercase().as_str() {
        "openai" => llm::LlmProvider::OpenAI,
        "anthropic" => llm::LlmProvider::Anthropic,
        "deepseek" => llm::LlmProvider::DeepSeek,
        "siliconflow" => llm::LlmProvider::SiliconFlow,
        "ollama" => llm::LlmProvider::Ollama,
        "qwen" => llm::LlmProvider::Qwen,
        "zhipu" => llm::LlmProvider::Zhipu,
        "kimi" => llm::LlmProvider::Kimi,
        "gemini" => llm::LlmProvider::Gemini,
        _ => return Err(format!("unknown provider: {provider}")),
    };

    let config = llm::LlmConfig {
        provider,
        api_key,
        base_url,
        model,
        proxy,
        max_tokens: 100,
        temperature: 0.0,
        is_vision: false,
        reasoning_passthrough: None,
        extra_body: None,
    };

    settings_service::validate_llm_config(&config).await
}

/// List the models an API key can currently use, via the OpenAI-compatible
/// `GET {base_url}/models` endpoint (supported by DeepSeek/Kimi/Qwen/Zhipu and
/// friends). Onboarding uses it to offer the provider's LIVE catalog instead
/// of a hardcoded list that goes stale.
#[tauri::command]
#[instrument(skip_all)] // never log the api key
pub async fn settings_list_models(
    api_key: String,
    base_url: String,
    proxy: Option<String>,
) -> Result<Vec<String>, String> {
    let mut builder = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(15));
    if let Some(p) = proxy.as_deref().map(str::trim).filter(|p| !p.is_empty()) {
        let proxy = reqwest::Proxy::all(p).map_err(|e| format!("invalid proxy: {e}"))?;
        builder = builder.proxy(proxy);
    }
    let client = builder.build().map_err(|e| format!("failed to build client: {e}"))?;
    let url = format!("{}/models", base_url.trim_end_matches('/'));
    let resp = client
        .get(&url)
        .bearer_auth(api_key)
        .send()
        .await
        .map_err(|e| format!("获取模型列表失败: {e}"))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(format!("获取模型列表失败: HTTP {status}"));
    }
    let body: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| format!("模型列表响应解析失败: {e}"))?;
    let mut ids: Vec<String> = body
        .get("data")
        .and_then(|d| d.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|m| m.get("id").and_then(|id| id.as_str()).map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    ids.sort();
    ids.dedup();
    if ids.is_empty() {
        return Err("厂商返回了空的模型列表".to_string());
    }
    Ok(ids)
}

#[tauri::command]
pub async fn settings_get_memory_dir(
    state: State<'_, AppState>,
) -> Result<String, String> {
    let device_settings = settings_service::load_device_settings(&state.db).await?;
    let base = device_settings
        .data_dir
        .as_deref()
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| state.app_data_dir.clone());
    Ok(device_settings.memory_dir.unwrap_or_else(|| default_memory_dir(&base).to_string_lossy().to_string()))
}

#[tauri::command]
pub async fn settings_get_skills_dir(
    state: State<'_, AppState>,
) -> Result<String, String> {
    let device_settings = settings_service::load_device_settings(&state.db).await?;
    let base = device_settings
        .data_dir
        .as_deref()
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| state.app_data_dir.clone());
    Ok(device_settings.skills_dir.unwrap_or_else(|| default_skills_dir(&base).to_string_lossy().to_string()))
}

#[tauri::command]
pub async fn settings_ensure_directories(
    state: State<'_, AppState>,
) -> Result<(), String> {
    let device_settings = settings_service::load_device_settings(&state.db).await?;
    let base = device_settings
        .data_dir
        .as_deref()
        .map(PathBuf::from)
        .unwrap_or_else(|| state.app_data_dir.clone());
    let dirs = [
        Some(base.clone()),
        device_settings.memory_dir.map(PathBuf::from).or_else(|| Some(default_memory_dir(&base))),
        device_settings.skills_dir.map(PathBuf::from).or_else(|| Some(default_skills_dir(&base))),
    ];
    for dir in dirs.into_iter().flatten() {
        if !dir.as_os_str().is_empty() {
            std::fs::create_dir_all(&dir).map_err(|e| format!("create dir {}: {e}", dir.display()))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod workspace_guard_tests {
    use super::is_forbidden_working_dir;

    #[test]
    fn app_data_children_and_ancestors_are_forbidden_workspaces() {
        let root = tempfile::tempdir().unwrap();
        let app_data = root.path().join("com.siku.reader");
        let memory = app_data.join("memory");
        let project = root.path().join("project");
        std::fs::create_dir_all(&memory).unwrap();
        std::fs::create_dir_all(&project).unwrap();

        assert!(is_forbidden_working_dir(&app_data, &app_data));
        assert!(is_forbidden_working_dir(&memory, &app_data));
        assert!(is_forbidden_working_dir(root.path(), &app_data));
        let auto = app_data.join("agent_workspaces").join("session-1");
        std::fs::create_dir_all(&auto).unwrap();
        assert!(!is_forbidden_working_dir(&auto, &app_data));
        assert!(!is_forbidden_working_dir(&project, &app_data));
    }
}

#[cfg(test)]
mod history_image_tests {
    use super::strip_old_history_images;
    use crate::ai::llm::ChatMessage;

    fn msg(role: &str, image: bool) -> ChatMessage {
        ChatMessage {
            reasoning_content: None,
            role: role.to_string(),
            content: format!("{role}-text"),
            attachments: image.then(|| "[]".to_string()),
            tool_calls: None,
            tool_call_id: None,
            name: None,
        }
    }

    #[test]
    fn strips_images_older_than_recent_user_turns() {
        let mut history = vec![
            msg("user", true),
            msg("assistant", false),
            msg("user", true),
            msg("assistant", false),
            msg("user", true),
            msg("assistant", false),
        ];
        strip_old_history_images(&mut history, 2);
        assert!(history[0].attachments.is_none());
        assert!(history[0].content.contains("较早的图片已省略"));
        assert!(history[2].attachments.is_some());
        assert!(history[4].attachments.is_some());
    }
}

#[cfg(test)]
mod artifact_context_tests {
    use super::expand_remote_artifact_context;

    #[tokio::test]
    async fn compact_artifact_reference_expands_with_text_and_local_blob() {
        let dir = std::env::current_dir()
            .unwrap()
            .join("target")
            .join(format!("artifact-context-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query(
            "CREATE TABLE remote_artifacts (
                artifact_id TEXT PRIMARY KEY NOT NULL DEFAULT '',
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
                created_at TEXT NOT NULL DEFAULT ''
            )",
        )
        .execute(&db)
        .await
        .unwrap();
        let bytes = b"hello artifact";
        let hash = crate::file_store::sha256_hex(bytes);
        let rel = crate::file_store::write_blob(&dir, bytes, "pdf").unwrap();
        assert!(rel.ends_with(".pdf"));
        let uri = crate::core::artifact_service::artifact_uri(&hash, "pdf");
        sqlx::query(
            "INSERT INTO remote_artifacts (artifact_id, name, hash, ext, extracted_text)
             VALUES (?, 'a.pdf', ?, 'pdf', '文件正文')",
        )
        .bind(&uri)
        .bind(&hash)
        .execute(&db)
        .await
        .unwrap();

        let expanded = expand_remote_artifact_context(
            &db,
            &dir,
            &format!("请总结（附件《a.pdf》，引用：{uri}）"),
        )
        .await;
        assert!(expanded.contains("文件正文"));
        assert!(expanded.contains("本机文件"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
