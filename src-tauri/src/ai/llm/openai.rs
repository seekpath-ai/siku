use async_trait::async_trait;
use reqwest::Client;
use tracing::{info, instrument};

use super::{ChatMessage, ImagePart, LlmClient, LlmConfig, LlmResponse, StreamEvent, ToolCall, ToolDefinition};

/// Wrap a request error with a connectivity hint when the failure looks like a
/// network/proxy problem — the most common cause is a configured local proxy
/// (e.g. http://127.0.0.1:7890) that is not actually running.
fn connection_error(context: &str, err: &reqwest::Error, config: &LlmConfig) -> String {
    let is_conn = err.is_connect() || err.is_timeout();
    let mut msg = format!("{context}: {err}");
    if is_conn {
        match config.proxy.as_deref() {
            Some(p) if !p.is_empty() => {
                msg.push_str(&format!(
                    " — cannot reach the server (proxy configured: {p}; ensure the proxy is running or clear the proxy setting)"
                ));
            }
            _ => {
                msg.push_str(" — cannot reach the server, check your network connection");
            }
        }
    }
    msg
}

/// OpenAI-compatible client (covers OpenAI, DeepSeek, SiliconFlow)
pub struct OpenAiClient {
    config: LlmConfig,
    http: Client,
}

impl OpenAiClient {
    pub fn new(config: LlmConfig) -> Result<Self, String> {
        // No total timeout: it would kill long streaming generations mid-response
        // (surfacing as "error decoding response body"). Time out on connect and
        // on per-read stalls only, so generation may run as long as data flows.
        let mut builder = Client::builder()
            .connect_timeout(std::time::Duration::from_secs(15))
            .read_timeout(std::time::Duration::from_secs(300))
            .tcp_keepalive(std::time::Duration::from_secs(30));

        if let Some(ref proxy) = config.proxy {
            if !proxy.is_empty() {
                let proxy = reqwest::Proxy::all(proxy).map_err(|e| format!("invalid proxy: {e}"))?;
                builder = builder.proxy(proxy);
            }
        }

        let http = builder.build().map_err(|e| format!("failed to build HTTP client: {e}"))?;

        Ok(Self { config, http })
    }

    fn chat_url(&self) -> String {
        format!("{}/chat/completions", self.config.base_url.trim_end_matches('/'))
    }
}

/// Parse a streaming `usage` object into (tokens_in, tokens_in_hit, tokens_out).
///
/// NOTE: `usage` is a serde_json Map, whose [] indexing PANICS on a missing
/// key ("no entry found for key"). Providers differ in which fields they send
/// (Kimi k3 omits the cache fields DeepSeek has), so lookups must use .get().
fn parse_stream_usage(usage: &serde_json::Map<String, serde_json::Value>) -> (u32, u32, u32) {
    let get_u64 = |key: &str| usage.get(key).and_then(|v| v.as_u64());
    let tokens_in = get_u64("prompt_tokens").unwrap_or(0) as u32;
    let tokens_out = get_u64("completion_tokens").unwrap_or(0) as u32;
    // Some providers (e.g. DeepSeek) split prompt tokens into cache hit/miss.
    let tokens_in_hit = get_u64("prompt_cache_hit_tokens")
        .or_else(|| get_u64("cache_read_input_tokens"))
        .unwrap_or(0) as u32;
    (tokens_in, tokens_in_hit, tokens_out)
}

/// 把 `LlmConfig.extra_body`（JSON 对象）的键值合并进请求体顶层——用户可用它
/// 传 `reasoning_effort`、`thinking` 等 provider 扩展参数。允许覆盖默认字段
/// （如 temperature），但 messages/stream/stream_options/tools 是代码构造的
/// 核心字段，冲突时以代码构造的为准（对应键被跳过）。
fn apply_extra_body(body: &mut serde_json::Value, extra: &Option<serde_json::Value>) {
    const PROTECTED: [&str; 4] = ["messages", "stream", "stream_options", "tools"];
    let Some(extra_obj) = extra.as_ref().and_then(|v| v.as_object()) else {
        return;
    };
    let Some(obj) = body.as_object_mut() else {
        return;
    };
    for (k, v) in extra_obj {
        if PROTECTED.contains(&k.as_str()) {
            continue;
        }
        obj.insert(k.clone(), v.clone());
    }
}

