//! LLM-powered QA review for ALL rendered outputs — Blender jobs,
//! FFmpeg video edits, clip jobs, auto-generated videos, anything that
//! produces a file we hand back to a user or paying client.
//!
//! Runs after render, before return. Flow:
//!   render_complete(url, prompt, tool) → fallback chain (Qwen-first, §52):
//!     1. Qwen (qwen3.7-plus — FULL video native incl. audio, via DashScope
//!        multimodal content parts; the DEFAULT multimodal reviewer).
//!        AGENTIC reviewer (§52 GAP A): multi-turn ReAct loop with two tools —
//!        `probe_media` (deterministic ffprobe evidence) and `finish_review`
//!        (the verdict). Falls back to single-shot on loop failure.
//!     2. NVIDIA NIM (images/audio only — skip video, no native support)
//!     3. AWS Bedrock (Llama 4 Maverick — images/audio, text)
//!     4. Gemini 2.5 Flash (full video inlineData — last resort, quota-limited)
//!   Ollama was retired permanently (Sep 2026) — no Ollama leg.
//!   returns `{pass: bool, score, feedback, retry_hint}` → if pass, caller
//!   hands the URL to the user; if fail + first attempt, caller retries with
//!   the hint appended to the prompt; if fail after retry, caller still
//!   returns the URL but with a warning flag the UI surfaces.
//!
//! Also writes one row per review to `blender_render_reviews` so the
//! admin dashboard can see pass/fail rate per tool over time.

use crate::gemini_client::{FunctionDeclaration, GeminiClient, Parameters, PropertyDefinition};
use crate::nvidia_nim_client::NvidiaNimClient;
use crate::qwen_client::{QwenClient, QwenResponse, QwenToolCall};
use crate::AppState;
use base64::engine::general_purpose::STANDARD as BASE64_ENGINE;
use base64::Engine;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// Global counter for Gemini API calls this server session.
/// Resets on server restart. Free tier: 20 requests/day for gemini-2.5-flash.
/// We stop at 18 to leave buffer.
static GEMINI_VIDEO_CALLS: AtomicU32 = AtomicU32::new(0);
const GEMINI_DAILY_LIMIT: u32 = 18;

/// Minimum acceptable score to pass the render. Chosen at 6 because our
/// review prompt scores 1-10; 6+ means "buyer-quality", 5- means "redo".
const PASS_THRESHOLD: i32 = 6;

/// Hard cap for a single Gemini 429 back-off inside the reviewer. Mirrors
/// `gemini_client::GEMINI_RETRY_MAX_SECS` — a quota error must never park a
/// render for minutes. Exceeding the cap means "reviewer unavailable", which is
/// non-fatal (see `reviewer_unavailable`).
const REVIEWER_RETRY_MAX_SECS: u64 = 60;

/// True when NO reviewer could produce a verdict (all providers errored/out of
/// quota). Such a result is `pass: true` with `score: 0`: the artifact already
/// passed the deterministic validity gate, so it is shippable, but it was never
/// content-reviewed. Callers must not treat `score == 0` as a 0/10 verdict here.
pub fn reviewer_unavailable(review: &ReviewResult) -> bool {
    review.pass && review.score == 0
}

/// Build a non-fatal "could not review" result.
fn unavailable_review(detail: String) -> ReviewResult {
    ReviewResult {
        pass: true,
        score: 0,
        feedback: format!(
            "QA reviewer unavailable: {}. The artifact passed the deterministic \
             validity gate (size/duration) but was not content-reviewed.",
            detail
        ),
        retry_hint: None,
        failing_section: None,
    }
}

/// Agentic reviewer bounds (§52 GAP A): the Qwen reviewer runs a bounded
/// ReAct tool loop (probe_media → finish_review). Max turns + per-call
/// timeout keep a single review from hanging the render pipeline.
const REVIEWER_MAX_TURNS: usize = 5;
const REVIEWER_CALL_TIMEOUT_SECS: u64 = 300;

/// Deterministic artifact floor (Sep 2 2026, §CRIT): a video artifact smaller
/// than this is corrupt/empty — no reviewer needed to know it's garbage.
/// Catches the 0-byte publish incident (empty MP4s uploaded and "review
/// passed at score 0" because every reviewer failure path was fail-open).
const ARTIFACT_MIN_BYTES: u64 = 50_000;
/// Local video artifacts shorter than this are truncated/corrupt.
const ARTIFACT_MIN_DURATION_SECS: f64 = 1.0;

/// Deterministic pre-review validation for VIDEO artifacts. Returns
/// Some(reason) when the artifact is provably invalid — no LLM involved.
/// Images/thumbnails are skipped (no duration, often legitimately small).
/// Network HEAD failures return None (don't block on infra noise).
async fn validate_video_artifact(output_url: &str) -> Option<String> {
    let ext = output_url
        .rsplit('.')
        .next()
        .unwrap_or("")
        .split('?')
        .next()
        .unwrap_or("")
        .to_lowercase();
    if !matches!(ext.as_str(), "mp4" | "mov" | "mkv" | "webm" | "avi") {
        return None;
    }

    if output_url.starts_with("http://") || output_url.starts_with("https://") {
        // Remote: ranged GET (HEAD would break GET-presigned SigV4 URLs).
        // Parse total size from Content-Range: "bytes 0-0/12345678".
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .build()
            .ok()?;
        let resp = client
            .get(output_url)
            .header("Range", "bytes=0-0")
            .send()
            .await
            .ok()?;
        let total = resp
            .headers()
            .get("content-range")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.rsplit('/').next().and_then(|t| t.parse::<u64>().ok()));
        match total {
            Some(size) if size < ARTIFACT_MIN_BYTES => {
                return Some(format!(
                    "ARTIFACT_INVALID: remote video is only {} bytes (minimum {})",
                    size, ARTIFACT_MIN_BYTES
                ));
            }
            Some(_) => return None,
            // No Content-Range (server ignored Range): check content-length.
            None => {
                if let Some(len) = resp.content_length() {
                    if len > 1 && len < ARTIFACT_MIN_BYTES {
                        return Some(format!(
                            "ARTIFACT_INVALID: remote video is only {} bytes (minimum {})",
                            len, ARTIFACT_MIN_BYTES
                        ));
                    }
                }
                return None;
            }
        }
    }

    // Local path: size + ffprobe duration.
    let meta = match tokio::fs::metadata(output_url).await {
        Ok(m) if m.is_file() => m,
        _ => {
            return Some(format!(
                "ARTIFACT_INVALID: video artifact does not exist at '{}'",
                output_url
            ));
        }
    };
    if meta.len() < ARTIFACT_MIN_BYTES {
        return Some(format!(
            "ARTIFACT_INVALID: video artifact is only {} bytes (minimum {})",
            meta.len(),
            ARTIFACT_MIN_BYTES
        ));
    }

    // Best-effort duration check via ffprobe; skip silently if ffprobe is
    // unavailable (exit code NotFound) so review still runs.
    let probe = tokio::process::Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
            output_url,
        ])
        .output()
        .await;
    if let Ok(out) = probe {
        if out.status.success() {
            let dur: f64 = String::from_utf8_lossy(&out.stdout)
                .trim()
                .parse()
                .unwrap_or(0.0);
            if dur < ARTIFACT_MIN_DURATION_SECS {
                return Some(format!(
                    "ARTIFACT_INVALID: video duration is {:.2}s (minimum {}s) — likely truncated",
                    dur, ARTIFACT_MIN_DURATION_SECS
                ));
            }
        } else {
            // ffprobe ran but failed (e.g. moov atom not found = corrupt file).
            // Only skip if ffprobe is not installed (NotFound); otherwise reject.
            let stderr = String::from_utf8_lossy(&out.stderr);
            if !stderr.contains("No such file") && !stderr.is_empty() {
                return Some(format!(
                    "ARTIFACT_INVALID: ffprobe failed on '{}' — {} (file may be corrupt/truncated)",
                    output_url,
                    stderr.trim()
                ));
            }
        }
    }
    None
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviewResult {
    pub pass: bool,
    pub score: i32,
    pub feedback: String,
    pub retry_hint: Option<String>,
    pub failing_section: Option<String>,
}

