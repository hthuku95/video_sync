/// NVIDIA NIM client — text generation AND tool calling.
/// Uses OpenAI-compatible chat completions endpoint — 40 RPM free tier.
///
/// ## Model configuration
/// - `NVIDIA_NIM_MODEL` — text + tool-calling model
///   (default: nvidia/nemotron-3.5-super-vl-120b-a12b)
/// - `NVIDIA_NIM_VISION_MODEL` — vision + tool-calling model
///   (default: nvidia/nemotron-3.5-super-vl-120b-a12b)
///
/// ## Which models actually work
/// `/v1/models` lists models globally; entitlement is per account and many
/// entries return `404 Function '<uuid>': Not found for account`. On
/// 2026-10-20 an exhaustive probe of all 81 listed models against the
/// production key found exactly these serving chat completions (all verified
/// with tool calling):
///
/// | Model ID | Tools | Vision | Notes |
/// |---|---|---|---|
/// | nvidia/nemotron-3-ultra-550b-a55b | ✅ | ❌ | 1M context — default text |
/// | nvidia/nemotron-3.5-super-vl-120b-a12b | ✅ | ⚠️ | chat only — returns null content on image input |
/// | nvidia/nemotron-3.5-lightning-30b-a3b | ✅ | ❌ | fast agentic 30B |
/// | nvidia/nemotron-3-nano-omni-30b-a3b-reasoning | ✅ | ✅ | omni (text/image/audio) |
/// | meta/muse-glimmer-30b | ✅ | ✅ | multimodal reasoning — default vision |
/// | openai/gpt-oss-20b | ✅ | ❌ | |
/// | google/diffusiongemma-26b-a4b-it | — | — | diffusion text model |
/// | nvidia/ising-calibration-1.5-31b | — | ✅ | calibration charts |
/// | nvidia/nemotron-parse-2.0 | — | ✅ | OCR/parsing |
/// | nvidia/riva-translate-4b-instruct-v2 | — | — | translation |
/// | nvidia/llama-3.1-nemotron-safety-guard-8b-v3 | — | — | safety classifier |
/// | nvidia/nemotron-3.5-content-safety | — | — | safety classifier |
///
/// Get API key: https://build.nvidia.com/settings/api-keys
use base64::Engine as _;
use reqwest::Client;

/// Process-wide cap on concurrent NIM chat requests.
///
/// The free tier returns 429 as soon as a few long-running completions overlap
/// (three ECS tasks × one delivery each is already enough). Serialising within
/// each process is the cheapest way to stay inside the account's concurrency
/// budget. The permit is held only for the HTTP request itself, never across a
/// backoff sleep, so a retry cannot deadlock the queue.
fn nim_gate() -> &'static tokio::sync::Semaphore {
    static GATE: std::sync::OnceLock<tokio::sync::Semaphore> = std::sync::OnceLock::new();
    GATE.get_or_init(|| {
        let permits = std::env::var("NIM_MAX_CONCURRENT")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|n| *n > 0)
            .unwrap_or(1);
        tracing::info!(
            "NVIDIA NIM concurrency gate initialised: {} request(s) at a time",
            permits
        );
        tokio::sync::Semaphore::new(permits)
    })
}

/// Shared pool, installed once at startup, used to pace requests across Fargate
/// replicas. `None` (e.g. in unit tests or a bin without AppState) simply skips
/// cross-replica pacing.
static SHARED_POOL: std::sync::OnceLock<sqlx::PgPool> = std::sync::OnceLock::new();

pub fn set_shared_pool(pool: sqlx::PgPool) {
    let _ = SHARED_POOL.set(pool);
}

/// Reserve this account's next send slot in Postgres and sleep until it opens.
///
/// The free tier throttles per account: three replicas each honouring a local
/// limit still burst together and every turn eats two 429 retries. Slots are
/// spaced by `NIM_MIN_INTERVAL_MS` (default 4s, 0 disables). A DB failure is
/// non-fatal — the per-process semaphore and the 429 backoff still apply.
async fn space_request() {
    let Some(pool) = SHARED_POOL.get() else {
        return;
    };
    let interval_ms: i64 = std::env::var("NIM_MIN_INTERVAL_MS")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(4000);
    if interval_ms <= 0 {
        return;
    }

    let reserved: Result<Option<chrono::DateTime<chrono::Utc>>, sqlx::Error> = async {
        let mut tx = pool.begin().await?;
        let current: Option<chrono::DateTime<chrono::Utc>> =
            sqlx::query_scalar("SELECT next_at FROM nim_rate_limit WHERE id = 1 FOR UPDATE")
                .fetch_optional(&mut *tx)
                .await?;
        let now = chrono::Utc::now();
        let slot = current.unwrap_or(now).max(now);
        sqlx::query("UPDATE nim_rate_limit SET next_at = $1 WHERE id = 1")
            .bind(slot + chrono::Duration::milliseconds(interval_ms))
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(Some(slot))
    }
    .await;

    match reserved {
        Ok(Some(slot)) => {
            let wait_ms = (slot - chrono::Utc::now()).num_milliseconds().max(0);
            if wait_ms > 0 {
                tracing::debug!(
                    "NVIDIA NIM pacing: sleeping {}ms for the next slot",
                    wait_ms
                );
                tokio::time::sleep(std::time::Duration::from_millis(wait_ms as u64)).await;
            }
        }
        Ok(None) => {}
        Err(e) => tracing::warn!("NVIDIA NIM pacing skipped (rate-limit row unavailable): {e}"),
    }
}