#[cfg(test)]
mod tests {
    use super::{message_to_openai_json, parse_stream_usage};
    use crate::ai::llm::ChatMessage;

    fn assistant(reasoning: Option<&str>) -> ChatMessage {
        ChatMessage {
            role: "assistant".into(),
            content: "answer".into(),
            attachments: None,
            tool_calls: None,
            tool_call_id: None,
            name: None,
            reasoning_content: reasoning.map(|r| r.to_string()),
        }
    }

    /// DeepSeek's thinking models 400 when earlier assistant reasoning is
    /// missing from a request that carries `tools`, so the field must actually
    /// leave the client when the provider wants it.
    #[test]
    fn reasoning_is_sent_when_enabled() {
        let json = message_to_openai_json(&assistant(Some("thinking hard")), true);
        assert_eq!(json["reasoning_content"], serde_json::json!("thinking hard"));
        assert_eq!(json["content"], serde_json::json!("answer"));
    }

    /// …and stays out otherwise, because most providers neither expect nor
    /// accept the field (legacy `deepseek-reasoner` rejected it outright).
    #[test]
    fn reasoning_is_dropped_when_disabled_or_empty() {
        let off = message_to_openai_json(&assistant(Some("thinking hard")), false);
        assert!(off.get("reasoning_content").is_none(), "{off}");
        let blank = message_to_openai_json(&assistant(Some("   ")), true);
        assert!(blank.get("reasoning_content").is_none(), "{blank}");
        let none = message_to_openai_json(&assistant(None), true);
        assert!(none.get("reasoning_content").is_none(), "{none}");
    }

    #[test]
    fn usage_with_deepseek_cache_fields() {
        let usage = serde_json::json!({
            "prompt_tokens": 100,
            "completion_tokens": 20,
            "prompt_cache_hit_tokens": 64,
            "prompt_cache_miss_tokens": 36,
        });
        let (i, hit, o) = parse_stream_usage(usage.as_object().unwrap());
        assert_eq!((i, hit, o), (100, 64, 20));
    }

    #[test]
    fn usage_without_cache_fields_does_not_panic() {
        // Kimi k3 sends no cache fields; indexing the Map with [] would panic.
        let usage = serde_json::json!({ "prompt_tokens": 42, "completion_tokens": 7 });
        let (i, hit, o) = parse_stream_usage(usage.as_object().unwrap());
        assert_eq!((i, hit, o), (42, 0, 7));
    }
}

/// Convert a ChatMessage to the JSON shape expected by OpenAI-compatible APIs.
/// When attachments are present, content becomes a block array with a leading
/// text block followed by image_url blocks.
fn message_to_openai_json(msg: &ChatMessage, include_reasoning: bool) -> serde_json::Value {
    let mut obj = serde_json::Map::new();
    obj.insert("role".to_string(), serde_json::Value::String(msg.role.clone()));

    if let Some(attachments_json) = &msg.attachments {
        let mut content_blocks: Vec<serde_json::Value> = Vec::new();
        if !msg.content.is_empty() {
            content_blocks.push(serde_json::json!({"type": "text", "text": msg.content}));
        }
        if let Ok(attachments) = serde_json::from_str::<Vec<crate::ai::llm::ImageAttachment>>(attachments_json) {
            for att in &attachments {
                // History may carry formats the backend cannot decode or
                // images larger than the provider's dimension limit. Normalize
                // at build time; tall screenshots may expand into tiles.
                for att in crate::ai::llm::sanitize_attachments_for_vision(att) {
                    content_blocks.push(serde_json::json!({
                        "type": "image_url",
                        "image_url": { "url": format!("data:{};base64,{}", att.mime, att.base64) },
                    }));
                }
            }
        }
        obj.insert("content".to_string(), serde_json::Value::Array(content_blocks));
    } else {
        obj.insert("content".to_string(), serde_json::Value::String(msg.content.clone()));
    }

    if let Some(ref tool_calls) = msg.tool_calls {
        obj.insert("tool_calls".to_string(), serde_json::to_value(tool_calls).unwrap_or_default());
    }
    if let Some(ref tool_call_id) = msg.tool_call_id {
        obj.insert("tool_call_id".to_string(), serde_json::Value::String(tool_call_id.clone()));
    }
    if let Some(ref name) = msg.name {
        obj.insert("name".to_string(), serde_json::Value::String(name.clone()));
    }
    // DeepSeek's thinking models require every earlier assistant message's
    // reasoning back (400 otherwise, whenever the request carries `tools`) and
    // concatenate it into the context — that is how the model continues its
    // previous train of thought instead of starting over. Providers that do not
    // want it never see the field (see `passes_reasoning_back`).
    if include_reasoning {
        if let Some(reasoning) = msg.reasoning_content.as_deref().filter(|r| !r.trim().is_empty()) {
            obj.insert("reasoning_content".to_string(), serde_json::Value::String(reasoning.to_string()));
        }
    }

    serde_json::Value::Object(obj)
}

