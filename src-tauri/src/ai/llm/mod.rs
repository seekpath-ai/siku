pub mod client;
pub mod openai;
pub mod anthropic;
pub mod ollama;

use serde::{Deserialize, Serialize};

/// Supported LLM providers (all OpenAI-compatible except Anthropic/Ollama)
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum LlmProvider {
    OpenAI,
    Anthropic,
    DeepSeek,
    SiliconFlow,
    Ollama,
    Qwen,
    Zhipu,
    Kimi,
    Gemini,
}

impl std::fmt::Display for LlmProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LlmProvider::OpenAI => write!(f, "openai"),
            LlmProvider::Anthropic => write!(f, "anthropic"),
            LlmProvider::DeepSeek => write!(f, "deepseek"),
            LlmProvider::SiliconFlow => write!(f, "siliconflow"),
            LlmProvider::Ollama => write!(f, "ollama"),
            LlmProvider::Qwen => write!(f, "qwen"),
            LlmProvider::Zhipu => write!(f, "zhipu"),
            LlmProvider::Kimi => write!(f, "kimi"),
            LlmProvider::Gemini => write!(f, "gemini"),
        }
    }
}

/// LLM provider configuration
#[derive(Clone, Serialize, Deserialize)]
pub struct LlmConfig {
    pub provider: LlmProvider,
    pub api_key: String,
    pub base_url: String,
    pub model: String,
    pub proxy: Option<String>,
    pub max_tokens: u32,
    pub temperature: f32,
    pub is_vision: bool,
    /// Whether `reasoning_content` from earlier assistant turns is sent back.
    /// `None` = auto (see `passes_reasoning_back`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_passthrough: Option<bool>,
    /// 合并进请求体顶层的 provider 扩展参数（JSON 对象），如 `reasoning_effort`、
    /// `thinking`。仅 OpenAI 兼容客户端（openai.rs）消费；messages/stream 等核心
    /// 字段以代码构造为准，不允许被覆盖。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra_body: Option<serde_json::Value>,
}

impl LlmConfig {
    /// Should assistant history carry its `reasoning_content` back to the API?
    ///
    /// DeepSeek's thinking models **require** it whenever the request carries
    /// `tools` — their docs state the API returns a 400 otherwise, and that the
    /// passed-back reasoning is concatenated into the context (which is what
    /// lets a model continue its previous train of thought). Other
    /// OpenAI-compatible endpoints generally ignore the field, and legacy
    /// `deepseek-reasoner` rejected it, so the default is narrowed to the real
    /// DeepSeek endpoint and every other provider can opt in explicitly.
    pub fn passes_reasoning_back(&self) -> bool {
        self.reasoning_passthrough.unwrap_or_else(|| {
            matches!(self.provider, LlmProvider::DeepSeek)
                && self.base_url.contains("api.deepseek.com")
        })
    }
}

impl std::fmt::Debug for LlmConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LlmConfig")
            .field("provider", &self.provider)
            .field("api_key", &crate::core::redact::redact_api_key(&self.api_key))
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("proxy", &self.proxy)
            .field("max_tokens", &self.max_tokens)
            .field("temperature", &self.temperature)
            .field("is_vision", &self.is_vision)
            .field("reasoning_passthrough", &self.passes_reasoning_back())
            .finish()
    }
}

impl Default for LlmConfig {
    fn default() -> Self {
        Self {
            provider: LlmProvider::DeepSeek,
            api_key: String::new(),
            base_url: "https://api.deepseek.com/v1".to_string(),
            model: "deepseek-v4-flash".to_string(),
            // Deliberately no proxy default: a baked-in local proxy (the old
            // 127.0.0.1:7890 default) silently broke requests whenever that
            // proxy was not running. Proxy must come from explicit config.
            proxy: None,
            // 思考模型的推理 token 与正文共享该额度：4096 对思考模型过低
            // （推理即可耗尽全部额度导致正文为空）。默认取 32768——上限而非
            // 目标，给足不浪费；不取更高是因为部分 provider 校验它不超过
            // 模型输出硬上限（Claude Sonnet 4 为 64000、Kimi 部分模型 32768）。
            max_tokens: 32768,
            temperature: 0.7,
            is_vision: false,
            reasoning_passthrough: None,
            extra_body: None,
        }
    }
}