const NVIDIA_NIM_ENDPOINT: &str = "https://integrate.api.nvidia.com/v1/chat/completions";
const NVIDIA_FLUX_IMAGE_ENDPOINT: &str =
    "https://ai.api.nvidia.com/v1/genai/black-forest-labs/flux.1-dev";
const NVIDIA_DEFAULT_MODEL: &str = "nvidia/nemotron-3.5-super-vl-120b-a12b";
const NVIDIA_DEFAULT_VISION_MODEL: &str = "meta/muse-glimmer-30b";

/// Generate an image with FLUX.1-dev via NVIDIA's hosted NIM API (free tier).
/// Returns decoded image bytes (JPEG, 1024x1024). Verified working Aug 22 2026
/// (~6s per image). Used as the PRIMARY background-image provider so UI backgrounds
/// don't depend on Gemini prepaid credits; Gemini remains a fallback.
pub async fn generate_image_flux(api_key: &str, prompt: &str) -> Result<Vec<u8>, String> {
    if api_key.trim().is_empty() {
        return Err("NVIDIA_API_KEY not configured".to_string());
    }

    let client = Client::builder()
        .timeout(std::time::Duration::from_secs(90))
        .build()
        .map_err(|e| format!("HTTP client build failed: {}", e))?;

    let body = serde_json::json!({
        "prompt": prompt,
        "mode": "base",
        "seed": 0,
        "steps": 30,
    });

    let resp = client
        .post(NVIDIA_FLUX_IMAGE_ENDPOINT)
        .header("Authorization", format!("Bearer {}", api_key))
        .header("Accept", "application/json")
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("NIM image request failed: {}", e))?;

    let status = resp.status();
    if !status.is_success() {
        let err_text = resp.text().await.unwrap_or_default();
        return Err(format!("NIM image generation {} : {}", status, err_text));
    }

    let payload: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| format!("NIM image response parse failed: {}", e))?;

    let b64 = payload
        .get("artifacts")
        .and_then(|a| a.get(0))
        .and_then(|a| a.get("base64"))
        .and_then(|v| v.as_str())
        .ok_or_else(|| "NIM image response missing artifacts[0].base64".to_string())?;

    let bytes = base64::engine::general_purpose::STANDARD
        .decode(b64)
        .map_err(|e| format!("NIM image base64 decode failed: {}", e))?;

    if bytes.len() < 100 {
        return Err("NIM generated image too small".to_string());
    }

    Ok(bytes)
}

// ─── Model capabilities ─────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NimCapabilities {
    pub tool_calling: bool,
    pub vision: bool,
    pub audio: bool,
}

impl NimCapabilities {
    const fn text_tools() -> Self {
        Self {
            tool_calling: true,
            vision: false,
            audio: false,
        }
    }
    const fn text_vision() -> Self {
        Self {
            tool_calling: true,
            vision: true,
            audio: false,
        }
    }
    const fn omni() -> Self {
        Self {
            tool_calling: true,
            vision: true,
            audio: true,
        }
    }
}

/// Known NIM model with capability metadata.
#[derive(Debug, Clone)]
pub struct NimModelInfo {
    pub id: &'static str,
    pub name: &'static str,
    pub capabilities: NimCapabilities,
}

