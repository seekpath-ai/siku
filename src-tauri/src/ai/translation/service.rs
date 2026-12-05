use sqlx::SqlitePool;
use tauri::Emitter;
use tracing::instrument;

use crate::ai::llm::{self, ChatMessage};
use crate::ai::translation::cache;

/// Default system prompt for translation
const TRANSLATION_SYSTEM_PROMPT: &str = "\
You are a professional academic translator. Translate the following text accurately and fluently. \
Preserve technical terms, citations, and formatting. \
If the text contains mathematical formulas, preserve them exactly. \
Output ONLY the translation, no explanations or notes.";

/// Build the translation prompt messages
fn build_translation_messages(text: &str, source: &str, target: &str) -> Vec<ChatMessage> {
    let user_prompt = if source == "auto" {
        format!("Translate the following text to {target}:\n\n{text}", target = lang_name(target))
    } else {
        format!(
            "Translate the following text from {source} to {target}:\n\n{text}",
            source = lang_name(source),
            target = lang_name(target)
        )
    };

    vec![
        ChatMessage { reasoning_content: None,
            role: "system".to_string(),
            content: TRANSLATION_SYSTEM_PROMPT.to_string(),
            attachments: None,
            tool_calls: None,
            tool_call_id: None,
            name: None,
        },
        ChatMessage { reasoning_content: None,
            role: "user".to_string(),
            content: user_prompt,
            attachments: None,
            tool_calls: None,
            tool_call_id: None,
            name: None,
        },
    ]
}

fn build_marked_translation_messages(text: &str, target: &str) -> Vec<ChatMessage> {
    let system = "\
You are a professional academic translator. Translate the whole passage accurately and fluently. \
The input contains markers in the exact form [[BLOCK:id]]. Preserve every marker exactly and in order. \
Do not merge, drop, or rename markers. Output only the translation including the markers.";
    vec![
        ChatMessage { reasoning_content: None, role: "system".to_string(), content: system.to_string(), attachments: None, tool_calls: None, tool_call_id: None, name: None },
        ChatMessage { reasoning_content: None, role: "user".to_string(), content: format!("Translate the following passage to {}:\n\n{}", lang_name(target), text), attachments: None, tool_calls: None, tool_call_id: None, name: None },
    ]
}

/// Translate text, using cache if available
#[instrument(skip(db))]
pub async fn translate_text(
    db: &SqlitePool,
    text: &str,
    source_lang: Option<&str>,
    target_lang: Option<&str>,
    force: bool,
) -> Result<String, String> {
    let target = target_lang.unwrap_or("zh");
    let source = source_lang.unwrap_or("auto");

    // Load LLM config
    let llm_config = crate::core::settings_service::load_llm_config(db).await?;
    let model = llm_config.model.clone();

    if llm_config.api_key.is_empty() && llm_config.provider != llm::LlmProvider::Ollama {
        return Err("模型未配置 API Key，请先在 设置 → 模型 中补全密钥".to_string());
    }

    // Check cache first. `force` is used by the per-block "retranslate"
    // action; it must actually call the model, otherwise the cached old value
    // makes the action a no-op.
    if !force {
        if let Some(cached) = cache::lookup(db, text, target, &model).await? {
            tracing::info!(target, "translation cache hit");
            return Ok(cached);
        }
    }

    // Call LLM
    let client = llm::client::create_llm_client(&llm_config)
        .map_err(|e| format!("failed to create LLM client: {e}"))?;

    let messages = build_translation_messages(text, source, target);
    let resp = client
        .chat_completion(&messages, &[])
        .await
        .map_err(|e| format!("translation failed: {e}"))?;

    // 空译文不得写入缓存：思考模型的推理 token 与正文共享 max_tokens，耗尽时
    // content 为空（finish_reason="length"）。半截/空结果入缓存会毒化后续命中。
    if resp.content.trim().is_empty() {
        return Err(format!(
            "translation produced no content (finish_reason={})：可能是思考模型的推理耗尽了输出额度，请调高该模型的 max_tokens 后重试",
            resp.finish_reason.as_deref().unwrap_or("未知"),
        ));
    }

    // Cache the result
    let _ = cache::store(db, text, target, &resp.content, &model).await;

    Ok(resp.content)
}