/// A chat message in the conversation
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: String,
    pub content: String,
    /// JSON array of ImageAttachment; only user messages should carry images.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attachments: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCall>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The model's chain of thought for this assistant message.
    ///
    /// DeepSeek's thinking models require it back on every request that carries
    /// `tools` (400 otherwise) and concatenate it into the context, which is
    /// what lets a model carry on its previous reasoning across tool calls and
    /// turns. Only sent when the provider wants it — see
    /// `LlmConfig::passes_reasoning_back`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
}

/// An image payload (base64) for vision requests.
#[derive(Clone, Serialize, Deserialize)]
pub struct ImagePart {
    pub mime: String,
    pub base64: String,
}

/// An image attachment carried on a chat message.
#[derive(Clone, Serialize, Deserialize)]
pub struct ImageAttachment {
    pub mime: String,
    pub base64: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

// Custom Debug for the two base64-carrying structs: tracing's #[instrument]
// records args via Debug, and a derived impl dumps the whole payload
// (megabytes) into the log on every agent_send_message. Log the size instead.
impl std::fmt::Debug for ImagePart {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ImagePart")
            .field("mime", &self.mime)
            .field("base64_len", &self.base64.len())
            .finish()
    }
}

impl std::fmt::Debug for ImageAttachment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ImageAttachment")
            .field("mime", &self.mime)
            .field("base64_len", &self.base64.len())
            .field("name", &self.name)
            .finish()
    }
}

/// MIME types that OpenAI-compatible vision backends decode reliably
/// (verified against production: png/jpeg/gif/bmp pass; webp is rejected
/// with "Failed to load image or audio file" on vLLM builds without webp
/// support).
pub fn is_vision_safe_mime(mime: &str) -> bool {
    matches!(mime, "image/png" | "image/jpeg" | "image/gif" | "image/bmp")
}

/// Decode an image and re-encode it as PNG. Returns None when decoding
/// fails (unknown format or codec not compiled in).
pub fn transcode_image_to_png(bytes: &[u8]) -> Option<Vec<u8>> {
    let img = image::load_from_memory(bytes).ok()?;
    let mut out = Vec::new();
    img.write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
        .ok()?;
    Some(out)
}

/// Largest edge sent to a vision provider. Keep headroom under common
/// provider limits (the production error was "width and height must each be
/// at most 8192 pixels"); 2048 also keeps base64 payloads small.
pub const MAX_VISION_IMAGE_EDGE: u32 = 2048;
/// Vertical overlap between adjacent tiles of a tall screenshot.
const VISION_TILE_OVERLAP: u32 = 128;
/// Bound the number of images produced from one extremely tall screenshot.
const MAX_VISION_TILES: u32 = 6;

fn encode_png_base64(img: &image::DynamicImage) -> Option<String> {
    use base64::Engine as _;
    let mut out = Vec::new();
    img.write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
        .ok()?;
    Some(base64::engine::general_purpose::STANDARD.encode(out))
}

fn make_image_attachment(
    img: &image::DynamicImage,
    mime: &str,
    name: Option<String>,
) -> Option<ImageAttachment> {
    Some(ImageAttachment {
        mime: mime.to_string(),
        base64: encode_png_base64(img)?,
        name,
    })
}