pub const NIM_MODELS: &[NimModelInfo] = &[
    // Verified serving on the production key 2026-10-20 (all tool-capable).
    NimModelInfo {
        id: "nvidia/nemotron-3-ultra-550b-a55b",
        name: "Nemotron 3 Ultra 550B",
        capabilities: NimCapabilities::text_tools(),
    },
    NimModelInfo {
        id: "nvidia/nemotron-3.5-super-vl-120b-a12b",
        name: "Nemotron 3.5 Super VL 120B",
        capabilities: NimCapabilities::text_vision(),
    },
    NimModelInfo {
        id: "nvidia/nemotron-3.5-lightning-30b-a3b",
        name: "Nemotron 3.5 Lightning 30B",
        capabilities: NimCapabilities::text_tools(),
    },
    NimModelInfo {
        id: "minimaxai/minimax-m3.1-flash",
        name: "MiniMax M3.1 Flash",
        capabilities: NimCapabilities::text_tools(),
    },
    NimModelInfo {
        id: "z-ai/glm-5.3-flash",
        name: "GLM-5.3 Flash (native multimodal)",
        capabilities: NimCapabilities::text_vision(),
    },
    NimModelInfo {
        id: "openai/gpt-oss-20b",
        name: "GPT-OSS 20B",
        capabilities: NimCapabilities::text_tools(),
    },
    // Tool-calling text models (entitlement not guaranteed per account)
    NimModelInfo {
        id: "google/gemma-4-31b-it",
        name: "Gemma 4 31B",
        capabilities: NimCapabilities::text_tools(),
    },
    NimModelInfo {
        id: "nvidia/nemotron-3-super-120b-a12b",
        name: "Nemotron 3 Super 120B",
        capabilities: NimCapabilities::text_tools(),
    },
    NimModelInfo {
        id: "meta/llama-3.3-70b-instruct",
        name: "Llama 3.3 70B",
        capabilities: NimCapabilities::text_tools(),
    },
    NimModelInfo {
        id: "mistralai/mistral-nemo",
        name: "Mistral Nemo",
        capabilities: NimCapabilities::text_tools(),
    },
    NimModelInfo {
        id: "qwen/qwen3-coder-480b",
        name: "Qwen3 Coder 480B",
        capabilities: NimCapabilities::text_tools(),
    },
    NimModelInfo {
        id: "minimaxai/minimax-m2.7",
        name: "MiniMax M2.7",
        capabilities: NimCapabilities::text_tools(),
    },
    NimModelInfo {
        id: "moonshotai/kimi-k2.5",
        name: "Kimi K2.5",
        capabilities: NimCapabilities::text_tools(),
    },
    NimModelInfo {
        id: "z-ai/glm-5.1",
        name: "GLM 5.1",
        capabilities: NimCapabilities::text_tools(),
    },
    // Vision + tool-calling models (multimodal review + agentic loops)
    NimModelInfo {
        id: "meta/muse-glimmer-30b",
        name: "Muse Glimmer 30B",
        capabilities: NimCapabilities::text_vision(),
    },
    NimModelInfo {
        id: "nvidia/nemotron-3-nano-omni-30b-a3b-reasoning",
        name: "Nemotron Omni 30B",
        capabilities: NimCapabilities::omni(),
    },
];

pub fn lookup_model(model_id: &str) -> Option<&'static NimModelInfo> {
    NIM_MODELS.iter().find(|m| m.id == model_id)
}

pub fn infer_capabilities(model_id: &str) -> NimCapabilities {
    lookup_model(model_id)
        .map(|m| m.capabilities)
        .unwrap_or(NimCapabilities::text_tools())
}

// ─── Client ─────────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct NvidiaNimClient {
    client: Client,
    api_key: String,
    model: String,
    pub capabilities: NimCapabilities,
}

/// A single tool call returned by a NIM model.
#[derive(Debug, Clone)]
pub struct NimToolCall {
    pub id: String,
    pub name: String,
    pub arguments: serde_json::Value,
}

/// Either a final text answer or one or more tool calls to execute.
#[derive(Debug)]
pub enum NimResponse {
    Text(String),
    ToolCalls(Vec<NimToolCall>),
}