#[async_trait]
impl LlmClient for OpenAiClient {
    #[instrument(skip(self, messages, tools))]
    async fn chat_completion(
        &self,
        messages: &[ChatMessage],
        tools: &[ToolDefinition],
    ) -> Result<LlmResponse, String> {
        let mut body = serde_json::json!({
            "model": self.config.model,
            "messages": messages.iter()
                .map(|m| message_to_openai_json(m, self.config.passes_reasoning_back()))
                .collect::<Vec<_>>(),
            "tools": tools,
            "max_tokens": self.config.max_tokens,
            "temperature": self.config.temperature,
        });
        apply_extra_body(&mut body, &self.config.extra_body);

        let resp = self
            .http
            .post(self.chat_url())
            .header("Authorization", format!("Bearer {}", self.config.api_key))
            .header("Content-Type", "application/json")
            .json(&body)
            .send()
            .await
            .map_err(|e| connection_error("LLM request failed", &e, &self.config))?;

        let status = resp.status();
        let body_text = resp.text().await.map_err(|e| format!("read response: {e}"))?;

        if !status.is_success() {
            return Err(format!("LLM API error ({status}): {body_text}"));
        }

        let json: serde_json::Value =
            serde_json::from_str(&body_text).map_err(|e| format!("parse response: {e}"))?;

        let choice = &json["choices"][0];
        let msg = &choice["message"];
        let usage = &json["usage"];

        // content 为空就返回空：思考模型的 reasoning_content 不是正文，回退到它
        // 会让翻译/问答等调用方把思考过程当结果用。空正文 + finish_reason="length"
        // 即推理耗尽输出额度的典型信号，由调用方据此报错。
        let content = msg["content"].as_str().unwrap_or("").to_string();
        let finish_reason = choice["finish_reason"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string());
        // Log raw message keys for debugging
        if let Some(obj) = msg.as_object() {
            let keys: Vec<&str> = obj.keys().map(|k| k.as_str()).collect();
            info!(
                provider = "openai-compatible",
                model = %self.config.model,
                msg_keys = ?keys,
                content_len = content.len(),
                "LLM response message fields"
            );
        }

        let tool_calls: Option<Vec<ToolCall>> = msg
            .get("tool_calls")
            .and_then(|tc| serde_json::from_value(tc.clone()).ok());

        let tokens_in = usage["prompt_tokens"].as_u64().unwrap_or(0) as u32;
        let tokens_out = usage["completion_tokens"].as_u64().unwrap_or(0) as u32;

        let preview_limit = crate::core::settings_service::cached_settings()
            .log_llm_response_preview_max_chars
            .max(1) as usize;
        let body_preview = match body_text.char_indices().nth(preview_limit) {
            Some((idx, _)) => &body_text[..idx],
            None => &body_text,
        };
        info!(
            provider = "openai-compatible",
            model = %self.config.model,
            tokens_in,
            tokens_out,
            content_len = content.len(),
            response_preview = %body_preview,
            "LLM completion finished"
        );

        Ok(LlmResponse {
            content,
            tool_calls,
            tokens_in,
            tokens_out,
            model: self.config.model.clone(),
            finish_reason,
        })
    }