/// Convert an attachment into one or more provider-safe images.
///
/// - normal images: longest edge capped at [`MAX_VISION_IMAGE_EDGE`];
/// - tall screenshots: split into overlapping vertical tiles so text stays
///   readable instead of being compressed into an unreadable strip;
/// - non-vision-safe formats: re-encoded as PNG;
/// - undecodable images: left untouched (the provider will make the final
///   call rather than silently dropping user input).
///
/// This is the last line of defence at request-build time. It also heals old
/// history rows that were stored before image limits existed.
pub fn sanitize_attachments_for_vision(att: &ImageAttachment) -> Vec<ImageAttachment> {
    use base64::Engine as _;
    let raw = match base64::engine::general_purpose::STANDARD.decode(&att.base64) {
        Ok(b) => b,
        Err(_) => return vec![att.clone()],
    };
    let img = match image::load_from_memory(&raw) {
        Ok(img) => img,
        Err(_) => return vec![att.clone()],
    };
    let safe_mime = is_vision_safe_mime(&att.mime);
    let (orig_w, orig_h) = image::GenericImageView::dimensions(&img);
    let needs_processing = !safe_mime
        || orig_w > MAX_VISION_IMAGE_EDGE
        || orig_h > MAX_VISION_IMAGE_EDGE;
    if !needs_processing {
        return vec![att.clone()];
    }

    let mut img = img;
    let mut w = orig_w;
    let mut h = orig_h;
    // Scale width first when needed; keep aspect ratio. Tiling then happens
    // on the tall image at readable width instead of shrinking it uniformly.
    if w > MAX_VISION_IMAGE_EDGE {
        let nw = MAX_VISION_IMAGE_EDGE;
        let nh = ((h as f64) * (nw as f64) / (w as f64)).round().max(1.0) as u32;
        img = img.resize_exact(nw, nh, image::imageops::FilterType::Lanczos3);
        w = nw;
        h = nh;
    }

    let is_tall = h > MAX_VISION_IMAGE_EDGE && h > w.saturating_mul(2);
    if is_tall {
        let step = MAX_VISION_IMAGE_EDGE - VISION_TILE_OVERLAP;
        let tile_count = |height: u32| -> u32 {
            if height <= MAX_VISION_IMAGE_EDGE {
                1
            } else {
                ((height - VISION_TILE_OVERLAP + step - 1) / step).max(1)
            }
        };
        let mut count = tile_count(h);
        if count > MAX_VISION_TILES {
            // Keep the number of vision parts bounded. This only affects
            // absurdly tall images; ordinary long screenshots stay sharp.
            let target_h = MAX_VISION_TILES * step + VISION_TILE_OVERLAP;
            let nw = ((w as f64) * (target_h as f64) / (h as f64)).round().max(1.0) as u32;
            img = img.resize_exact(nw, target_h, image::imageops::FilterType::Lanczos3);
            w = nw;
            h = target_h;
            count = tile_count(h);
        }
        let base_name = att.name.clone().unwrap_or_else(|| "image".to_string());
        let mut out = Vec::with_capacity(count as usize);
        for i in 0..count {
            let y = i.saturating_mul(step);
            if y >= h {
                break;
            }
            let tile_h = (h - y).min(MAX_VISION_IMAGE_EDGE);
            let tile = img.crop_imm(0, y, w, tile_h);
            let name = if count > 1 {
                Some(format!("{base_name}#{}/{}", i + 1, count))
            } else {
                att.name.clone()
            };
            if let Some(tile_att) = make_image_attachment(&tile, "image/png", name) {
                out.push(tile_att);
            }
        }
        if !out.is_empty() {
            return out;
        }
    } else if needs_processing {
        let scaled = if w > MAX_VISION_IMAGE_EDGE || h > MAX_VISION_IMAGE_EDGE {
            img.resize(
                MAX_VISION_IMAGE_EDGE,
                MAX_VISION_IMAGE_EDGE,
                image::imageops::FilterType::Lanczos3,
            )
        } else {
            img
        };
        if let Some(out) = make_image_attachment(&scaled, "image/png", att.name.clone()) {
            return vec![out];
        }
    }

    vec![att.clone()]
}

/// Normalize images destined for `chat_completion_vision` (tools such as
/// `read_media_file`). Keeps the same size/tile limits as chat attachments.
pub fn sanitize_image_parts_for_vision(images: &[ImagePart]) -> Vec<ImagePart> {
    images
        .iter()
        .flat_map(|img| {
            let att = ImageAttachment {
                mime: img.mime.clone(),
                base64: img.base64.clone(),
                name: None,
            };
            sanitize_attachments_for_vision(&att)
                .into_iter()
                .map(|a| ImagePart {
                    mime: a.mime,
                    base64: a.base64,
                })
        })
        .collect()
}

/// A tool call from the LLM
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    #[serde(rename = "type")]
    pub call_type: String,
    pub function: FunctionCall,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FunctionCall {
    pub name: String,
    pub arguments: String,
}