/// Text/tool turns on the large reasoning models routinely exceed the old 300 s
/// bound while producing a full multi-scene composition. Vision stays at its
/// fail-fast 120 s bound.
fn nim_text_timeout() -> std::time::Duration {
    std::env::var("NVIDIA_NIM_TEXT_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|v| *v >= 30)
        .map(std::time::Duration::from_secs)
        .unwrap_or(std::time::Duration::from_secs(600))
}

impl NvidiaNimClient {
    /// Model id currently configured for this client.
    pub fn model_id(&self) -> &str {
        &self.model
    }

    /// API key, used to construct a same-account fallback client.
    pub fn api_key(&self) -> &str {
        &self.api_key
    }

    /// Create a new text + tool-calling NIM client.
    /// Model from `NVIDIA_NIM_MODEL` env var (default: google/gemma-4-31b-it).
    pub fn new(api_key: String) -> Self {
        let model =
            std::env::var("NVIDIA_NIM_MODEL").unwrap_or_else(|_| NVIDIA_DEFAULT_MODEL.to_string());
        let capabilities = infer_capabilities(&model);
        tracing::info!(
            "NVIDIA NIM text client initialized: {} (tools={}, vision={}, audio={})",
            model,
            capabilities.tool_calling,
            capabilities.vision,
            capabilities.audio
        );
        Self {
            client: Client::builder()
                // Long generations (550B tool calls) and 6-frame vision
                // requests regularly exceed 60s under load.
                .timeout(nim_text_timeout())
                .build()
                .unwrap_or_default(),
            api_key,
            model,
            capabilities,
        }
    }

    /// Create a NIM client with an explicit model (bypasses env var).
    pub fn with_model(api_key: String, model: String) -> Self {
        let capabilities = infer_capabilities(&model);
        tracing::info!(
            "NVIDIA NIM client initialized: {} (tools={}, vision={}, audio={})",
            model,
            capabilities.tool_calling,
            capabilities.vision,
            capabilities.audio
        );
        Self {
            client: Client::builder()
                // Long generations (550B tool calls) and 6-frame vision
                // requests regularly exceed 60s under load.
                .timeout(nim_text_timeout())
                .build()
                .unwrap_or_default(),
            api_key,
            model,
            capabilities,
        }
    }

    /// Create a vision-capable NIM client from `NVIDIA_NIM_VISION_MODEL` env var.
    pub fn new_vision(api_key: String) -> Self {
        let model = std::env::var("NVIDIA_NIM_VISION_MODEL")
            .unwrap_or_else(|_| NVIDIA_DEFAULT_VISION_MODEL.to_string());
        let capabilities = infer_capabilities(&model);
        tracing::info!(
            "NVIDIA NIM vision client initialized: {} (tools={}, vision={}, audio={})",
            model,
            capabilities.tool_calling,
            capabilities.vision,
            capabilities.audio
        );
        Self {
            client: Client::builder()
                // Vision scoring must fail fast rather than hang the QA gate.
                .timeout(std::time::Duration::from_secs(120))
                .build()
                .unwrap_or_default(),
            api_key,
            model,
            capabilities,
        }
    }

    // ─── Content formatting helpers ──────────────────────────────────────

    /// Build an OpenAI vision content-parts array from text + optional image bytes.
    fn build_vision_content(text: &str, image_bytes: Option<&[u8]>) -> serde_json::Value {
        match image_bytes {
            Some(bytes) => {
                let mime_type = detect_mime(bytes);
                let b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
                let data_uri = format!("data:{};base64,{}", mime_type, b64);
                serde_json::json!([
                    {"type": "text", "text": text},
                    {"type": "image_url", "image_url": {"url": data_uri}},
                ])
            }
            None => serde_json::json!(text),
        }
    }

    /// Build a full user message with vision content.
    pub fn vision_message(text: &str, image_bytes: &[u8]) -> serde_json::Value {
        serde_json::json!({
            "role": "user",
            "content": Self::build_vision_content(text, Some(image_bytes)),
        })
    }

    // ─── Plain text generation ───────────────────────────────────────────

    /// GLM-5.3-Flash defaults to reasoning_effort=max, which makes a simple
    /// tool call take 50-180s and a planner call blow past its 120s budget.
    /// Pin every GLM request path to low unless explicitly overridden.
    fn glm_reasoning_effort(&self) -> Option<String> {
        if !self.model.to_ascii_lowercase().contains("glm") {
            return None;
        }
        Some(
            std::env::var("NVIDIA_NIM_REASONING_EFFORT")
                .ok()
                .filter(|v| !v.trim().is_empty())
                .unwrap_or_else(|| "low".to_string()),
        )
    }

    pub async fn generate_text(
        &self,
        prompt: &str,
    ) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
        self.generate_text_with_tokens(prompt, 2048).await
    }

    pub async fn generate_text_with_tokens(
        &self,
        prompt: &str,
        max_tokens: u32,
    ) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
        let mut body = serde_json::json!({
            "model": self.model,
            "messages": [{"role": "user", "content": prompt}],
            "max_tokens": max_tokens,
            "temperature": 0.1,
        });
        if let Some(effort) = self.glm_reasoning_effort() {
            body["reasoning_effort"] = serde_json::json!(effort);
        }

        let max_attempts = 3u32;
        let mut last_err: Box<dyn std::error::Error + Send + Sync> =
            "NVIDIA NIM: no attempts made".into();

        for attempt in 0..max_attempts {
            let send_result = {
                let _permit = match nim_gate().acquire().await {
                    Ok(p) => p,
                    Err(e) => return Err(format!("NVIDIA NIM gate closed: {e}").into()),
                };
                space_request().await;
                self.client
                    .post(NVIDIA_NIM_ENDPOINT)
                    .header("Authorization", format!("Bearer {}", self.api_key))
                    .header("Content-Type", "application/json")
                    .json(&body)
                    .send()
                    .await
            };
            let resp = match send_result {
                Ok(r) => r,
                Err(e) => {
                    let is_last = attempt == max_attempts - 1;
                    if is_last {
                        return Err(format!("NVIDIA NIM connection error: {e}").into());
                    }
                    let backoff = 5u64 * (attempt as u64 + 1);
                    tracing::warn!(
                        "NVIDIA NIM connection error (attempt {}/{}, retry in {}s): {e}",
                        attempt + 1,
                        max_attempts,
                        backoff
                    );
                    tokio::time::sleep(tokio::time::Duration::from_secs(backoff)).await;
                    last_err = format!("NVIDIA NIM connection error: {e}").into();
                    continue;
                }
            };

            let status = resp.status();

            if status.is_success() {
                let json: serde_json::Value = match resp.json().await {
                    Ok(j) => j,
                    Err(e) => {
                        last_err = format!("NVIDIA NIM parse error: {e}").into();
                        if attempt < max_attempts - 1 {
                            tokio::time::sleep(tokio::time::Duration::from_secs(2)).await;
                        }
                        continue;
                    }
                };
                let text = json["choices"][0]["message"]["content"]
                    .as_str()
                    .map(|s| s.to_string())
                    .unwrap_or_default();
                return Ok(text);
            }

            let retry_after = resp
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.trim().parse::<u64>().ok());
            let err_body = resp.text().await.unwrap_or_default();

            if status.as_u16() == 429 && attempt < max_attempts - 1 {
                // 2s was too short: the free tier needs the previous long
                // completion to drain before it admits another one.
                let wait = retry_after.unwrap_or_else(|| {
                    [5u64, 10, 20, 30]
                        .get(attempt as usize)
                        .copied()
                        .unwrap_or(30)
                });
                tracing::warn!(
                    "⏳ NVIDIA NIM 429 (attempt {}/{}). Waiting {}s…",
                    attempt + 1,
                    max_attempts,
                    wait
                );
                tokio::time::sleep(tokio::time::Duration::from_secs(wait)).await;
                last_err = format!("NVIDIA NIM 429: {}", err_body).into();
                continue;
            }

            last_err = format!("NVIDIA NIM error {}: {}", status, err_body).into();
            if attempt < max_attempts - 1 {
                tokio::time::sleep(tokio::time::Duration::from_secs(2)).await;
            }
        }

        Err(last_err)
    }

    // ─── Multimodal analysis ─────────────────────────────────────────────

    /// Analyze an image from bytes using a vision-capable NIM model.
    pub async fn analyze_image_bytes(
        &self,
        image_bytes: &[u8],
        analysis_prompt: &str,
    ) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
        let content = Self::build_vision_content(analysis_prompt, Some(image_bytes));

        let body = serde_json::json!({
            "model": self.model,
            "messages": [{"role": "user", "content": content}],
            "max_tokens": 2048,
            "temperature": 0.3,
        });

        let send_result = {
            let _permit = match nim_gate().acquire().await {
                Ok(p) => p,
                Err(e) => return Err(format!("NVIDIA NIM gate closed: {e}").into()),
            };
            space_request().await;
            self.client
                .post(NVIDIA_NIM_ENDPOINT)
                .header("Authorization", format!("Bearer {}", self.api_key))
                .header("Content-Type", "application/json")
                .json(&body)
                .send()
                .await
        };
        let resp = send_result?;

        let status = resp.status();
        if !status.is_success() {
            let err_body = resp.text().await.unwrap_or_default();
            return Err(format!("NVIDIA NIM vision error {}: {}", status, err_body).into());
        }

        let json: serde_json::Value = resp.json().await?;
        Self::message_text(&json).ok_or_else(|| -> Box<dyn std::error::Error + Send + Sync> {
            "NVIDIA NIM vision: empty response".into()
        })
    }

    /// Analyze several images in a single request (used for video frame
    /// sampling). The NIM VLMs on this account accept multiple `image_url`
    /// blocks; none accept whole-video input.
    pub async fn analyze_images_bytes(
        &self,
        images: &[Vec<u8>],
        analysis_prompt: &str,
    ) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
        if images.is_empty() {
            return Err("NVIDIA NIM vision: no frames supplied".into());
        }

        let mut content = Vec::with_capacity(images.len() + 1);
        content.push(serde_json::json!({"type": "text", "text": analysis_prompt}));
        for bytes in images {
            let b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
            content.push(serde_json::json!({
                "type": "image_url",
                "image_url": {"url": format!("data:{};base64,{}", detect_mime(bytes), b64)},
            }));
        }

        let mut body = serde_json::json!({
            "model": self.model,
            "messages": [{"role": "user", "content": content}],
            // 4096: the VLM spends most of the budget on reasoning before it
            // emits the JSON; 1024/2048 truncated real reviews mid-string.
            "max_tokens": 4096,
            "temperature": 0.1,
        });
        if let Some(effort) = self.glm_reasoning_effort() {
            body["reasoning_effort"] = serde_json::json!(effort);
        }

        let resp = {
            let _permit = match nim_gate().acquire().await {
                Ok(p) => p,
                Err(e) => return Err(format!("NVIDIA NIM gate closed: {e}").into()),
            };
            space_request().await;
            self.client
                .post(NVIDIA_NIM_ENDPOINT)
                .header("Authorization", format!("Bearer {}", self.api_key))
                .header("Content-Type", "application/json")
                .json(&body)
                .send()
                .await?
        };

        let status = resp.status();
        if !status.is_success() {
            let err_body = resp.text().await.unwrap_or_default();
            return Err(format!("NVIDIA NIM vision error {}: {}", status, err_body).into());
        }

        let json: serde_json::Value = resp.json().await?;
        Self::message_text(&json).ok_or_else(|| -> Box<dyn std::error::Error + Send + Sync> {
            "NVIDIA NIM vision: empty response".into()
        })
    }

    /// Read the assistant answer, falling back to `reasoning_content`.
    ///
    /// The NIM VLMs served on this account (`meta/muse-glimmer-30b`,
    /// `nvidia/nemotron-3.5-super-vl-120b-a12b`) sometimes return HTTP 200
    /// with an empty `content` and put the whole answer in `reasoning_content`.
    /// Reading only `content` turned every successful call into
    /// "empty response", which is why NIM vision appeared to fail silently.
    fn message_text(json: &serde_json::Value) -> Option<String> {
        let msg = &json["choices"][0]["message"];
        let content = msg["content"].as_str().unwrap_or("").trim();
        if !content.is_empty() {
            return Some(content.to_string());
        }
        let reasoning = msg["reasoning_content"].as_str().unwrap_or("").trim();
        if reasoning.is_empty() {
            None
        } else {
            Some(reasoning.to_string())
        }
    }

    /// Analyze audio from bytes using a vision/audio-capable NIM model.
    pub async fn analyze_audio_bytes(
        &self,
        audio_bytes: &[u8],
        mime_type: &str,
        analysis_prompt: &str,
    ) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
        let b64 = base64::engine::general_purpose::STANDARD.encode(audio_bytes);
        let data_uri = format!("data:{};base64,{}", mime_type, b64);

        let content = serde_json::json!([
            {"type": "text", "text": analysis_prompt},
            {"type": "image_url", "image_url": {"url": data_uri}},
        ]);

        let body = serde_json::json!({
            "model": self.model,
            "messages": [{"role": "user", "content": content}],
            "max_tokens": 2048,
            "temperature": 0.2,
        });

        let send_result = {
            let _permit = match nim_gate().acquire().await {
                Ok(p) => p,
                Err(e) => return Err(format!("NVIDIA NIM gate closed: {e}").into()),
            };
            space_request().await;
            self.client
                .post(NVIDIA_NIM_ENDPOINT)
                .header("Authorization", format!("Bearer {}", self.api_key))
                .header("Content-Type", "application/json")
                .json(&body)
                .send()
                .await
        };
        let resp = send_result?;

        let status = resp.status();
        if !status.is_success() {
            let err_body = resp.text().await.unwrap_or_default();
            return Err(format!("NVIDIA NIM audio error {}: {}", status, err_body).into());
        }

        let json: serde_json::Value = resp.json().await?;
        Self::message_text(&json).ok_or_else(|| -> Box<dyn std::error::Error + Send + Sync> {
            "NVIDIA NIM audio: empty response".into()
        })
    }

    // ─── Tool calling ────────────────────────────────────────────────────

    /// Convert a Gemini-style property to a valid JSON-Schema object. Array
    /// properties must carry a real schema in `items` (`{"type":"string"}`),
    /// not a serialized PropertyDefinition under `type` — GLM-5.3-Flash's
    /// validator rejects the latter with a bare 400 for the whole request.
    fn property_to_openai(v: &crate::gemini_client::PropertyDefinition) -> serde_json::Value {
        let mut prop = serde_json::json!({
            "type": v.prop_type,
            "description": v.description,
        });
        if let Some(ref items) = v.items {
            prop["items"] = Self::property_to_openai(items);
        }
        prop
    }

    fn to_openai_tools(decls: &[crate::gemini_client::FunctionDeclaration]) -> serde_json::Value {
        let tools: Vec<serde_json::Value> = decls
            .iter()
            .map(|d| {
                let props: serde_json::Map<String, serde_json::Value> = d
                    .parameters
                    .properties
                    .iter()
                    .map(|(k, v)| (k.clone(), Self::property_to_openai(v)))
                    .collect();

                serde_json::json!({
                    "type": "function",
                    "function": {
                        "name": d.name,
                        "description": d.description,
                        "parameters": {
                            "type": "object",
                            "properties": props,
                            "required": d.parameters.required,
                        }
                    }
                })
            })
            .collect();

        serde_json::Value::Array(tools)
    }

    /// Embed text via the NIM embeddings endpoint (owner directive Nov 18 2026:
    /// NVIDIA-path vectorization so retrieval survives Claude/Gemini/Qwen
    /// billing outages). Model from `NVIDIA_NIM_EMBED_MODEL`
    /// (default `nvidia/nemotron-3-embed-1b`, 2048 dims — verified live).
    /// Rides the same API key as the NIM chat/vision chain, so one healthy
    /// provider covers text + vision + retrieval together.
    pub async fn embed_text(&self, text: &str) -> Result<Vec<f32>, String> {
        let model = std::env::var("NVIDIA_NIM_EMBED_MODEL")
            .unwrap_or_else(|_| "nvidia/nemotron-3-embed-1b".to_string());
        let body = serde_json::json!({
            "model": model,
            "input": [text],
            "input_type": "query",
            "truncate": "END",
        });
        let resp = self
            .client
            .post("https://integrate.api.nvidia.com/v1/embeddings")
            .header("Authorization", format!("Bearer {}", self.api_key))
            .header("Content-Type", "application/json")
            .json(&body)
            .send()
            .await
            .map_err(|e| format!("NIM embeddings request failed: {e}"))?;
        let status = resp.status();
        let text_body = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(format!(
                "NIM embeddings failed ({}): {}",
                status,
                text_body.chars().take(200).collect::<String>()
            ));
        }
        let parsed: serde_json::Value = serde_json::from_str(&text_body)
            .map_err(|e| format!("NIM embeddings bad JSON: {e}"))?;
        let vector = parsed
            .get("data")
            .and_then(|d| d.get(0))
            .and_then(|d| d.get("embedding"))
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|x| x.as_f64().map(|f| f as f32))
                    .collect::<Vec<f32>>()
            })
            .filter(|v| !v.is_empty())
            .ok_or_else(|| "NIM embeddings: no embedding in response".to_string())?;
        Ok(vector)
    }

    /// Single API call with tool definitions.
    /// Messages should be OpenAI-format array. For vision content, use `vision_message()`
    /// or build content-parts arrays in the message.
    pub async fn generate_single(
        &self,
        messages: &[serde_json::Value],
        tools: &[crate::gemini_client::FunctionDeclaration],
    ) -> Result<(NimResponse, crate::usage::UsageInfo), Box<dyn std::error::Error + Send + Sync>>
    {
        let openai_tools = Self::to_openai_tools(tools);

        let mut body = serde_json::json!({
            "model": self.model,
            "messages": messages,
            "tools": openai_tools,
            "tool_choice": "auto",
            // Reasoning models spend tokens on the trace before answering; 2048
            // truncated long tool-loop turns into empty content.
            "max_tokens": 8192,
            "temperature": 0.5,
        });
        // GLM-5.3-Flash defaults to reasoning_effort=max, which makes even a
        // simple tool call take 50-180s. Keep it explicit and fast by default.
        if let Some(effort) = self.glm_reasoning_effort() {
            body["reasoning_effort"] = serde_json::json!(effort);
        }

        let max_attempts = 3u32;
        let mut last_err: Box<dyn std::error::Error + Send + Sync> =
            "NVIDIA NIM: no attempts made".into();

        for attempt in 0..max_attempts {
            let send_result = {
                let _permit = match nim_gate().acquire().await {
                    Ok(p) => p,
                    Err(e) => return Err(format!("NVIDIA NIM gate closed: {e}").into()),
                };
                space_request().await;
                self.client
                    .post(NVIDIA_NIM_ENDPOINT)
                    .header("Authorization", format!("Bearer {}", self.api_key))
                    .header("Content-Type", "application/json")
                    .json(&body)
                    .send()
                    .await
            };
            let resp = match send_result {
                Ok(r) => r,
                Err(e) => {
                    let is_last = attempt == max_attempts - 1;
                    if is_last {
                        return Err(format!("NVIDIA NIM connection error: {e}").into());
                    }
                    let backoff = 5u64 * (attempt as u64 + 1);
                    tracing::warn!(
                        "NVIDIA NIM connection error (attempt {}/{}, retry in {}s): {e}",
                        attempt + 1,
                        max_attempts,
                        backoff
                    );
                    tokio::time::sleep(tokio::time::Duration::from_secs(backoff)).await;
                    last_err = format!("NVIDIA NIM connection error: {e}").into();
                    continue;
                }
            };

            let status = resp.status();

            if status.is_success() {
                let json: serde_json::Value = match resp.json().await {
                    Ok(j) => j,
                    Err(e) => {
                        last_err = format!("NVIDIA NIM parse error: {e}").into();
                        if attempt < max_attempts - 1 {
                            tokio::time::sleep(tokio::time::Duration::from_secs(2)).await;
                        }
                        continue;
                    }
                };
                let usage = crate::usage::UsageInfo::from_openai(&json);
                let choice = &json["choices"][0];
                let finish_reason = choice["finish_reason"].as_str().unwrap_or("");
                let raw_tool_calls = choice["message"]["tool_calls"].as_array();
                let has_tool_calls = raw_tool_calls.map(|a| !a.is_empty()).unwrap_or(false);

                // Do NOT key this on finish_reason alone. vLLM-backed NIM models
                // return tool calls with `finish_reason: "stop"` in multi-turn
                // contexts, and treating those as text produced an empty reply,
                // which the agent then nudged in a loop until it gave up (the
                // "3 consecutive empty replies" failures on 2026-10-20).
                if finish_reason == "tool_calls" || has_tool_calls {
                    let mut tool_calls: Vec<NimToolCall> = Vec::new();
                    for (idx, tc) in raw_tool_calls.unwrap_or(&vec![]).iter().enumerate() {
                        let Some(name) = tc["function"]["name"].as_str() else {
                            continue;
                        };
                        // Some servers omit the call id; synthesise a stable one
                        // so the tool result can still be paired with the call.
                        let id = tc["id"]
                            .as_str()
                            .filter(|s| !s.is_empty())
                            .map(|s| s.to_string())
                            .unwrap_or_else(|| format!("call_{idx}"));
                        let arguments = match &tc["function"]["arguments"] {
                            serde_json::Value::String(s) => {
                                serde_json::from_str(s).unwrap_or(serde_json::json!({}))
                            }
                            v if v.is_object() => v.clone(),
                            _ => serde_json::json!({}),
                        };
                        tool_calls.push(NimToolCall {
                            id,
                            name: name.to_string(),
                            arguments,
                        });
                    }
                    // Only take the tool path if we recovered at least one
                    // usable call; otherwise fall through to the text path.
                    if !tool_calls.is_empty() {
                        return Ok((NimResponse::ToolCalls(tool_calls), usage));
                    }
                }

                let text = choice["message"]["content"]
                    .as_str()
                    .unwrap_or("")
                    .to_string();

                if text.trim().is_empty() {
                    tracing::warn!(
                        "NVIDIA NIM returned empty content (finish_reason={}, tool_calls={}, reasoning_len={})",
                        finish_reason,
                        raw_tool_calls.map(|a| a.len()).unwrap_or(0),
                        choice["message"]["reasoning_content"]
                            .as_str()
                            .map(|s| s.len())
                            .unwrap_or(0)
                    );
                }

                return Ok((NimResponse::Text(text), usage));
            }

            let retry_after = resp
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.trim().parse::<u64>().ok());
            let err_body = resp.text().await.unwrap_or_default();

            if status.as_u16() == 429 && attempt < max_attempts - 1 {
                let wait = retry_after.unwrap_or_else(|| {
                    [5u64, 10, 20, 30]
                        .get(attempt as usize)
                        .copied()
                        .unwrap_or(30)
                });
                tracing::warn!(
                    "⏳ NVIDIA NIM tool call 429 (attempt {}/{}). Waiting {}s…",
                    attempt + 1,
                    max_attempts,
                    wait
                );
                tokio::time::sleep(tokio::time::Duration::from_secs(wait)).await;
                last_err = format!("NVIDIA NIM 429: {}", err_body).into();
                continue;
            }

            last_err = format!("NVIDIA NIM error {}: {}", status, err_body).into();
            if attempt < max_attempts - 1 {
                tokio::time::sleep(tokio::time::Duration::from_secs(2)).await;
            }
        }

        Err(last_err)
    }
}