/// Review a rendered output using the unified Qwen-first fallback chain (§52):
///   1. Qwen (qwen3.7-plus — FULL video native, images, audio; the default
///      multimodal reviewer. First in the §6 fallback order, replacing Ollama.)
///   2. NVIDIA NIM (images/audio natively; video via evenly-sampled frames)
///   3. AWS Bedrock (images/audio/text)
///   4. Gemini 2.5 Flash (full video inlineData, images, audio — last resort)
pub async fn review_render(
    state: &Arc<AppState>,
    output_url: &str,
    original_prompt: &str,
    tool_name: &str,
    delivery_id: Option<uuid::Uuid>,
) -> ReviewResult {
    let prompt = review_prompt(original_prompt, tool_name, output_url);

    // ── DETERMINISTIC GATE (§CRIT, Sep 2 2026) ──
    // Before spending any reviewer calls: reject provably-invalid video
    // artifacts (0-byte / truncated). This is the boundary that failed during
    // the empty-MP4 incident — every reviewer failure path used to fail OPEN
    // (pass:true, score:0), so garbage got published silently.
    if let Some(reason) = validate_video_artifact(output_url).await {
        tracing::warn!(
            "render_review artifact gate rejected '{}': {}",
            output_url,
            reason
        );
        persist_review(
            state,
            tool_name,
            &ReviewResult {
                pass: false,
                score: 0,
                feedback: reason.clone(),
                retry_hint: Some(
                    "Re-render the output; the previous artifact was empty or corrupt.".to_string(),
                ),
                failing_section: None,
            },
            delivery_id,
            output_url,
        )
        .await;
        return ReviewResult {
            pass: false,
            score: 0,
            feedback: reason,
            retry_hint: Some(
                "Re-render the output; the previous artifact was empty or corrupt.".to_string(),
            ),
            failing_section: None,
        };
    }

    // 1. Try Qwen (qwen3.7-plus) — FULL video native (DashScope multimodal
    //    content parts). First in the unified §6 fallback chain (§52 GAP C+D).
    if let Some(qwen) = state.qwen_client.as_ref() {
        let review = run_review_via_qwen(qwen, output_url, &prompt).await;
        if review.score > 0 {
            persist_review(state, tool_name, &review, delivery_id, output_url).await;
            return review;
        }
    }

    // 2. Try NVIDIA NIM. Images/audio go native; video is sampled into frames
    //    because no NIM model served on this account accepts `video_url`
    //    (Cosmos-Reason2 is 404; the chat VLMs 500/timeout on it).
    let ext = output_url.rsplit('.').next().unwrap_or("").to_lowercase();
    let is_video = matches!(ext.as_str(), "mp4" | "mov" | "mkv" | "webm" | "avi");
    if let Some(nim) = state.nvidia_nim_vision_client.as_ref() {
        let review = if is_video {
            run_review_via_nim_frames(nim, output_url, &prompt).await
        } else {
            run_review_via_nim(nim, output_url, &prompt).await
        };
        if review.score > 0 {
            persist_review(state, tool_name, &review, delivery_id, output_url).await;
            return review;
        }
    }

    // 3. Try Bedrock (images/audio/text)
    if let Some(bedrock) = state.bedrock_client.as_ref() {
        let review = run_review_via_bedrock(bedrock, output_url, &prompt, is_video).await;
        if review.score > 0 {
            persist_review(state, tool_name, &review, delivery_id, output_url).await;
            return review;
        }
    }

    // 4. Fall back to Gemini (full video inlineData, images, audio)
    let gemini = match state
        .video_gemini_client
        .as_ref()
        .or(state.gemini_client.as_ref())
    {
        Some(g) => g,
        None => {
            let review = unavailable_review(
                "no reviewer (Qwen, NIM, Bedrock, or Gemini) is configured".to_string(),
            );
            tracing::warn!(
                "⚠️ No reviewer configured for '{}' — accepting artifact after deterministic gate",
                output_url
            );
            persist_review(state, tool_name, &review, delivery_id, output_url).await;
            return review;
        }
    };

    let review = run_review_via_gemini(gemini, output_url, &prompt).await;
    // Every reviewer failed to return a verdict (quota/outage). The artifact
    // already cleared the deterministic gate, so ship it and mark the review as
    // unavailable instead of failing the delivery and burning retries.
    let review = if review.score == 0 {
        tracing::warn!(
            "⚠️ All reviewers unavailable for '{}' ({}) — accepting artifact after deterministic gate",
            output_url,
            review.feedback
        );
        unavailable_review(review.feedback)
    } else {
        review
    };
    persist_review(state, tool_name, &review, delivery_id, output_url).await;
    review
}

/// Run review via Qwen (qwen3.7-plus — full video native, images, audio).
///
/// §52 GAP A: this is an AGENTIC reviewer — Qwen runs a bounded ReAct tool
/// loop (`probe_media` to gather deterministic evidence, `finish_review` to
/// submit its verdict) instead of a single-shot prompt. If the tool loop
/// itself hard-fails (model error, timeout, turn exhaustion) we fall back to
/// the single-shot `multimodal_review_via_qwen` rather than failing closed.
async fn run_review_via_qwen(qwen: &QwenClient, output_url: &str, prompt: &str) -> ReviewResult {
    let agentic = agentic_review_via_qwen(qwen, output_url, prompt).await;
    // A real verdict (score 1-10) means the loop succeeded. If the loop failed
    // (score 0 + "Agentic Qwen review failed/..."), degrade to single-shot.
    let loop_failed = agentic.score == 0
        && (agentic.feedback.contains("tool loop failed")
            || agentic.feedback.contains("turns without a verdict"));
    if !loop_failed {
        return agentic;
    }

    let response = match multimodal_review_via_qwen(qwen, output_url, prompt).await {
        Ok(r) => r,
        Err(e) => {
            return ReviewResult {
                pass: false,
                score: 0,
                feedback: format!("Qwen review call failed: {}", e),
                retry_hint: None,
                failing_section: None,
            };
        }
    };
    parse_review_response(&response)
}

/// Build the two tools the agentic reviewer may call:
///  - `probe_media` — deterministic technical evidence (duration, resolution,
///    audio stream, codecs) gathered via ffprobe. Lets the model VERIFY
///    against the brief instead of guessing.
///  - `finish_review` — submit the final structured verdict. The loop ends
///    (and the verdict is returned) as soon as this is called.
fn reviewer_tools() -> Vec<FunctionDeclaration> {
    vec![
        FunctionDeclaration {
            name: "probe_media".to_string(),
            description: "Gather deterministic technical metadata about the rendered artifact (duration, resolution, fps, audio streams, size, codecs). Call this when the brief has technical expectations or when you need evidence before scoring. Returns a plain-text JSON summary.".to_string(),
            parameters: Parameters {
                param_type: "object".to_string(),
                properties: HashMap::new(),
                required: vec![],
            },
        },
        FunctionDeclaration {
            name: "finish_review".to_string(),
            description: "Submit the final verdict. score is 1-10 (>=6 ships, <=5 re-render). feedback is a short evidence-based justification. retry_hint is a one-sentence concrete fix to prepend to the render prompt when score <=5 (omit/null when shipping). failing_section identifies the specific scene/section that failed (e.g. 'scene 2', 'intro', 'outro') so only that part is regenerated — omit/null when the whole render is fine or the defect is global.".to_string(),
            parameters: Parameters {
                param_type: "object".to_string(),
                properties: {
                    let mut p: HashMap<String, PropertyDefinition> = HashMap::new();
                    p.insert(
                        "score".to_string(),
                        PropertyDefinition {
                            prop_type: "integer".to_string(),
                            description: "QA verdict 1-10; >=6 = buyer-quality".to_string(),
                            items: None,
                        },
                    );
                    p.insert(
                        "feedback".to_string(),
                        PropertyDefinition {
                            prop_type: "string".to_string(),
                            description: "Short evidence-based justification".to_string(),
                            items: None,
                        },
                    );
                    p.insert(
                        "retry_hint".to_string(),
                        PropertyDefinition {
                            prop_type: "string".to_string(),
                            description: "Optional one-sentence fix when score <=5".to_string(),
                            items: None,
                        },
                    );
                    p
                },
                required: vec!["score".to_string(), "feedback".to_string()],
            },
        },
    ]
}