/// Tool definition sent to the LLM
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolDefinition {
    #[serde(rename = "type")]
    pub tool_type: String,
    pub function: FunctionDef,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FunctionDef {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
}

/// Token usage for a single LLM call.
///
/// `tokens_in_hit` counts prompt tokens served from cache (e.g. DeepSeek
/// `prompt_cache_hit_tokens`, Anthropic `cache_read_input_tokens`).
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct LlmUsage {
    pub tokens_in: u32,
    pub tokens_in_hit: u32,
    pub tokens_out: u32,
}

impl LlmUsage {
    pub fn total(&self) -> u32 {
        self.tokens_in.saturating_add(self.tokens_out)
    }
}

/// LLM response
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LlmResponse {
    pub content: String,
    pub tool_calls: Option<Vec<ToolCall>>,
    pub tokens_in: u32,
    pub tokens_out: u32,
    pub model: String,
    /// 统一的结束原因语义（对齐 OpenAI 的字符串）：`"length"` 表示输出被
    /// max_tokens 截断（思考模型的推理 token 也占用该额度），`"stop"` 等表示
    /// 正常终态。Anthropic 的 stop_reason=max_tokens 在此映射为 "length"。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finish_reason: Option<String>,
}

/// Streaming event emitted during LLM response
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamEvent {
    #[serde(rename = "type")]
    pub event_type: String,
    pub content: Option<String>,
    pub tool_call: Option<ToolCallDelta>,
    /// Populated once by the provider at the end of the stream, if available.
    pub usage: Option<LlmUsage>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCallDelta {
    pub index: u32,
    pub id: Option<String>,
    pub function: Option<FunctionCallDelta>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FunctionCallDelta {
    pub name: Option<String>,
    pub arguments: Option<String>,
}

/// Main LLM client trait
#[async_trait::async_trait]
pub trait LlmClient: Send + Sync {
    /// Non-streaming chat completion
    async fn chat_completion(
        &self,
        messages: &[ChatMessage],
        tools: &[ToolDefinition],
    ) -> Result<LlmResponse, String>;

    /// Streaming chat completion — yields events via channel
    async fn chat_completion_stream(
        &self,
        messages: &[ChatMessage],
        tools: &[ToolDefinition],
        sender: tokio::sync::mpsc::UnboundedSender<StreamEvent>,
    ) -> Result<(), String>;

    /// Single-turn vision request with one or more images (base64).
    /// Providers without vision support return an error.
    async fn chat_completion_vision(
        &self,
        system: &str,
        user: &str,
        images: &[ImagePart],
    ) -> Result<LlmResponse, String>;
}

/// Helper: create a ToolDefinition from name, description, and JSON Schema parameters
pub fn make_tool_definition(
    name: &str,
    description: &str,
    parameters: serde_json::Value,
) -> ToolDefinition {
    ToolDefinition {
        tool_type: "function".to_string(),
        function: FunctionDef {
            name: name.to_string(),
            description: description.to_string(),
            parameters,
        },
    }
}

#[cfg(test)]
mod vision_image_tests {
    use super::*;
    use base64::Engine as _;
    use image::{ImageFormat, Rgba, RgbaImage};

    fn attachment(width: u32, height: u32) -> ImageAttachment {
        let img = RgbaImage::from_pixel(width, height, Rgba([10, 20, 30, 255]));
        let mut buf = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut buf, ImageFormat::Png)
            .unwrap();
        ImageAttachment {
            mime: "image/png".to_string(),
            base64: base64::engine::general_purpose::STANDARD.encode(buf.into_inner()),
            name: Some("test.png".to_string()),
        }
    }

    fn decode(att: &ImageAttachment) -> image::DynamicImage {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(&att.base64)
            .unwrap();
        image::load_from_memory(&bytes).unwrap()
    }

    #[test]
    fn downscales_oversized_regular_image() {
        let out = sanitize_attachments_for_vision(&attachment(3000, 1000));
        assert_eq!(out.len(), 1);
        let img = decode(&out[0]);
        assert!(img.width().max(img.height()) <= MAX_VISION_IMAGE_EDGE);
        assert_eq!(img.width(), MAX_VISION_IMAGE_EDGE);
    }

    #[test]
    fn splits_tall_screenshot_into_readable_tiles() {
        let out = sanitize_attachments_for_vision(&attachment(200, 5000));
        assert!(out.len() > 1, "tall screenshot should be tiled");
        assert!(out.len() <= MAX_VISION_TILES as usize);
        for tile in &out {
            let img = decode(tile);
            assert!(img.width() <= MAX_VISION_IMAGE_EDGE);
            assert!(img.height() <= MAX_VISION_IMAGE_EDGE);
        }
    }

    #[test]
    fn keeps_small_safe_image_unchanged() {
        let att = attachment(100, 100);
        let out = sanitize_attachments_for_vision(&att);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].base64, att.base64);
    }
}