/// Stream-translate text. Events are forwarded to the frontend as
/// `translation:event` payloads tagged with `request_id`:
///
/// - `{ "type": "delta",     "content": "<incremental text>" }` while generating
/// - `{ "type": "reasoning", "content": "<thinking>" }` while the model reasons
///   (activity signal for the frontend idle guard; not displayable output)
/// - `{ "type": "done",      "content": "<full translation>" }` on success
/// - `{ "type": "error",     "content": "<message>" }` on failure
///
/// The full translation is ALSO returned as the command result, so the
/// frontend never depends on event delivery order for correctness.
///
/// Cache hits emit a single `done` event and return the cached text.
#[instrument(skip(db, app_handle))]
pub async fn translate_text_stream(
    app_handle: &tauri::AppHandle,
    db: &SqlitePool,
    text: &str,
    source_lang: Option<&str>,
    target_lang: Option<&str>,
    request_id: &str,
) -> Result<String, String> {
    let target = target_lang.unwrap_or("zh");
    let source = source_lang.unwrap_or("auto");

    // Load LLM config
    let llm_config = crate::core::settings_service::load_llm_config(db).await?;
    let model = llm_config.model.clone();

    if llm_config.api_key.is_empty() && llm_config.provider != llm::LlmProvider::Ollama {
        return Err("模型未配置 API Key，请先在 设置 → 模型 中补全密钥".to_string());
    }

    // Check cache first
    if let Some(cached) = cache::lookup(db, text, target, &model).await? {
        tracing::info!(target, "translation cache hit (stream)");
        let _ = app_handle.emit(
            "translation:event",
            serde_json::json!({ "request_id": request_id, "type": "done", "content": cached }),
        );
        return Ok(cached);
    }

    // Stream LLM response
    let client = llm::client::create_llm_client(&llm_config)
        .map_err(|e| format!("failed to create LLM client: {e}"))?;

    let messages = build_translation_messages(text, source, target);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<llm::StreamEvent>();

    // Forward deltas to the frontend while accumulating the full text.
    // Reasoning events are forwarded too (never accumulated): a thinking
    // model can spend minutes reasoning before the first translated token,
    // and the frontend's idle guard needs the activity signal to not
    // mistake that silence for a hung stream.
    let app_clone = app_handle.clone();
    let rid = request_id.to_string();
    let accumulator = tokio::spawn(async move {
        let mut full = String::new();
        let mut finish: Option<String> = None;
        while let Some(event) = rx.recv().await {
            // finish 事件只记录不转发：结束原因在下方统一判定。
            if event.event_type == "finish" {
                finish = event.content;
                continue;
            }
            let kind = match event.event_type.as_str() {
                "delta" => "delta",
                "reasoning" => "reasoning",
                _ => continue,
            };
            if let Some(content) = event.content {
                if kind == "delta" {
                    full.push_str(&content);
                }
                let _ = app_clone.emit(
                    "translation:event",
                    serde_json::json!({
                        "request_id": rid,
                        "type": kind,
                        "content": content,
                    }),
                );
            }
        }
        (full, finish)
    });

    if let Err(e) = client.chat_completion_stream(&messages, &[], tx).await {
        let _ = app_handle.emit(
            "translation:event",
            serde_json::json!({ "request_id": request_id, "type": "error", "content": e }),
        );
        return Err(format!("translation stream failed: {e}"));
    }

    let (full, finish) = accumulator.await.unwrap_or_default();
    // 输出被额度截断（finish_reason="length"）：半截译文不能缓存也不能当结果。
    if finish.as_deref() == Some("length") {
        let msg = "译文被输出额度截断：模型的 max_tokens 已用尽（思考模型的推理也占用该额度），请调高该模型的 max_tokens 后重试";
        let _ = app_handle.emit(
            "translation:event",
            serde_json::json!({
                "request_id": request_id,
                "type": "error",
                "content": msg,
            }),
        );
        return Err(msg.to_string());
    }
    if full.is_empty() {
        let _ = app_handle.emit(
            "translation:event",
            serde_json::json!({
                "request_id": request_id,
                "type": "error",
                "content": "translation produced no content",
            }),
        );
        return Err("translation produced no content".to_string());
    }

    // Cache the result
    let _ = cache::store(db, text, target, &full, &model).await;

    let _ = app_handle.emit(
        "translation:event",
        serde_json::json!({ "request_id": request_id, "type": "done", "content": full }),
    );
    Ok(full)
}