/// System instruction that makes the Qwen reviewer an agent (decide → observe
/// → judge) rather than a single-turn prompt. Explicitly forbids prose answers:
/// every turn must either probe or finish.
fn reviewer_system_prompt() -> String {
    "You are an agentic QA reviewer for an AI video production studio. A paying \
     client will receive this output — verify it rigorously against the brief.

You have exactly two tools:
1. probe_media — gather deterministic technical evidence about the artifact \
     (duration, resolution, fps, audio, size, codecs). Use it whenever the \
     brief specifies technical requirements or when in doubt.
2. finish_review — submit your verdict. You must end with this tool: \
     {\"score\": 1-10, \"feedback\": \"...\", \"retry_hint\": \"...\", \"failing_section\": \"...\"}. \
     failing_section is the specific scene/section that failed (e.g. \"scene 2\", \"intro\", \"outro\") \
     so only that part is regenerated; omit when the defect is global or the render ships.

Work like an inspector: inspect the attached media, probe for evidence, THEN \
finish. Do not answer in prose — call a tool on every single turn. A score of \
6+ is buyer-quality; 5 or below means the caller will re-render using your \
retry_hint."
        .to_string()
}

/// Extract the media the reviewer should look at (video / image / audio, native
/// DashScope parts) from the artifact. Local temp download is used for base64
/// embedding of small files; larger files pass the remote URL to DashScope.
async fn build_media_content_parts(output_url: &str) -> Vec<serde_json::Value> {
    const B64_MEDIA_MAX_BYTES: u64 = 7 * 1024 * 1024;
    let is_remote_url = output_url.starts_with("http://") || output_url.starts_with("https://");

    let local = match download_to_temp(output_url).await {
        Ok(Some((path, _))) => Some(path),
        _ => None,
    };
    let local_path: &Path = local.as_deref().unwrap_or_else(|| Path::new(output_url));
    if !local_path.exists() {
        return Vec::new();
    }

    let ext = local_path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();

    let parts = if is_video_extension(&ext) {
        let bytes = std::fs::read(local_path).unwrap_or_default();
        let part = if is_remote_url && (bytes.len() as u64) > B64_MEDIA_MAX_BYTES {
            serde_json::json!({ "type": "video_url", "video_url": { "url": output_url }, "fps": 2 })
        } else {
            serde_json::json!({
                "type": "video_url",
                "video_url": { "url": format!("data:video/{};base64,{}", ext, BASE64_ENGINE.encode(&bytes)) },
                "fps": 2,
            })
        };
        vec![part]
    } else if is_image_extension(&ext) {
        let bytes = std::fs::read(local_path).unwrap_or_default();
        let part = if is_remote_url && (bytes.len() as u64) > B64_MEDIA_MAX_BYTES {
            serde_json::json!({ "type": "image_url", "image_url": { "url": output_url } })
        } else {
            serde_json::json!({
                "type": "image_url",
                "image_url": { "url": format!("data:image/{};base64,{}", ext, BASE64_ENGINE.encode(&bytes)) },
            })
        };
        vec![part]
    } else if let Some(mime_type) = audio_mime_type(&ext) {
        let bytes = std::fs::read(local_path).unwrap_or_default();
        vec![serde_json::json!({
            "type": "input_audio",
            "input_audio": { "data": format!("data:{};base64,{}", mime_type, BASE64_ENGINE.encode(&bytes)), "format": ext },
        })]
    } else {
        Vec::new()
    };

    if let Some(p) = local {
        let _ = std::fs::remove_file(&p);
    }
    parts
}

/// Agentic QA review via Qwen: multi-turn ReAct loop where the model decides
/// which of `probe_media` / `finish_review` to call. Every turn is a full
/// model round-trip; the loop ends when the model calls `finish_review` (its
/// arguments are parsed into a `ReviewResult`) or after `REVIEWER_MAX_TURNS`.
///
/// The media is attached natively in the first user message so the model can
/// visually/aurally inspect the artifact — not just read a filename (§5).
async fn agentic_review_via_qwen(
    qwen: &QwenClient,
    output_url: &str,
    prompt: &str,
) -> ReviewResult {
    let tools = reviewer_tools();
    let mut messages: Vec<serde_json::Value> =
        vec![serde_json::json!({ "role": "system", "content": reviewer_system_prompt() })];

    let mut user_content: Vec<serde_json::Value> =
        vec![serde_json::json!({ "type": "text", "text": prompt })];
    user_content.extend(build_media_content_parts(output_url).await);
    messages.push(serde_json::json!({ "role": "user", "content": user_content }));

    for _turn in 0..REVIEWER_MAX_TURNS {
        let (response, _usage) = match tokio::time::timeout(
            Duration::from_secs(REVIEWER_CALL_TIMEOUT_SECS),
            qwen.generate_single(&messages, &tools),
        )
        .await
        {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => {
                return ReviewResult {
                    pass: false,
                    score: 0,
                    feedback: format!("Agentic Qwen review tool loop failed: {}", e),
                    retry_hint: None,
                    failing_section: None,
                };
            }
            Err(_) => {
                return ReviewResult {
                    pass: false,
                    score: 0,
                    feedback: format!(
                        "Agentic Qwen review tool loop failed: call exceeded {}s",
                        REVIEWER_CALL_TIMEOUT_SECS
                    ),
                    retry_hint: None,
                    failing_section: None,
                };
            }
        };

        match response {
            QwenResponse::ToolCalls(tool_calls) => {
                // Replay assistant tool-call block so the next round-trip is a
                // complete OpenAI-compatible conversation.
                let assistant_block: Vec<serde_json::Value> = tool_calls
                    .iter()
                    .map(|tc| {
                        serde_json::json!({
                            "id": tc.id,
                            "type": "function",
                            "function": { "name": tc.name, "arguments": reviewer_args_object(&tc.arguments) },
                        })
                    })
                    .collect();
                messages.push(serde_json::json!({
                    "role": "assistant",
                    "content": null,
                    "tool_calls": assistant_block,
                }));

                for tc in &tool_calls {
                    match tc.name.as_str() {
                        "probe_media" => {
                            let evidence = probe_media_artifact(output_url).await;
                            messages.push(serde_json::json!({
                                "role": "tool",
                                "tool_call_id": tc.id,
                                "content": truncate_evidence(&evidence),
                            }));
                        }
                        "finish_review" => {
                            if let Some(review) = parse_finish_review(&tc.arguments) {
                                return review;
                            }
                            messages.push(serde_json::json!({
                                "role": "tool",
                                "tool_call_id": tc.id,
                                "content": "Could not parse your finish_review arguments. Call finish_review with { \"score\": <int 1-10>, \"feedback\": \"...\", \"retry_hint\": \"...\" }.",
                            }));
                        }
                        other => {
                            messages.push(serde_json::json!({
                                "role": "tool",
                                "tool_call_id": tc.id,
                                "content": format!("Unknown reviewer tool '{}'.", other),
                            }));
                        }
                    }
                }
            }
            QwenResponse::Text(text) => {
                // Model answered in prose instead of calling a tool — parse out
                // a verdict if one is embedded, otherwise steer it back.
                if let Some(review) = parse_text_verdict(&text) {
                    return review;
                }
                messages.push(serde_json::json!({ "role": "assistant", "content": text }));
                messages.push(serde_json::json!({
                    "role": "user",
                    "content": "You answered in prose. Call a tool: probe_media for evidence, then finish_review to submit your verdict. Never answer in prose.",
                }));
            }
        }
    }

    ReviewResult {
        pass: false,
        score: 0,
        feedback: format!(
            "Agentic Qwen review tool loop failed: {} turns without a verdict",
            REVIEWER_MAX_TURNS
        ),
        retry_hint: None,
        failing_section: None,
    }
}

/// Parse an embedded `{score, feedback, retry_hint}` JSON verdict from a prose
/// response (a graceful rescue when the model answers in text rather than a
/// tool call).
fn parse_text_verdict(text: &str) -> Option<ReviewResult> {
    let start = text.find('{');
    let end = text.rfind('}');
    let (start, end) = (start?, end?);
    if end <= start {
        return None;
    }
    let candidate = &text[start..=end];
    let json: serde_json::Value = serde_json::from_str(candidate).ok()?;
    parse_finish_review(&json)
}

/// Normalize a Qwen tool-call `arguments` payload into a JSON object for
/// replayed assistant messages (DashScope accepts an object or a string).
fn reviewer_args_object(args: &serde_json::Value) -> serde_json::Value {
    match args {
        serde_json::Value::String(s) => {
            serde_json::from_str::<serde_json::Value>(s).unwrap_or_else(|_| args.clone())
        }
        other => other.clone(),
    }
}

/// Parse a `finish_review` tool-call argument object into a `ReviewResult`.
fn parse_finish_review(args: &serde_json::Value) -> Option<ReviewResult> {
    let score = args
        .get("score")
        .and_then(|s| {
            s.as_i64()
                .map(|v| v as i32)
                .or_else(|| s.as_f64().map(|v| v.round() as i32))
        })
        .unwrap_or(0);
    let feedback = args
        .get("feedback")
        .and_then(|f| f.as_str())
        .unwrap_or("")
        .to_string();
    let retry_hint = args
        .get("retry_hint")
        .and_then(|h| h.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
    let failing_section = args
        .get("failing_section")
        .and_then(|s| s.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
    Some(ReviewResult {
        pass: score >= PASS_THRESHOLD,
        score,
        feedback,
        retry_hint,
        failing_section,
    })
}

/// Deterministic technical probe of a rendered artifact via ffprobe. Gives the
/// agentic reviewer evidence (duration, resolution, fps, audio, codecs, size)
/// it can reason over without guessing.
async fn probe_media_artifact(output_url: &str) -> String {
    let local = match download_to_temp(output_url).await {
        Ok(Some((path, _))) => Some(path),
        _ => None,
    };
    let target: &Path = local.as_deref().unwrap_or_else(|| Path::new(output_url));
    if !target.exists() {
        return "probe_media: artifact not found locally and remote download failed".to_string();
    }

    let probe = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        tokio::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-print_format",
                "json",
                "-show_format",
                "-show_streams",
            ])
            .arg(target)
            .output(),
    )
    .await;
    if let Some(p) = local {
        let _ = std::fs::remove_file(&p);
    }

    match probe {
        Ok(Ok(out)) if out.status.success() => {
            let raw = String::from_utf8_lossy(&out.stdout).to_string();
            match serde_json::from_str::<serde_json::Value>(&raw) {
                Ok(json) => summarize_probe(&json),
                Err(_) => format!(
                    "probe_media: ffprobe output unparseable: {}",
                    raw.chars().take(500).collect::<String>()
                ),
            }
        }
        Ok(Ok(out)) => format!(
            "probe_media: ffprobe failed ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
                .chars()
                .take(300)
                .collect::<String>()
        ),
        Ok(Err(e)) => format!("probe_media: ffprobe error: {}", e),
        Err(_) => {
            "probe_media: ffprobe timed out after 60s (treating artifact as unprobed)".to_string()
        }
    }
}