    async fn chat_completion_vision(
        &self,
        system: &str,
        user: &str,
        images: &[ImagePart],
    ) -> Result<LlmResponse, String> {
        let mut content: Vec<serde_json::Value> = Vec::new();
        if !user.is_empty() {
            content.push(serde_json::json!({"type": "text", "text": user}));
        }
        for img in crate::ai::llm::sanitize_image_parts_for_vision(images) {
            content.push(serde_json::json!({
                "type": "image_url",
                "image_url": { "url": format!("data:{};base64,{}", img.mime, img.base64) },
            }));
        }
        let mut messages: Vec<serde_json::Value> = Vec::new();
        if !system.is_empty() {
            messages.push(serde_json::json!({"role": "system", "content": system}));
        }
        messages.push(serde_json::json!({"role": "user", "content": content}));

        let mut body = serde_json::json!({
            "model": self.config.model,
            "messages": messages,
            "max_tokens": self.config.max_tokens,
            "temperature": self.config.temperature,
        });
        apply_extra_body(&mut body, &self.config.extra_body);

        let resp = self
            .http
            .post(self.chat_url())
            .header("Authorization", format!("Bearer {}", self.config.api_key))
            .header("Content-Type", "application/json")
            .json(&body)
            .send()
            .await
            .map_err(|e| connection_error("LLM vision request failed", &e, &self.config))?;

        let status = resp.status();
        let body_text = resp.text().await.map_err(|e| format!("read response: {e}"))?;
        if !status.is_success() {
            return Err(format!("LLM API error ({status}): {body_text}"));
        }
        let json: serde_json::Value =
            serde_json::from_str(&body_text).map_err(|e| format!("parse response: {e}"))?;
        let choice = &json["choices"][0];
        let msg = &choice["message"];
        // 同上：content 为空就返回空，不回退到 reasoning_content——否则调用方
        // 会把思考过程当成图片描述。
        let content = msg["content"].as_str().unwrap_or("").to_string();
        let finish_reason = choice["finish_reason"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string());
        let tokens_in = json["usage"]["prompt_tokens"].as_u64().unwrap_or(0) as u32;
        let tokens_out = json["usage"]["completion_tokens"].as_u64().unwrap_or(0) as u32;
        Ok(LlmResponse {
            content,
            tool_calls: None,
            tokens_in,
            tokens_out,
            model: self.config.model.clone(),
            finish_reason,
        })
    }

    #[instrument(skip(self, messages, tools, sender))]
    async fn chat_completion_stream(
        &self,
        messages: &[ChatMessage],
        tools: &[ToolDefinition],
        sender: tokio::sync::mpsc::UnboundedSender<StreamEvent>,
    ) -> Result<(), String> {
        let mut body = serde_json::json!({
            "model": self.config.model,
            "messages": messages.iter()
                .map(|m| message_to_openai_json(m, self.config.passes_reasoning_back()))
                .collect::<Vec<_>>(),
            "tools": tools,
            "max_tokens": self.config.max_tokens,
            "temperature": self.config.temperature,
            "stream": true,
            "stream_options": { "include_usage": true },
        });
        apply_extra_body(&mut body, &self.config.extra_body);

        let resp = self
            .http
            .post(self.chat_url())
            .header("Authorization", format!("Bearer {}", self.config.api_key))
            .header("Content-Type", "application/json")
            .json(&body)
            .send()
            .await
            .map_err(|e| connection_error("LLM stream request failed", &e, &self.config))?;

        let status = resp.status();
        if !status.is_success() {
            let body_text = resp.text().await.unwrap_or_default();
            return Err(format!("LLM API error ({status}): {body_text}"));
        }

        use futures::StreamExt;
        let mut stream = resp.bytes_stream();
        let mut line_buf = bytes::BytesMut::new();
        let mut json_buf = String::new();

        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| format!("stream read error: {e}"))?;
            line_buf.extend_from_slice(&chunk);