fn lang_name(code: &str) -> &str {
    match code {
        "zh" | "zh-CN" | "zh-TW" => "Chinese (中文)",
        "en" => "English",
        "ja" => "Japanese",
        "ko" => "Korean",
        "fr" => "French",
        "de" => "German",
        _ => code,
    }
}

/// Look up cached translations for a batch of texts without calling the LLM.
/// Used by the reader's compare pane to warm already-translated paragraphs.
pub async fn lookup_cached_batch(
    db: &SqlitePool,
    texts: &[String],
    target_lang: Option<&str>,
) -> Result<Vec<Option<String>>, String> {
    let target = target_lang.unwrap_or("zh");
    let llm_config = crate::core::settings_service::load_llm_config(db).await?;
    let mut out = Vec::with_capacity(texts.len());
    for text in texts {
        out.push(cache::lookup(db, text, target, &llm_config.model).await?);
    }
    Ok(out)
}

/// Batch-translate texts with bounded concurrency, emitting one event per
/// item as `translation:batch-event` payloads tagged with `request_id`:
///
/// - `{ "type": "item",       "index": n, "content": "<translation>" }`
/// - `{ "type": "item-error", "index": n, "content": "<message>" }`
/// - `{ "type": "done", "translated": n, "failed": m, "cancelled": bool }`
///
/// Cache hits are resolved synchronously before any LLM call and emit an
/// `item` event immediately. A failed item never aborts the batch.
async fn save_job_item(
    db: &SqlitePool,
    request_id: &str,
    key: &str,
    source: &str,
    status: &str,
    translated_text: &str,
    error: &str,
) {
    let _ = sqlx::query(
        "INSERT INTO translation_job_items
         (request_id, item_key, source_text, translated_text, status, error, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT(request_id, item_key) DO UPDATE SET
           translated_text = excluded.translated_text,
           status = excluded.status,
           error = excluded.error,
           updated_at = excluded.updated_at",
    )
    .bind(request_id)
    .bind(key)
    .bind(source)
    .bind(translated_text)
    .bind(status)
    .bind(error)
    .bind(crate::core::time::now_iso())
    .execute(db)
    .await;
}

#[instrument(skip(db, app_handle, texts, cancel))]
pub async fn translate_texts_batch(
    app_handle: &tauri::AppHandle,
    db: &SqlitePool,
    texts: Vec<String>,
    target_lang: Option<&str>,
    request_id: &str,
    paper_id: Option<&str>,
    title: Option<&str>,
    keys: Vec<String>,
    kind: &str,
    concurrency: usize,
    cancel: tokio_util::sync::CancellationToken,
) -> Result<(), String> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    let target = target_lang.unwrap_or("zh").to_string();
    let source = "auto";

    if let Some(paper_id) = paper_id.filter(|p| !p.is_empty()) {
        let items_json = serde_json::to_string(&texts).unwrap_or_else(|_| "[]".into());
        let now = crate::core::time::now_iso();
        let _ = sqlx::query(
            "INSERT OR REPLACE INTO translation_jobs
             (request_id, paper_id, title, target_lang, total, done, failed, status, kind, items_json, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, 0, 0, 'running', ?, ?, ?, ?)",
        )
        .bind(request_id)
        .bind(paper_id)
        .bind(title.unwrap_or("翻译"))
        .bind(&target)
        .bind(texts.len() as i64)
        .bind(kind)
        .bind(items_json)
        .bind(&now)
        .bind(&now)
        .execute(db)
        .await;
        let _ = sqlx::query("DELETE FROM translation_job_items WHERE request_id = ?")
            .bind(request_id)
            .execute(db)
            .await;
        for (i, text) in texts.iter().enumerate() {
            let key = keys.get(i).cloned().unwrap_or_else(|| format!("item:{i}"));
            save_job_item(db, request_id, &key, text, "pending", "", "").await;
        }
    }

    let llm_config = crate::core::settings_service::load_llm_config(db).await?;
    if llm_config.api_key.is_empty() && llm_config.provider != llm::LlmProvider::Ollama {
        return Err("模型未配置 API Key，请先在 设置 → 模型 中补全密钥".to_string());
    }
    let model = llm_config.model.clone();
    let client: Arc<dyn llm::LlmClient> = Arc::from(
        llm::client::create_llm_client(&llm_config)
            .map_err(|e| format!("failed to create LLM client: {e}"))?,
    );

    let emit = |payload: serde_json::Value| {
        let mut p = payload;
        p["request_id"] = serde_json::Value::String(request_id.to_string());
        let _ = app_handle.emit("translation:batch-event", p);
    };

    let translated = Arc::new(AtomicUsize::new(0));
    let failed = Arc::new(AtomicUsize::new(0));
    let sem = Arc::new(tokio::sync::Semaphore::new(concurrency.clamp(1, 50)));
    let mut set = tokio::task::JoinSet::new();

    for (index, text) in texts.into_iter().enumerate() {
        if cancel.is_cancelled() {
            break;
        }
        let item_key = keys.get(index).cloned().unwrap_or_else(|| format!("item:{index}"));
        // Empty paragraphs need no call at all.
        if text.trim().is_empty() {
            emit(serde_json::json!({ "type": "item", "index": index, "content": "" }));
            continue;
        }
        // Cache hits resolve inline — no task, no LLM call.
        match cache::lookup(db, &text, &target, &model).await {
            Ok(Some(cached)) => {
                translated.fetch_add(1, Ordering::Relaxed);
                if paper_id.is_some() { save_job_item(db, request_id, &item_key, &text, "done", &cached, "").await; }
                emit(serde_json::json!({ "type": "item", "index": index, "content": cached }));
                continue;
            }
            Ok(None) => {}
            Err(e) => {
                failed.fetch_add(1, Ordering::Relaxed);
                if paper_id.is_some() { save_job_item(db, request_id, &item_key, &text, "error", "", &e).await; }
                emit(serde_json::json!({ "type": "item-error", "index": index, "content": e }));
                continue;
            }
        }
        // Backpressure: wait for a slot before spawning the next task.
        let permit = match sem.clone().acquire_owned().await {
            Ok(p) => p,
            Err(_) => break,
        };
        let client = client.clone();
        let db = db.clone();
        let target = target.clone();
        let model = model.clone();
        let cancel = cancel.clone();
        let translated = translated.clone();
        let failed = failed.clone();
        let app_handle = app_handle.clone();
        let rid = request_id.to_string();
        let save_key = item_key.clone();
        let save_text = text.clone();
        let save_source = paper_id.map(|p| p.to_string());
        set.spawn(async move {
            let _permit = permit;
            let emit = |payload: serde_json::Value| {
                let mut p = payload;
                p["request_id"] = serde_json::Value::String(rid.clone());
                let _ = app_handle.emit("translation:batch-event", p);
            };
            if cancel.is_cancelled() {
                return;
            }
            let messages = if text.contains("[[BLOCK:") {
                build_marked_translation_messages(&text, &target)
            } else {
                build_translation_messages(&text, source, &target)
            };
            let result = tokio::select! {
                _ = cancel.cancelled() => return,
                r = client.chat_completion(&messages, &[]) => r,
            };
            match result {
                Ok(resp)
                    if !resp.content.trim().is_empty()
                        && resp.finish_reason.as_deref() != Some("length") =>
                {
                    let _ = cache::store(&db, &text, &target, &resp.content, &model).await;
                    translated.fetch_add(1, Ordering::Relaxed);
                    if save_source.is_some() {
                        save_job_item(&db, &rid, &save_key, &save_text, "done", &resp.content, "").await;
                    }
                    emit(serde_json::json!({ "type": "item", "index": index, "content": resp.content }));
                }
                Ok(resp) => {
                    failed.fetch_add(1, Ordering::Relaxed);
                    let msg = format!("译文为空或被输出额度截断（finish_reason={}），请调高模型 max_tokens 后重试",
                        resp.finish_reason.as_deref().unwrap_or("未知"));
                    if save_source.is_some() {
                        save_job_item(&db, &rid, &save_key, &save_text, "error", "", &msg).await;
                    }
                    emit(serde_json::json!({
                        "type": "item-error", "index": index,
                        "content": format!("译文为空或被输出额度截断（finish_reason={}），请调高模型 max_tokens 后重试",
                            resp.finish_reason.as_deref().unwrap_or("未知")),
                    }));
                }
                Err(e) => {
                    failed.fetch_add(1, Ordering::Relaxed);
                    if save_source.is_some() {
                        save_job_item(&db, &rid, &save_key, &save_text, "error", "", &e).await;
                    }
                    emit(serde_json::json!({ "type": "item-error", "index": index, "content": e }));
                }
            }
        });
    }

    // Drain: on cancel, in-flight tasks observe the token via select! above.
    while set.join_next().await.is_some() {}

    let translated_count = translated.load(Ordering::Relaxed);
    let failed_count = failed.load(Ordering::Relaxed);
    let cancelled = cancel.is_cancelled();
    if paper_id.is_some() {
        let status = if cancelled { "cancelled" } else if failed_count > 0 { "partial" } else { "done" };
        let _ = sqlx::query(
            "UPDATE translation_jobs SET done = ?, failed = ?, status = ?, updated_at = ? WHERE request_id = ?",
        )
        .bind(translated_count as i64)
        .bind(failed_count as i64)
        .bind(status)
        .bind(crate::core::time::now_iso())
        .bind(request_id)
        .execute(db)
        .await;
    }
    emit(serde_json::json!({
        "type": "done",
        "translated": translated_count,
        "failed": failed_count,
        "cancelled": cancelled,
    }));
    Ok(())
}