/// Compact ffprobe JSON into a short evidence line the reviewer can consume.
fn summarize_probe(json: &serde_json::Value) -> String {
    let fmt = &json["format"];
    let mut s = format!(
        "format={} duration_secs={} size_bytes={}",
        fmt["format_name"].as_str().unwrap_or("?"),
        fmt["duration"].as_f64().unwrap_or(0.0),
        fmt["size"].as_u64().unwrap_or(0),
    );
    if let Some(streams) = json["streams"].as_array() {
        for st in streams.iter().take(4) {
            match st["codec_type"].as_str() {
                Some("video") => s.push_str(&format!(
                    " | video: codec={} {}x{} fps={} pix={}",
                    st["codec_name"].as_str().unwrap_or("?"),
                    st["width"].as_u64().unwrap_or(0),
                    st["height"].as_u64().unwrap_or(0),
                    st["r_frame_rate"].as_str().unwrap_or("?"),
                    st["pix_fmt"].as_str().unwrap_or("?"),
                )),
                Some("audio") => s.push_str(&format!(
                    " | audio: codec={} channels={} sample_rate={}",
                    st["codec_name"].as_str().unwrap_or("?"),
                    st["channels"].as_u64().unwrap_or(0),
                    st["sample_rate"].as_str().unwrap_or("?"),
                )),
                _ => {}
            }
        }
    }
    s
}

/// Cap tool-result evidence fed back to the reviewer so a giant probe output
/// can't overflow the context window on repeated probing.
fn truncate_evidence(text: &str) -> String {
    const MAX: usize = 1500;
    if text.len() <= MAX {
        text.to_string()
    } else {
        let mut t = text[..MAX].to_string();
        t.push_str("…[truncated]");
        t
    }
}

/// Run review via NVIDIA NIM vision model (images/audio only).
async fn run_review_via_nim(nim: &NvidiaNimClient, output_url: &str, prompt: &str) -> ReviewResult {
    let response = match multimodal_review_via_nim(nim, output_url, prompt).await {
        Ok(r) => r,
        Err(e) => {
            return ReviewResult {
                pass: false,
                score: 0,
                feedback: format!("NIM review call failed: {}", e),
                retry_hint: None,
                failing_section: None,
            };
        }
    };
    parse_review_response(&response)
}

/// Review a video by sampling frames and asking the NIM VLM.
///
/// No NIM model served on this account accepts whole-video input:
/// `nvidia/cosmos-reason2-8b` is 404 for this key, and the chat VLMs return
/// 500/timeout when handed `video_url`. Six evenly-spaced frames plus the
/// measured duration/resolution are enough to catch brief mismatch, wrong
/// aspect ratio, illegible/overlapping typography, and placeholder content.
async fn run_review_via_nim_frames(
    nim: &NvidiaNimClient,
    output_url: &str,
    prompt: &str,
) -> ReviewResult {
    match nim_frames_review_dense(nim, output_url, prompt).await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("NIM frame review failed for '{}': {}", output_url, e);
            ReviewResult {
                pass: false,
                score: 0,
                feedback: format!("NIM frame review failed: {}", e),
                retry_hint: None,
                failing_section: None,
            }
        }
    }
}

#[allow(dead_code)]
async fn nim_frames_review(
    nim: &NvidiaNimClient,
    output_url: &str,
    prompt: &str,
) -> Result<ReviewResult, Box<dyn std::error::Error + Send + Sync>> {
    // review_video is often handed a local path (outputs/... or /tmp/vs_dl/...).
    // download_to_temp only handles http(s) and returns None for those, which
    // used to abort the NIM frame review before the VLM ever saw a frame.
    let local = Path::new(output_url).is_file();
    let (video_path, should_delete) = if local {
        (PathBuf::from(output_url), false)
    } else {
        match download_to_temp(output_url).await? {
            Some((p, _)) => (p, true),
            None => return Err("could not download artifact for frame review".into()),
        }
    };

    let temp_dir = std::env::temp_dir().join(format!("frames_{}", uuid::Uuid::new_v4()));
    let _ = std::fs::create_dir_all(&temp_dir);

    let result: Result<ReviewResult, Box<dyn std::error::Error + Send + Sync>> = async {
        // Authoritative metadata: the model cannot measure duration or aspect
        // from frames, so give it the ffprobe facts instead of letting it guess.
        let probe = tokio::time::timeout(
            std::time::Duration::from_secs(60),
            tokio::process::Command::new("ffprobe")
                .args([
                    "-v",
                    "error",
                    "-print_format",
                    "json",
                    "-show_format",
                    "-show_streams",
                ])
                .arg(&video_path)
                .output(),
        )
        .await??;
        let json: serde_json::Value = serde_json::from_slice(&probe.stdout).unwrap_or_default();

        // ffprobe emits `duration` as a string, not a number.
        let duration = json["format"]["duration"]
            .as_f64()
            .or_else(|| {
                json["format"]["duration"]
                    .as_str()
                    .and_then(|s| s.parse().ok())
            })
            .unwrap_or(0.0);
        let (width, height) = json["streams"]
            .as_array()
            .and_then(|streams| streams.iter().find(|s| s["codec_type"] == "video"))
            .map(|v| {
                (
                    v["width"].as_u64().unwrap_or(0),
                    v["height"].as_u64().unwrap_or(0),
                )
            })
            .unwrap_or((0, 0));
        let aspect = if height > width && width > 0 {
            "vertical"
        } else if width > height {
            "horizontal"
        } else {
            "square"
        };

        let fps = if duration > 0.0 { 6.0 / duration } else { 1.0 };
        let pattern = temp_dir.join("frame_%d.jpg");
        let status = tokio::time::timeout(
            std::time::Duration::from_secs(120),
            tokio::process::Command::new("ffmpeg")
                .args(["-y", "-v", "error", "-i"])
                .arg(&video_path)
                .args([
                    "-vf",
                    &format!("fps={:.4},scale=800:-2", fps),
                    "-frames:v",
                    "6",
                    "-q:v",
                    "4",
                ])
                .arg(&pattern)
                .status(),
        )
        .await??;
        if !status.success() {
            return Err("ffmpeg could not extract frames".into());
        }

        let mut frames = Vec::new();
        for i in 1..=6 {
            if let Ok(bytes) = std::fs::read(temp_dir.join(format!("frame_{}.jpg", i))) {
                if !bytes.is_empty() {
                    frames.push(bytes);
                }
            }
        }
        if frames.is_empty() {
            return Err("no frames could be extracted".into());
        }

        let frame_prompt = format!(
            "{prompt}\n\nMEASURED METADATA (authoritative — do not guess): \
             duration={duration:.1}s, resolution={width}x{height}, aspect={aspect}. \
             The {n} attached images are frames sampled evenly across the video. \
             Judge brief alignment, aspect correctness, typography legibility \
             (overlapping or truncated titles are defects), and whether the content \
             is repetitive or a placeholder. Keep feedback under 40 words. \
             Return ONLY the JSON object described above.",
            n = frames.len()
        );

        let text = nim.analyze_images_bytes(&frames, &frame_prompt).await?;
        Ok(parse_review_response(&text))
    }
    .await;

    let _ = std::fs::remove_dir_all(&temp_dir);
    if should_delete {
        let _ = std::fs::remove_file(&video_path);
    }
    result
}