            // Process complete lines only, so a multi-byte UTF-8 char split across
            // chunk boundaries is never converted to lossy text.
            while let Some(pos) = line_buf.iter().position(|&b| b == b'\n') {
                let line_bytes = line_buf.split_to(pos + 1);
                // Drop trailing ASCII whitespace (newline and any \r for CRLF).
                // trim_ascii_end() is only stable since Rust 1.80 (MSRV 1.78).
                let line = &line_bytes[..line_bytes
                    .iter()
                    .rposition(|b| !b.is_ascii_whitespace())
                    .map(|i| i + 1)
                    .unwrap_or(0)];
                let line = String::from_utf8_lossy(line).trim().to_string();

                if line.is_empty() || line == "data: [DONE]" {
                    continue;
                }

                // Some providers send JSON over multiple SSE data lines; buffer until parseable.
                if let Some(data) = line.strip_prefix("data: ") {
                    json_buf.push_str(data);
                    let json: serde_json::Value = match serde_json::from_str(&json_buf) {
                        Ok(v) => {
                            json_buf.clear();
                            v
                        }
                        Err(_) => continue,
                    };

                    // OpenAI sends a final chunk with empty choices and usage info
                    // when stream_options.include_usage is true.
                    if let Some(usage) = json["usage"].as_object() {
                        let (tokens_in, tokens_in_hit, tokens_out) = parse_stream_usage(usage);
                        if tokens_in > 0 || tokens_out > 0 {
                            let _ = sender.send(StreamEvent {
                                event_type: "usage".to_string(),
                                content: None,
                                tool_call: None,
                                usage: Some(super::LlmUsage { tokens_in, tokens_in_hit, tokens_out }),
                            });
                        }
                    }

                    let choices = match json["choices"].as_array() {
                        Some(c) if !c.is_empty() => c,
                        _ => continue,
                    };
                    let delta = &choices[0]["delta"];

                    // Reasoning delta (from reasoning models like DeepSeek-R1 / o1)
                    if let Some(reasoning) = delta["reasoning_content"].as_str() {
                        if !reasoning.is_empty() {
                            let _ = sender.send(StreamEvent {
                                event_type: "reasoning".to_string(),
                                content: Some(reasoning.to_string()),
                                tool_call: None,
                                usage: None,
                            });
                        }
                    }

                    // Content delta
                    if let Some(content) = delta["content"].as_str() {
                        if !content.is_empty() {
                            let _ = sender.send(StreamEvent {
                                event_type: "delta".to_string(),
                                content: Some(content.to_string()),
                                tool_call: None,
                                usage: None,
                            });
                        }
                    }

                    // Tool call delta
                    if let Some(tc_deltas) = delta["tool_calls"].as_array() {
                        for tc in tc_deltas {
                            let index = tc["index"].as_u64().unwrap_or(0) as u32;
                            let id = tc["id"].as_str().map(|s| s.to_string());
                            let func_name = tc["function"]["name"].as_str().map(|s| s.to_string());
                            let func_args = tc["function"]["arguments"].as_str().map(|s| s.to_string());

                            let _ = sender.send(StreamEvent {
                                event_type: "tool_call_delta".to_string(),
                                content: None,
                                tool_call: Some(super::ToolCallDelta {
                                    index,
                                    id,
                                    function: Some(super::FunctionCallDelta {
                                        name: func_name,
                                        arguments: func_args,
                                    }),
                                }),
                                usage: None,
                            });
                        }
                    }

                    // Finish reason — the engine needs "length" to tell "the
                    // model chose to say nothing" apart from "the completion
                    // budget was exhausted (e.g. by reasoning tokens), so no
                    // content was ever produced".
                    if let Some(fr) = choices[0]["finish_reason"].as_str() {
                        if !fr.is_empty() {
                            let _ = sender.send(StreamEvent {
                                event_type: "finish".to_string(),
                                content: Some(fr.to_string()),
                                tool_call: None,
                                usage: None,
                            });
                        }
                    }
                }
            }
        }

        Ok(())
    }
}