/// Flow translation: translate a full semantic paragraph while preserving the
/// `[[BLOCK:id]]` markers used to place each translated segment back under its
/// physical Markdown block.
#[instrument(skip(db))]
pub async fn translate_text_marked(
    db: &SqlitePool,
    text: &str,
    target_lang: Option<&str>,
    force: bool,
) -> Result<String, String> {
    let target = target_lang.unwrap_or("zh");
    let llm_config = crate::core::settings_service::load_llm_config(db).await?;
    let model = llm_config.model.clone();
    if llm_config.api_key.is_empty() && llm_config.provider != llm::LlmProvider::Ollama {
        return Err("模型未配置 API Key，请先在 设置 → 模型 中补全密钥".to_string());
    }
    if !force {
        if let Some(cached) = cache::lookup(db, text, target, &model).await? {
            return Ok(cached);
        }
    }
    let system = "\
You are a professional academic translator. Translate the whole passage accurately and fluently. \
The input contains markers in the exact form [[BLOCK:id]]. Preserve every marker exactly and in order. \
Do not merge, drop, or rename markers. Output only the translation including the markers.";
    let user = format!(
        "Translate the following passage to {}:\n\n{}",
        lang_name(target),
        text
    );
    let messages = vec![
        ChatMessage { reasoning_content: None, role: "system".to_string(), content: system.to_string(), attachments: None, tool_calls: None, tool_call_id: None, name: None },
        ChatMessage { reasoning_content: None, role: "user".to_string(), content: user, attachments: None, tool_calls: None, tool_call_id: None, name: None },
    ];
    let client = llm::client::create_llm_client(&llm_config)
        .map_err(|e| format!("failed to create LLM client: {e}"))?;
    let resp = client.chat_completion(&messages, &[]).await
        .map_err(|e| format!("translation failed: {e}"))?;
    if resp.content.trim().is_empty() {
        return Err(format!(
            "translation produced no content (finish_reason={})：可能是思考模型的推理耗尽了输出额度，请调高该模型的 max_tokens 后重试",
            resp.finish_reason.as_deref().unwrap_or("未知"),
        ));
    }
    let _ = cache::store(db, text, target, &resp.content, &model).await;
    Ok(resp.content)
}