/// Model-free checks for objective requirements in the brief.
///
/// These should never depend on a VLM: aspect ratio, delivered vs requested
/// duration, and whether a narration brief actually produced an audio track.
/// Returns human-readable violations (empty = none).
pub async fn brief_violations(
    output_url: &str,
    brief: &str,
    requested_duration_secs: f64,
    require_audio: bool,
) -> Vec<String> {
    let mut violations = Vec::new();
    let lower = brief.to_ascii_lowercase();

    let Ok(Some((path, _))) = download_to_temp(output_url).await else {
        return violations;
    };

    let probe = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        tokio::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-print_format",
                "json",
                "-show_format",
                "-show_streams",
            ])
            .arg(&path)
            .output(),
    )
    .await;

    let json = match probe {
        Ok(Ok(out)) if out.status.success() => {
            serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap_or_default()
        }
        _ => {
            let _ = std::fs::remove_file(&path);
            return violations;
        }
    };
    // Measure the actual audio before deleting the temp file: a stream can
    // exist and still be a silent placeholder track.
    let max_volume = crate::audio::max_volume_db(path.to_string_lossy().as_ref()).ok();
    let _ = std::fs::remove_file(&path);

    let duration = json["format"]["duration"]
        .as_f64()
        .or_else(|| {
            json["format"]["duration"]
                .as_str()
                .and_then(|s| s.parse().ok())
        })
        .unwrap_or(0.0);
    let streams = json["streams"].as_array().cloned().unwrap_or_default();
    let video = streams.iter().find(|s| s["codec_type"] == "video");
    let width = video.and_then(|v| v["width"].as_u64()).unwrap_or(0);
    let height = video.and_then(|v| v["height"].as_u64()).unwrap_or(0);
    let audio_stream = streams.iter().find(|s| s["codec_type"] == "audio");
    let has_audio = audio_stream.is_some();
    let audio_duration = audio_stream
        .and_then(|s| {
            s["duration"]
                .as_f64()
                .or_else(|| s["duration"].as_str().and_then(|v| v.parse().ok()))
        })
        .unwrap_or(0.0);
    let video_duration = video
        .and_then(|s| {
            s["duration"]
                .as_f64()
                .or_else(|| s["duration"].as_str().and_then(|v| v.parse().ok()))
        })
        .unwrap_or(0.0);

    if lower.contains("vertical") && width > height && height > 0 {
        violations.push(format!(
            "brief requires vertical (9:16) output; artifact is {width}x{height} horizontal"
        ));
    }

    if requested_duration_secs > 0.0 && duration > 0.0 {
        let minimum = requested_duration_secs * 0.8;
        if duration < minimum {
            violations.push(format!(
                "artifact is {duration:.1}s but the request asked for {requested_duration_secs:.0}s (minimum {minimum:.0}s)"
            ));
        }
    }

    if (require_audio || lower.contains("narration") || lower.contains("narrated")) && !has_audio {
        violations.push(
            "this service requires narration but the artifact has no audio stream".to_string(),
        );
    }
    if has_audio
        && (require_audio || lower.contains("narration") || lower.contains("narrated"))
        && max_volume.map(|value| value <= -50.0).unwrap_or(false)
    {
        violations.push(format!(
            "artifact audio is silent (peak {:.1} dBFS) — narration was not mapped into the final mux",
            max_volume.unwrap_or(-91.0)
        ));
    }

    // A track that only covers part of the picture is the classic "visuals
    // outrun the voiceover" failure: add_audio used -shortest, or the render
    // was timed independently of the narration. Keep a small codec tolerance.
    if has_audio && audio_duration > 0.0 && video_duration > 0.0 {
        let delta = (audio_duration - video_duration).abs();
        if delta > 0.75 {
            violations.push(format!(
                "audio ({audio_duration:.2}s) and video ({video_duration:.2}s) differ by {delta:.2}s — narration and scene timing are not locked"
            ));
        }
    }

    violations
}

/// Run review via Bedrock (images/audio/text).
async fn run_review_via_bedrock(
    bedrock: &Arc<crate::bedrock_client::BedrockClient>,
    output_url: &str,
    prompt: &str,
    is_video: bool,
) -> ReviewResult {
    if is_video {
        return ReviewResult {
            pass: false,
            score: 0,
            feedback: "Bedrock (Llama 4) does not natively support video input through Converse API — skipped".to_string(),
            retry_hint: None,
        failing_section: None,
        };
    }
    let response = match multimodal_review_via_bedrock(bedrock, output_url, prompt).await {
        Ok(r) => r,
        Err(e) => {
            return ReviewResult {
                pass: false,
                score: 0,
                feedback: format!("Bedrock review call failed: {}", e),
                retry_hint: None,
                failing_section: None,
            };
        }
    };
    parse_review_response(&response)
}

/// Run review via Gemini (fallback path, full video native).
async fn run_review_via_gemini(
    gemini: &GeminiClient,
    output_url: &str,
    prompt: &str,
) -> ReviewResult {
    let calls = GEMINI_VIDEO_CALLS.fetch_add(1, Ordering::Relaxed) + 1;
    if calls > GEMINI_DAILY_LIMIT {
        return ReviewResult {
            pass: false,
            score: 0,
            feedback: format!(
                "Gemini daily quota reached ({}/20 calls this session) — QA skipped. \
                 The render was accepted without Gemini review.",
                GEMINI_DAILY_LIMIT
            ),
            retry_hint: None,
            failing_section: None,
        };
    }

    let response = match multimodal_review_via_gemini(gemini, output_url, prompt).await {
        Ok(r) => r,
        Err(e) => {
            let err_text = e.to_string();
            let is_429 = err_text.contains("429")
                || err_text.contains("RESOURCE_EXHAUSTED")
                || err_text.contains("quota");

            if is_429 {
                if let Some(delay_secs) = parse_gemini_retry_delay(&err_text) {
                    tracing::warn!(
                        "Gemini 429 (call #{}/20). Retrying after {}s delay...",
                        calls,
                        delay_secs
                    );
                    tokio::time::sleep(Duration::from_secs(delay_secs)).await;

                    match multimodal_review_via_gemini(gemini, output_url, prompt).await {
                        Ok(r) => return parse_review_response(&r),
                        Err(retry_err) => {
                            return ReviewResult {
                                pass: false,
                                score: 0,
                                feedback: format!(
                                    "Gemini review failed on retry (call #{}/20): {}",
                                    calls, retry_err
                                ),
                                retry_hint: None,
                                failing_section: None,
                            };
                        }
                    }
                }
            }

            return ReviewResult {
                pass: false,
                score: 0,
                feedback: format!(
                    "Gemini review call failed (call #{}/20): {}",
                    calls, err_text
                ),
                retry_hint: None,
                failing_section: None,
            };
        }
    };
    parse_review_response(&response)
}