// ─── Helpers ────────────────────────────────────────────────────────────────

fn detect_mime(bytes: &[u8]) -> &'static str {
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        "image/jpeg"
    } else if bytes.starts_with(&[0x89, 0x50, 0x4E, 0x47]) {
        "image/png"
    } else if bytes.starts_with(&[0x47, 0x49, 0x46]) {
        "image/gif"
    } else if bytes.starts_with(&[0x52, 0x49, 0x46, 0x46]) {
        "image/webp"
    } else {
        "image/png"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gemini_client::{FunctionDeclaration, Parameters, PropertyDefinition};
    use std::collections::HashMap;

    #[test]
    fn array_items_serialize_as_json_schema() {
        let mut properties = HashMap::new();
        properties.insert(
            "clips".to_string(),
            PropertyDefinition {
                prop_type: "array".to_string(),
                description: "clip urls".to_string(),
                items: Some(Box::new(PropertyDefinition {
                    prop_type: "string".to_string(),
                    description: "clip url".to_string(),
                    items: None,
                })),
            },
        );
        let decl = FunctionDeclaration {
            name: "make_clips".to_string(),
            description: "Make clips".to_string(),
            parameters: Parameters {
                param_type: "object".to_string(),
                properties,
                required: vec!["clips".to_string()],
            },
        };
        let tools = NvidiaNimClient::to_openai_tools(&[decl]);
        let items = &tools[0]["function"]["parameters"]["properties"]["clips"]["items"];
        assert_eq!(items["type"], "string");
        assert!(items["type"].is_string());
    }
}