/// Translate table cells in one structured JSON request. The table structure
/// remains entirely local; this function only returns keyed translated text.
#[instrument(skip(db, cells))]
pub async fn translate_table_cells(
    db: &SqlitePool,
    cells: Vec<(String, String)>,
    target_lang: Option<&str>,
    force: bool,
) -> Result<Vec<(String, String)>, String> {
    let target = target_lang.unwrap_or("zh");
    let llm_config = crate::core::settings_service::load_llm_config(db).await?;
    let model = llm_config.model.clone();
    if llm_config.api_key.is_empty() && llm_config.provider != llm::LlmProvider::Ollama {
        return Err("模型未配置 API Key，请先在 设置 → 模型 中补全密钥".to_string());
    }

    let mut result: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    let mut missing: Vec<(String, String)> = Vec::new();
    for (key, text) in &cells {
        if !force {
            if let Ok(Some(cached)) = cache::lookup(db, text, target, &model).await {
                result.insert(key.clone(), cached);
                continue;
            }
        }
        missing.push((key.clone(), text.clone()));
    }
    if missing.is_empty() {
        return Ok(cells.into_iter().map(|(k, t)| {
            let v = result.remove(&k).unwrap_or(t);
            (k, v)
        }).collect());
    }

    let payload = serde_json::json!({
        "target_lang": lang_name(target),
        "cells": missing.iter().map(|(k, t)| serde_json::json!({"key": k, "text": t})).collect::<Vec<_>>(),
    });
    let system = "\
You are a professional academic translator. Translate only the \"text\" values in the supplied JSON. \
Return valid JSON only, in exactly this shape: {\"cells\":[{\"key\":\"...\",\"text\":\"...\"}]}. \
Preserve every key exactly, do not add/remove/merge/rename keys, do not translate numbers, units, code, formulas, or URLs, \
and do not emit Markdown table syntax.";
    let messages = vec![
        ChatMessage { reasoning_content: None, role: "system".to_string(), content: system.to_string(), attachments: None, tool_calls: None, tool_call_id: None, name: None },
        ChatMessage { reasoning_content: None, role: "user".to_string(), content: payload.to_string(), attachments: None, tool_calls: None, tool_call_id: None, name: None },
    ];
    let client = llm::client::create_llm_client(&llm_config)
        .map_err(|e| format!("failed to create LLM client: {e}"))?;
    let resp = client.chat_completion(&messages, &[]).await
        .map_err(|e| format!("table translation failed: {e}"))?;
    if resp.content.trim().is_empty() {
        return Err("table translation produced no content".to_string());
    }
    let raw = resp.content.trim();
    let unfenced = raw
        .strip_prefix("```json").or_else(|| raw.strip_prefix("```"))
        .unwrap_or(raw)
        .trim()
        .trim_end_matches("```")
        .trim();
    let json_text = match (unfenced.find('{'), unfenced.rfind('}')) {
        (Some(start), Some(end)) if end > start => &unfenced[start..=end],
        _ => unfenced,
    };
    let value: serde_json::Value = serde_json::from_str(json_text)
        .map_err(|e| format!("table translation returned invalid JSON: {e}"))?;
    if let Some(arr) = value["cells"].as_array() {
        for item in arr {
            let Some(key) = item["key"].as_str() else { continue };
            let Some(text) = item["text"].as_str() else { continue };
            result.insert(key.to_string(), text.to_string());
        }
    }

    for (key, source) in &missing {
        if let Some(translated) = result.get(key) {
            let _ = cache::store(db, source, target, translated, &model).await;
        }
    }
    // Only return keys the model actually supplied. Omitting a key lets the
    // frontend retry that cell individually instead of silently treating the
    // source text as a completed translation.
    Ok(cells.into_iter().filter_map(|(k, _t)| {
        result.remove(&k).map(|v| (k, v))
    }).collect())
}