/// Parse retryDelay seconds from a Gemini 429 error response JSON.
/// The API returns: "retryDelay": "54.852817327s"
fn parse_gemini_retry_delay(err_text: &str) -> Option<u64> {
    // Look for pattern: "retryDelay": "XYZs"
    let start = err_text.find(r#""retryDelay":"#)?;
    let after = &err_text[start + 14..];
    let quote_start = after.find('"')?;
    let after_quote = &after[quote_start + 1..];
    let quote_end = after_quote.find('"')?;
    let delay_str = &after_quote[..quote_end];
    let delay_str = delay_str.trim_end_matches('s');
    let secs: f64 = delay_str.parse().ok()?;
    // Clamp: a 429's retryDelay can be hours (daily quota reset). Never park the
    // reviewer longer than the shared cap — beyond that it's "unavailable".
    Some((secs.ceil() as u64).clamp(1, REVIEWER_RETRY_MAX_SECS))
}

fn parse_review_response(response: &str) -> ReviewResult {
    let cleaned = response
        .trim()
        .trim_start_matches("```json")
        .trim_start_matches("```")
        .trim_end_matches("```")
        .trim();

    let parsed: serde_json::Value = match serde_json::from_str(cleaned) {
        Ok(v) => v,
        // NIM VLMs sometimes wrap the JSON in prose, especially when the answer
        // arrives via `reasoning_content`. Pull out the first object.
        Err(_) => match extract_json_object(cleaned)
            .and_then(|candidate| serde_json::from_str::<serde_json::Value>(candidate).ok())
        {
            Some(v) => v,
            None => match salvage_review(cleaned) {
                // Truncated JSON: the VLM hit max_tokens mid-string. Salvage
                // the score/feedback instead of reporting "unavailable".
                Some(v) => v,
                None => {
                    return ReviewResult {
                        pass: false,
                        score: 0,
                        feedback: format!(
                            "Unparseable review response: {}",
                            cleaned.chars().take(120).collect::<String>()
                        ),
                        retry_hint: None,
                        failing_section: None,
                    };
                }
            },
        },
    };

    let score = parsed.get("score").and_then(|s| s.as_i64()).unwrap_or(0) as i32;
    let feedback = parsed
        .get("feedback")
        .and_then(|f| f.as_str())
        .unwrap_or("")
        .to_string();
    let retry_hint = parsed
        .get("retry_hint")
        .and_then(|h| h.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());

    ReviewResult {
        pass: score >= PASS_THRESHOLD,
        score,
        feedback,
        retry_hint,
        failing_section: None,
    }
}

/// Recover score/feedback from a JSON response the model truncated at
/// `max_tokens`. Without this, a good review reads as "unavailable".
fn salvage_review(text: &str) -> Option<serde_json::Value> {
    let score_re = regex::Regex::new(r#""score"\s*:\s*(\d+)"#).ok()?;
    let score = score_re
        .captures(text)?
        .get(1)?
        .as_str()
        .parse::<i64>()
        .ok()?;
    let feedback = regex::Regex::new(r#""feedback"\s*:\s*"([^"]*)"#)
        .ok()
        .and_then(|re| re.captures(text))
        .and_then(|c| c.get(1).map(|m| m.as_str().to_string()))
        .unwrap_or_default();
    Some(serde_json::json!({ "score": score, "feedback": feedback }))
}

/// First `{ ... }` span in a response, used when a model wraps JSON in prose.
fn extract_json_object(text: &str) -> Option<&str> {
    let start = text.find('{')?;
    let end = text.rfind('}')?;
    (end > start).then(|| &text[start..=end])
}

fn review_prompt(original_prompt: &str, tool_name: &str, output_url: &str) -> String {
    format!(
        r#"You are a strict QA reviewer for an AI video production studio. A client has paid (or is about to pay) for this output — your job is to verify it matches the original brief and is delivery-quality.

Original brief / request:
"""
{original_prompt}
"""

Tool used to render: {tool_name}
Output artifact path or URL: {output_url}

Inspect the attached media itself when available, not just the filename/path.

Rate the output 1-10 against these criteria (mentally — only return the final score):
- Does it match what the brief asked for?
- Is the visual/render/audio quality good (no artifacts, clean composition, no obvious glitches)?
- Would you be comfortable sending this to a paying client as-is?
- For video: correct duration? smooth playback? audio if expected?
- For image: correct aspect ratio? readable text if any? no distortion?
- For audio: clean narration/music/sound design? understandable? no clipping or obvious defects?

Score ≥6 = ready to ship. Score ≤5 = needs re-render or redo.

If score ≤5, give a CONCRETE retry hint — one sentence the caller can prepend to the prompt to fix the specific issue.

Return ONLY JSON, no markdown:
{{"score": 8, "feedback": "Clean composition, readable title, matches the brief.", "retry_hint": null}}
or
{{"score": 4, "feedback": "Text too small to read on mobile.", "retry_hint": "Use a larger centered title and increase contrast."}}"#,
        original_prompt = original_prompt,
        tool_name = tool_name,
        output_url = output_url,
    )
}

/// Download a cloud URL to a temp file and return its path.
/// Returns `None` if the URL doesn't look like a remote URL.
async fn download_to_temp(
    output_url: &str,
) -> Result<Option<(PathBuf, Vec<u8>)>, Box<dyn std::error::Error + Send + Sync>> {
    if !output_url.starts_with("http://") && !output_url.starts_with("https://") {
        return Ok(None);
    }
    // Same-process fast path: reuse the file this process just uploaded rather
    // than paying egress to download it back (B2 download cap, Nov 2026).
    if let Some(local) = crate::cloud_storage::lookup_local_artifact(output_url) {
        let path = PathBuf::from(&local);
        match std::fs::read(&path) {
            Ok(bytes) if !bytes.is_empty() => {
                tracing::debug!(
                    url = %output_url,
                    path = %path.display(),
                    "QA: reusing local artifact (no download)"
                );
                return Ok(Some((path, bytes)));
            }
            _ => {
                tracing::warn!(
                    "QA: registered local artifact {} unreadable — falling back to download",
                    path.display()
                );
            }
        }
    }
    // Bounded: an unbounded GET wedged QA review for 35+ minutes (E2E-I) with a
    // live heartbeat and zero trace events. On timeout the review degrades to
    // reduced evidence instead of hanging the whole attempt.
    let response = match tokio::time::timeout(
        std::time::Duration::from_secs(120),
        reqwest::get(output_url),
    )
    .await
    {
        Ok(Ok(resp)) => resp,
        Ok(Err(e)) => return Err(e.into()),
        Err(_) => {
            tracing::warn!("QA download timed out after 120s: {}", output_url);
            return Ok(None);
        }
    };
    if !response.status().is_success() {
        // A capped/denied storage backend returns a small XML/HTML error body
        // with a 200-looking read path. Never treat that as media — QA would
        // "analyse" the error page and report phantom defects (Nov 2026 B2 cap).
        let status = response.status();
        let snippet = response
            .text()
            .await
            .unwrap_or_default()
            .chars()
            .take(160)
            .collect::<String>();
        tracing::warn!(
            "QA download blocked (HTTP {}): {} — skipping media review. Body: {}",
            status,
            output_url,
            snippet
        );
        return Ok(None);
    }
    let bytes = response.bytes().await.unwrap_or_default().to_vec();
    if bytes.is_empty() {
        return Ok(None);
    }
    let ext = output_url
        .rsplit('.')
        .next()
        .and_then(|s| if s.len() <= 5 { Some(s) } else { None })
        .unwrap_or("mp4");
    let temp_path = std::env::temp_dir().join(format!("review_{}.{}", uuid::Uuid::new_v4(), ext));
    std::fs::write(&temp_path, &bytes)?;
    tracing::debug!(url = %output_url, path = %temp_path.display(), "Downloaded cloud URL to temp file for QA review");
    Ok(Some((temp_path, bytes)))
}

/// Analyze media via NVIDIA NIM vision model (images and audio only — no native video).
async fn multimodal_review_via_nim(
    nim: &NvidiaNimClient,
    output_url: &str,
    prompt: &str,
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    let _downloaded = download_to_temp(output_url).await?;
    let (local_path_buf, local_url_owned) = match _downloaded.as_ref() {
        Some((path, _)) => (Some(path.clone()), Some(path.to_string_lossy().to_string())),
        None => (None, None),
    };
    let local_path: &Path = local_path_buf
        .as_deref()
        .unwrap_or_else(|| Path::new(output_url));
    let local_url: &str = local_url_owned.as_deref().unwrap_or(output_url);

    if !local_path.exists() {
        return nim.generate_text(prompt).await.map_err(Into::into);
    }

    let ext = local_path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.to_ascii_lowercase())
        .unwrap_or_default();

    let result = if is_image_extension(&ext) {
        let bytes = std::fs::read(local_path)?;
        nim.analyze_image_bytes(&bytes, prompt)
            .await
            .map_err(Into::into)
    } else if is_video_extension(&ext) {
        Err("NVIDIA NIM does not support native video analysis — falling back to native video model".into())
    } else if let Some(mime_type) = audio_mime_type(&ext) {
        let bytes = std::fs::read(local_path)?;
        nim.analyze_audio_bytes(&bytes, mime_type, prompt)
            .await
            .map_err(Into::into)
    } else {
        nim.generate_text(prompt).await.map_err(Into::into)
    };

    if let Some((temp_path, _)) = _downloaded {
        let _ = std::fs::remove_file(&temp_path);
    }

    result
}

/// Analyze media via Qwen (qwen3.7-plus — full video native incl. audio).
/// Uses DashScope OpenAI-compatible multimodal content parts:
///   video → {"type":"video_url",...,"fps":2}
///   image → {"type":"image_url","image_url":{"url":...}}
///   audio → {"type":"input_audio","input_audio":{"data":...,"format":...}}
/// DashScope base64 data-URIs are limited to ~7MB per file; larger renders
/// (long videos) are passed as the original HTTP(S) output URL and fetched
/// server-side.
async fn multimodal_review_via_qwen(
    qwen: &QwenClient,
    output_url: &str,
    prompt: &str,
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    // DashScope rejects base64 payloads above ~7MB — route big files through
    // a server-side fetch of the original HTTP(S) URL instead.
    const B64_MEDIA_MAX_BYTES: u64 = 7 * 1024 * 1024;
    let is_remote_url = output_url.starts_with("http://") || output_url.starts_with("https://");

    let _downloaded = download_to_temp(output_url).await?;
    let (local_path_buf, _) = match _downloaded.as_ref() {
        Some((path, _)) => (Some(path.clone()), ()),
        None => (None, ()),
    };
    let local_path: &Path = local_path_buf
        .as_deref()
        .unwrap_or_else(|| Path::new(output_url));

    if !local_path.exists() {
        return qwen.generate_text(prompt).await.map_err(Into::into);
    }

    let ext = local_path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.to_ascii_lowercase())
        .unwrap_or_default();

    let result = if is_video_extension(&ext) {
        let bytes = std::fs::read(local_path)?;
        let part = if is_remote_url && (bytes.len() as u64) > B64_MEDIA_MAX_BYTES {
            serde_json::json!({
                "type": "video_url",
                "video_url": { "url": output_url },
                "fps": 2,
            })
        } else {
            let b64 = BASE64_ENGINE.encode(&bytes);
            serde_json::json!({
                "type": "video_url",
                "video_url": { "url": format!("data:video/{};base64,{}", ext, b64) },
                "fps": 2,
            })
        };
        qwen.generate_multimodal(prompt, &[part], 2048)
            .await
            .map_err(Into::into)
    } else if is_image_extension(&ext) {
        let bytes = std::fs::read(local_path)?;
        let part = if is_remote_url && (bytes.len() as u64) > B64_MEDIA_MAX_BYTES {
            serde_json::json!({
                "type": "image_url",
                "image_url": { "url": output_url },
            })
        } else {
            let b64 = BASE64_ENGINE.encode(&bytes);
            serde_json::json!({
                "type": "image_url",
                "image_url": { "url": format!("data:image/{};base64,{}", ext, b64) },
            })
        };
        qwen.generate_multimodal(prompt, &[part], 2048)
            .await
            .map_err(Into::into)
    } else if let Some(mime_type) = audio_mime_type(&ext) {
        let bytes = std::fs::read(local_path)?;
        let b64 = BASE64_ENGINE.encode(&bytes);
        let part = serde_json::json!({
            "type": "input_audio",
            "input_audio": {
                "data": format!("data:{};base64,{}", mime_type, b64),
                "format": ext,
            },
        });
        qwen.generate_multimodal(prompt, &[part], 2048)
            .await
            .map_err(Into::into)
    } else {
        qwen.generate_text(prompt).await.map_err(Into::into)
    };

    if let Some((temp_path, _)) = _downloaded {
        let _ = std::fs::remove_file(&temp_path);
    }

    result
}

/// Analyze media via Bedrock (text only — Llama 4 Maverick Converse API supports
/// image/video content blocks, but the SDK image/video support needs builder
/// imports not yet exposed from bedrock_client.rs. For images/video, Qwen/NIM
/// handle those before Bedrock in the chain.
async fn multimodal_review_via_bedrock(
    bedrock: &Arc<crate::bedrock_client::BedrockClient>,
    _output_url: &str,
    prompt: &str,
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    use crate::bedrock_client::BedrockResponse;
    use aws_sdk_bedrockruntime::types::{ContentBlock, ConversationRole, Message};

    let msg = Message::builder()
        .role(ConversationRole::User)
        .content(ContentBlock::Text(prompt.to_string()))
        .build()
        .map_err(|e| format!("Failed to build Bedrock message: {}", e))?;

    let response = bedrock
        .generate_single("You are a strict QA reviewer.", &[msg], &[])
        .await
        .map_err(|e| format!("Bedrock QA review failed: {}", e))?;

    match response {
        BedrockResponse::Text(t) => Ok(t),
        _ => Err("Bedrock returned tool calls instead of text".into()),
    }
}

/// Analyze media via Gemini (full video native, images, audio).
async fn multimodal_review_via_gemini(
    gemini: &GeminiClient,
    output_url: &str,
    prompt: &str,
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    let _downloaded = download_to_temp(output_url).await?;
    let (local_path_buf, local_url_owned) = match _downloaded.as_ref() {
        Some((path, _)) => (Some(path.clone()), Some(path.to_string_lossy().to_string())),
        None => (None, None),
    };
    let local_path: &Path = local_path_buf
        .as_deref()
        .unwrap_or_else(|| Path::new(output_url));
    let local_url: &str = local_url_owned.as_deref().unwrap_or(output_url);

    if !local_path.exists() {
        return gemini.generate_text(prompt).await;
    }

    let ext = local_path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.to_ascii_lowercase())
        .unwrap_or_default();

    let result = if is_image_extension(&ext) {
        let bytes = std::fs::read(local_path)?;
        gemini.analyze_image_bytes(&bytes, prompt).await
    } else if is_video_extension(&ext) {
        gemini
            .analyze_video_content(local_url, Some(prompt.to_string()))
            .await
    } else if let Some(mime_type) = audio_mime_type(&ext) {
        let bytes = std::fs::read(local_path)?;
        gemini.analyze_audio_bytes(&bytes, mime_type, prompt).await
    } else {
        gemini.generate_text(prompt).await
    };

    if let Some((temp_path, _)) = _downloaded {
        let _ = std::fs::remove_file(&temp_path);
    }

    result
}

fn is_image_extension(ext: &str) -> bool {
    matches!(ext, "png" | "jpg" | "jpeg" | "webp" | "gif")
}

fn is_video_extension(ext: &str) -> bool {
    matches!(ext, "mp4" | "mov" | "mkv" | "webm" | "avi")
}

fn audio_mime_type(ext: &str) -> Option<&'static str> {
    match ext {
        "mp3" => Some("audio/mpeg"),
        "wav" => Some("audio/wav"),
        "aac" => Some("audio/aac"),
        "flac" => Some("audio/flac"),
        "ogg" => Some("audio/ogg"),
        "m4a" => Some("audio/mp4"),
        _ => None,
    }
}

/// Reusable NIM video-content analysis via frame sampling (owner directive
/// Nov 18 2026 — de-gemini-fication). Works on a local path OR a cloud URL;
/// samples frames evenly with ffmpeg and sends them to the NIM vision
/// model. Used by the review_video tool and any other full-video analysis
/// that used to hard-require `GeminiClient::analyze_video_content`.
pub async fn nim_video_analysis_text(
    nim: &NvidiaNimClient,
    source: &str,
    prompt: &str,
) -> Result<String, String> {
    // Download remote artifacts to a temp file; local paths pass through.
    let downloaded = if source.starts_with("http://") || source.starts_with("https://") {
        Some(
            download_to_temp(source)
                .await
                .map_err(|e| format!("video analysis download failed: {e}"))?
                .ok_or("video analysis: artifact not found")?
                .0,
        )
    } else {
        None
    };
    let local_path: std::path::PathBuf = downloaded
        .as_ref()
        .map(|p| p.clone())
        .unwrap_or_else(|| std::path::PathBuf::from(source));

    let result = sample_frames_and_analyze(nim, &local_path, prompt).await;
    if let Some(tmp) = downloaded {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Sample frames evenly across a local video and analyze them with the NIM
/// vision model. Shared by QA review and the review_video tool.
#[allow(dead_code)]
async fn sample_frames_and_analyze(
    nim: &NvidiaNimClient,
    video_path: &std::path::Path,
    prompt: &str,
) -> Result<String, String> {
    if !video_path.exists() {
        return Err(format!("video file not found: {}", video_path.display()));
    }
    let temp_dir = std::env::temp_dir().join(format!("frames_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&temp_dir).map_err(|e| format!("temp dir: {e}"))?;

    // Probe duration for even sampling.
    let probe = tokio::process::Command::new("ffprobe")
        .args(["-v", "error", "-print_format", "json", "-show_format"])
        .arg(video_path)
        .output()
        .await
        .map_err(|e| format!("ffprobe failed: {e}"))?;
    let json: serde_json::Value = serde_json::from_slice(&probe.stdout).unwrap_or_default();
    let duration = json["format"]["duration"]
        .as_str()
        .and_then(|d| d.parse::<f64>().ok())
        .unwrap_or(0.0);

    let frame_pattern = temp_dir.join("frame_%02d.jpg");
    let n_frames: u32 = 8;
    let output = if duration > 1.0 {
        let step = (duration / f64::from(n_frames)).max(0.5);
        tokio::process::Command::new("ffmpeg")
            .args(["-y", "-v", "error"])
            .arg("-i")
            .arg(video_path)
            .arg("-vf")
            .arg(format!("fps=1/{step},scale=640:-2"))
            .arg("-frames:v")
            .arg(n_frames.to_string())
            .arg("-q:v")
            .arg("3")
            .arg(&frame_pattern)
            .output()
            .await
    } else {
        tokio::process::Command::new("ffmpeg")
            .args(["-y", "-v", "error"])
            .arg("-i")
            .arg(video_path)
            .arg("-vf")
            .arg("fps=1,scale=640:-2")
            .arg("-frames:v")
            .arg(n_frames.to_string())
            .arg("-q:v")
            .arg("3")
            .arg(&frame_pattern)
            .output()
            .await
    };
    let out = output.map_err(|e| format!("ffmpeg failed: {e}"))?;
    if !out.status.success() {
        let _ = std::fs::remove_dir_all(&temp_dir);
        return Err(format!(
            "ffmpeg could not extract frames: {}",
            String::from_utf8_lossy(&out.stderr)
                .chars()
                .take(200)
                .collect::<String>()
        ));
    }

    let mut frames: Vec<Vec<u8>> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&temp_dir) {
        let mut paths: Vec<_> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.extension()
                    .and_then(|x| x.to_str())
                    .map(|x| x.eq_ignore_ascii_case("jpg"))
                    .unwrap_or(false)
            })
            .collect();
        paths.sort();
        for p in paths {
            if let Ok(bytes) = std::fs::read(&p) {
                frames.push(bytes);
            }
        }
    }
    if frames.is_empty() {
        let _ = std::fs::remove_dir_all(&temp_dir);
        return Err("no frames could be extracted".into());
    }

    let n = frames.len();
    let full_prompt = format!(
        "The {n} attached images are frames sampled evenly across one video. \
Analyze the video as a whole: overall content, narrative arc, scene changes, \
text/graphics present, visual style, and anything notable. {prompt}"
    );
    let analysis = nim
        .analyze_images_bytes(&frames, &full_prompt)
        .await
        .map_err(|e| format!("NIM vision analysis failed: {e}"))?;
    let _ = std::fs::remove_dir_all(&temp_dir);
    Ok(analysis)
}

/// Append the review to the audit table. Non-fatal — logging only.
async fn persist_review(
    state: &Arc<AppState>,
    tool_name: &str,
    review: &ReviewResult,
    delivery_id: Option<uuid::Uuid>,
    output_url: &str,
) {
    let _ = sqlx::query(
        "INSERT INTO blender_render_reviews
           (tool_name, delivery_id, output_url, pass, score, feedback, retry_hint)
         VALUES ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(tool_name)
    .bind(delivery_id)
    .bind(output_url)
    .bind(review.pass)
    .bind(review.score)
    .bind(&review.feedback)
    .bind(review.retry_hint.as_deref())
    .execute(&state.db_pool)
    .await;
}

// ─── Dense, distinct-frame review ──────────────────────────────────────────
// Owner decision Dec 4 2026: six evenly-spaced frames are not enough. Review
// every distinct visual: a dense 1 fps pass (configurable) plus the
// all-frame deterministic FFmpeg gates (freezedetect/blackdetect/luma).
// Literal 30 fps is 1,560 frames per 52s video and 130+ GLM calls; the dense
// pass + key visual changes is the practical all-distinct-frame coverage.
// Frames are batched so each GLM request stays small and the verdicts are
// aggregated conservatively (min score; any failing batch fails the review).

struct DenseFrames {
    frames: Vec<(f64, Vec<u8>)>,
    duration: f64,
    width: u32,
    height: u32,
    fps: f64,
}

fn review_frame_fps() -> f64 {
    std::env::var("REVIEW_FRAME_FPS")
        .ok()
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|v| *v >= 0.5 && *v <= 4.0)
        .unwrap_or(1.0)
}

fn review_frame_max() -> usize {
    std::env::var("REVIEW_MAX_FRAMES")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|v| *v >= 24 && *v <= 400)
        .unwrap_or(180)
}

fn review_frame_batch() -> usize {
    std::env::var("REVIEW_BATCH_FRAMES")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|v| *v >= 4 && *v <= 20)
        .unwrap_or(8)
}

async fn extract_dense_frames(
    video_path: &Path,
    requested_fps: f64,
    max_width: u32,
) -> Result<DenseFrames, Box<dyn std::error::Error + Send + Sync>> {
    if !video_path.is_file() {
        return Err(format!("video file not found: {}", video_path.display()).into());
    }
    let probe = tokio::process::Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-print_format",
            "json",
            "-show_format",
            "-show_streams",
        ])
        .arg(video_path)
        .output()
        .await?;
    if !probe.status.success() {
        return Err(format!(
            "ffprobe failed: {}",
            String::from_utf8_lossy(&probe.stderr)
                .chars()
                .take(200)
                .collect::<String>()
        )
        .into());
    }
    let json: serde_json::Value = serde_json::from_slice(&probe.stdout).unwrap_or_default();
    let duration = json["format"]["duration"]
        .as_str()
        .and_then(|s| s.parse::<f64>().ok())
        .or_else(|| json["format"]["duration"].as_f64())
        .unwrap_or(0.0);
    let video_stream = json["streams"]
        .as_array()
        .and_then(|streams| streams.iter().find(|s| s["codec_type"] == "video"));
    let width = video_stream.and_then(|s| s["width"].as_u64()).unwrap_or(0) as u32;
    let height = video_stream.and_then(|s| s["height"].as_u64()).unwrap_or(0) as u32;

    let max_frames = review_frame_max();
    let mut fps = requested_fps.max(0.25);
    if duration > 0.5 && duration * fps > max_frames as f64 {
        fps = max_frames as f64 / duration;
    }
    if fps < 0.25 {
        fps = 0.25;
    }

    let temp_dir = std::env::temp_dir().join(format!("dense_frames_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&temp_dir)?;
    let pattern = temp_dir.join("frame_%04d.jpg");
    let output = tokio::process::Command::new("ffmpeg")
        .args(["-y", "-v", "error", "-i"])
        .arg(video_path)
        .arg("-vf")
        .arg(format!("fps={fps:.4},scale={max_width}:-2"))
        .args(["-q:v", "4"])
        .arg(&pattern)
        .output()
        .await?;
    if !output.status.success() {
        let _ = std::fs::remove_dir_all(&temp_dir);
        return Err(format!(
            "ffmpeg could not extract frames: {}",
            String::from_utf8_lossy(&output.stderr)
                .chars()
                .take(200)
                .collect::<String>()
        )
        .into());
    }
    let mut paths: Vec<PathBuf> = std::fs::read_dir(&temp_dir)
        .map(|entries| {
            entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.extension()
                        .and_then(|x| x.to_str())
                        .map(|x| x.eq_ignore_ascii_case("jpg"))
                        .unwrap_or(false)
                })
                .collect()
        })
        .unwrap_or_default();
    paths.sort();
    let mut frames = Vec::new();
    for (idx, path) in paths.iter().enumerate() {
        if let Ok(bytes) = std::fs::read(path) {
            if !bytes.is_empty() {
                frames.push((idx as f64 / fps, bytes));
            }
        }
    }
    let _ = std::fs::remove_dir_all(&temp_dir);
    if frames.is_empty() {
        return Err("no frames could be extracted".into());
    }
    Ok(DenseFrames {
        frames,
        duration,
        width,
        height,
        fps,
    })
}

async fn review_dense_frames(
    nim: &NvidiaNimClient,
    dense: &DenseFrames,
    prompt: &str,
) -> Result<ReviewResult, Box<dyn std::error::Error + Send + Sync>> {
    let batch_size = review_frame_batch();
    let total = dense.frames.len();
    let batches = (total + batch_size - 1) / batch_size;
    let aspect = if dense.height > dense.width && dense.width > 0 {
        "vertical"
    } else if dense.width > dense.height {
        "horizontal"
    } else {
        "square"
    };
    let mut reviews: Vec<ReviewResult> = Vec::new();
    for (bi, chunk) in dense.frames.chunks(batch_size).enumerate() {
        let start = chunk.first().map(|f| f.0).unwrap_or(0.0);
        let end = chunk.last().map(|f| f.0).unwrap_or(0.0);
        let images: Vec<Vec<u8>> = chunk.iter().map(|f| f.1.clone()).collect();
        let batch_prompt = format!(
            "{prompt}\n\nDENSE VISUAL REVIEW — batch {}/{}: {} frames at ~{:.2}s intervals covering {:.1}s–{:.1}s of a {:.1}s {aspect} video ({}x{}). Judge this batch against the narration timeline in the prompt and the brief. Be strict about unreadable text, empty/dark frames, text collisions, and visual/narration mismatches. Return ONLY the JSON object described above.",
            bi + 1,
            batches,
            images.len(),
            dense.fps,
            start,
            end,
            dense.duration,
            dense.width,
            dense.height
        );
        let mut text = None;
        let mut last_err = None;
        for attempt in 0..3u64 {
            match nim.analyze_images_bytes(&images, &batch_prompt).await {
                Ok(t) => {
                    text = Some(t);
                    break;
                }
                Err(e) => {
                    last_err = Some(e);
                    if attempt < 2 {
                        tokio::time::sleep(std::time::Duration::from_secs(5 * (attempt + 1))).await;
                    }
                }
            }
        }
        let text = text.ok_or_else(|| {
            last_err.unwrap_or_else(|| "dense review batch produced no response".into())
        })?;
        reviews.push(parse_review_response(&text));
    }
    if reviews.is_empty() {
        return Err("dense review produced no batches".into());
    }
    let min_score = reviews.iter().map(|r| r.score).min().unwrap_or(0);
    let pass = reviews.iter().all(|r| r.pass) && min_score >= PASS_THRESHOLD;
    let feedback = reviews
        .iter()
        .enumerate()
        .map(|(i, r)| format!("[batch {}/{}] {}", i + 1, reviews.len(), r.feedback.trim()))
        .collect::<Vec<_>>()
        .join(" ");
    let retry_hint = reviews
        .iter()
        .min_by_key(|r| r.score)
        .and_then(|r| r.retry_hint.clone());
    Ok(ReviewResult {
        pass,
        score: min_score,
        feedback,
        retry_hint,
        failing_section: None,
    })
}

async fn nim_frames_review_dense(
    nim: &NvidiaNimClient,
    output_url: &str,
    prompt: &str,
) -> Result<ReviewResult, Box<dyn std::error::Error + Send + Sync>> {
    let local = Path::new(output_url).is_file();
    let (video_path, should_delete) = if local {
        (PathBuf::from(output_url), false)
    } else {
        match download_to_temp(output_url).await? {
            Some((p, _)) => (p, true),
            None => return Err("could not download artifact for frame review".into()),
        }
    };
    let dense = extract_dense_frames(&video_path, review_frame_fps(), 640).await?;
    let result = review_dense_frames(nim, &dense, prompt).await;
    if should_delete {
        let _ = std::fs::remove_file(&video_path);
    }
    result
}

#[allow(dead_code)]
async fn sample_frames_and_analyze_dense(
    nim: &NvidiaNimClient,
    video_path: &Path,
    prompt: &str,
) -> Result<String, String> {
    let dense = extract_dense_frames(video_path, review_frame_fps(), 640)
        .await
        .map_err(|e| format!("dense frame extraction failed: {e}"))?;
    let batch_size = 24usize;
    let total = dense.frames.len();
    let batches = (total + batch_size - 1) / batch_size;
    let mut parts = Vec::new();
    for (bi, chunk) in dense.frames.chunks(batch_size).enumerate() {
        let start = chunk.first().map(|f| f.0).unwrap_or(0.0);
        let end = chunk.last().map(|f| f.0).unwrap_or(0.0);
        let images: Vec<Vec<u8>> = chunk.iter().map(|f| f.1.clone()).collect();
        let p = format!(
            "The {} attached images are a dense sample of one video (batch {}/{}, ~{:.2}s apart, covering {:.1}s–{:.1}s of {:.1}s). Analyze the video as a whole: overall content, narrative arc, scene changes, text/graphics present, visual style, and anything notable. {prompt}",
            images.len(),
            bi + 1,
            batches,
            dense.fps,
            start,
            end,
            dense.duration
        );
        let text = nim
            .analyze_images_bytes(&images, &p)
            .await
            .map_err(|e| format!("NIM vision analysis failed: {e}"))?;
        parts.push(text);
    }
    Ok(parts.join("\n\n"))
}
