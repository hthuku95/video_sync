//! HyperFramesClient — HTTP client for the HyperFrames render shim.
//!
//! The shim runs on the media ASG next to the ytdlp service (CPU-only
//! headless-Chrome rendering, no GPU). Flow: POST /render {html} → poll
//! GET /render/:id → download GET /render/:id/file into outputs/.
//!
//! Mirrors the BlenderMCPClient pattern: struct + new() + convenience methods.
//! Used by the `hyperframes_render` agent tool (education + landing_page
//! services take Blender's old slots; Manim is untouched).

use base64::Engine;
use reqwest::Client;
use serde_json::Value;

/// Turn the shim's full check envelope into an actionable error message.
/// Errors are printed first with their fix hints; warnings are summarized so
/// they never push the actual blockers out of the model's context window.
fn format_check_failure(envelope: &Value) -> Option<String> {
    let findings = envelope
        .get("check")
        .and_then(|c| c.get("lint"))
        .and_then(|l| l.get("findings"))
        .and_then(|f| f.as_array())?;
    let errors: Vec<&Value> = findings
        .iter()
        .filter(|f| f.get("severity").and_then(|s| s.as_str()) == Some("error"))
        .collect();
    let warnings = findings
        .iter()
        .filter(|f| f.get("severity").and_then(|s| s.as_str()) == Some("warning"))
        .count();
    if errors.is_empty() {
        return None;
    }
    let mut msg = format!(
        "HyperFrames check failed: {} error(s), {} warning(s). Fix these and call hyperframes_render again:\n",
        errors.len(),
        warnings
    );
    for (i, f) in errors.iter().take(12).enumerate() {
        let code = f.get("code").and_then(|v| v.as_str()).unwrap_or("error");
        let message = f.get("message").and_then(|v| v.as_str()).unwrap_or("");
        let hint = f.get("fixHint").and_then(|v| v.as_str()).unwrap_or("");
        msg.push_str(&format!("{}. [{}] {}\n", i + 1, code, message));
        if !hint.is_empty() {
            msg.push_str(&format!("   FIX: {}\n", hint));
        }
    }
    if errors.len() > 12 {
        msg.push_str(&format!("... and {} more errors.\n", errors.len() - 12));
    }
    msg.push_str(
        "Envelope rules: no Math.random/Date.now/performance.now/requestAnimationFrame; \
         animate transform/opacity only; finite repeat; GSAP and Three are injected by the framework. \
         For Three.js render from the `hf-seek` event (renderAt(time)), never a free-running loop.",
    );
    Some(msg)
}

#[derive(Clone)]
pub struct HyperFramesClient {
    client: Client,
    pub base_url: String,
    /// "shim" (default, media-box HTTP) or "lambda" (Step Functions + S3).
    pub mode: String,
    pub state_machine_arn: String,
    pub render_bucket: String,
}

impl HyperFramesClient {
    pub fn new(base_url: String) -> Self {
        // CPU renders take 30-120s for short compositions; poll loop uses
        // short requests so the client timeout only guards individual calls.
        let client = Client::builder()
            .timeout(std::time::Duration::from_secs(60))
            .build()
            .unwrap_or_default();
        let mode = std::env::var("HYPERFRAMES_MODE")
            .unwrap_or_else(|_| "shim".to_string())
            .to_ascii_lowercase();
        let state_machine_arn = std::env::var("HYPERFRAMES_STATE_MACHINE_ARN").unwrap_or_default();
        let render_bucket = std::env::var("HYPERFRAMES_RENDER_BUCKET").unwrap_or_default();
        Self {
            client,
            base_url: base_url.trim_end_matches('/').to_string(),
            mode,
            state_machine_arn,
            render_bucket,
        }
    }

    /// Lambda path: tar the HTML, upload to S3, start execution, poll to
    /// SUCCEEDED, download OutputS3Uri. Returns local outputs/ path.
    pub async fn render_lambda(
        &self,
        html: &str,
        resolution: Option<&str>,
        filename: &str,
        timeout_secs: u64,
    ) -> Result<String, String> {
        if self.state_machine_arn.is_empty() || self.render_bucket.is_empty() {
            return Err(
                "Lambda mode needs HYPERFRAMES_STATE_MACHINE_ARN + HYPERFRAMES_RENDER_BUCKET"
                    .to_string(),
            );
        }
        // Stage project dir (index.html) and tar.gz it with system tar.
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let proj_dir = std::format!("/tmp/hflambda_{stamp}");
        std::fs::create_dir_all(&proj_dir)
            .map_err(|e| format!("Failed to stage lambda project: {e}"))?;
        std::fs::write(std::format!("{proj_dir}/index.html"), html)
            .map_err(|e| format!("Failed to write index.html: {e}"))?;
        let tar_path = std::format!("/tmp/hflambda_{stamp}.tar.gz");
        let tar_out = std::process::Command::new("tar")
            .args(["-czf", &tar_path, "-C", &proj_dir, "index.html"])
            .output()
            .map_err(|e| format!("tar spawn failed: {e}"))?;
        if !tar_out.status.success() {
            return Err("tar project archive failed".to_string());
        }
        let project_key = std::format!("projects/rust-{stamp}.tar.gz");
        let output_key = std::format!("rust-out-{stamp}.mp4");

        let sdk_config = aws_config::load_defaults(aws_config::BehaviorVersion::latest()).await;
        let s3 = aws_sdk_s3::Client::new(&sdk_config);
        let sfn = aws_sdk_sfn::Client::new(&sdk_config);

        let tar_bytes =
            std::fs::read(&tar_path).map_err(|e| format!("Failed to read tarball: {e}"))?;
        s3.put_object()
            .bucket(&self.render_bucket)
            .key(&project_key)
            .body(tar_bytes.into())
            .send()
            .await
            .map_err(|e| format!("S3 project upload failed: {e}"))?;

        let (width, height) = match resolution
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "portrait" => (1080, 1920),
            "square" => (1080, 1080),
            _ => (1920, 1080),
        };
        let input = serde_json::json!({
            "PlanProtocol": "v1",
            "ProjectS3Uri": std::format!("s3://{}/{project_key}", self.render_bucket),
            "PlanOutputS3Prefix": std::format!("s3://{}/renders/rust-{stamp}/", self.render_bucket),
            "OutputS3Uri": std::format!("s3://{}/{output_key}", self.render_bucket),
            "Config": {"fps": 30, "width": width, "height": height, "format": "mp4"},
        })
        .to_string();
        let start_out = sfn
            .start_execution()
            .state_machine_arn(&self.state_machine_arn)
            .input(input)
            .send()
            .await
            .map_err(|e| format!("Step Functions start failed: {e}"))?;
        let exec_arn: String = start_out.execution_arn().to_string();
        if exec_arn.is_empty() {
            return Err("Step Functions returned no execution ARN".to_string());
        }
        tracing::info!("🎬 HyperFrames Lambda execution: {exec_arn}");

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(timeout_secs);
        loop {
            if tokio::time::Instant::now() > deadline {
                return Err(format!(
                    "Lambda render still not done after {timeout_secs}s"
                ));
            }
            tokio::time::sleep(std::time::Duration::from_secs(20)).await;
            let desc = sfn
                .describe_execution()
                .execution_arn(&exec_arn)
                .send()
                .await
                .map_err(|e| format!("Step Functions poll failed: {e}"))?;
            match desc.status() {
                aws_sdk_sfn::types::ExecutionStatus::Succeeded => break,
                aws_sdk_sfn::types::ExecutionStatus::Failed
                | aws_sdk_sfn::types::ExecutionStatus::TimedOut
                | aws_sdk_sfn::types::ExecutionStatus::Aborted => {
                    return Err(format!(
                        "Lambda render ended {:?}: {}",
                        desc.status(),
                        desc.output().unwrap_or("no output")
                    ))
                }
                _ => {}
            }
        }

        let obj = s3
            .get_object()
            .bucket(&self.render_bucket)
            .key(&output_key)
            .send()
            .await
            .map_err(|e| format!("S3 output fetch failed: {e}"))?;
        let bytes = obj
            .body
            .collect()
            .await
            .map_err(|e| format!("S3 body read failed: {e}"))?
            .into_bytes();
        if (bytes.len() as u64) < 10_000 {
            return Err(format!("Lambda render too small ({} bytes)", bytes.len()));
        }
        std::fs::create_dir_all("outputs")
            .map_err(|e| format!("Failed to create outputs/ dir: {e}"))?;
        let safe: String = filename
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let dest = std::format!("outputs/{safe}");
        std::fs::write(&dest, &bytes).map_err(|e| format!("Failed to write {dest}: {e}"))?;
        let _ = std::fs::remove_file(&tar_path);
        let _ = std::fs::remove_dir_all(&proj_dir);
        tracing::info!("✅ HyperFrames Lambda render ready: {dest}");
        Ok(dest)
    }

    /// Submit an HTML composition. Returns the shim job_id.
    /// Download every remote media URL referenced by the composition into a
    /// bundle that the shim writes next to index.html. The HTML is rewritten to
    /// relative paths, so the renderer never needs outbound network access.
    async fn media_bundle(&self, html: &str) -> (String, Vec<Value>) {
        let mut matches = Vec::new();
        let mut pos = 0usize;
        while pos < html.len() {
            let Some(rel) = html[pos..].find("src=\"http") else {
                break;
            };
            let start = pos + rel + "src=\"".len();
            let Some(end_rel) = html[start..].find('"') else {
                break;
            };
            let end = start + end_rel;
            let src = html[start..end].to_string();
            // Code is not image media. Links and iframes (fonts, stylesheets,
            // embeds) are not media either. GSAP/Three are bundled separately
            // below as local .js assets so the offline renderer can load them.
            let tag_start = html[..start].rfind('<').unwrap_or(0);
            let tag_prefix = html[tag_start..start].to_ascii_lowercase();
            if tag_prefix.starts_with("<link") || tag_prefix.starts_with("<iframe") {
                pos = end + 1;
                continue;
            }
            let lower = src.to_ascii_lowercase();
            let is_script = tag_prefix.starts_with("<script");
            // Runtime libraries are code, but the renderer has no outbound
            // network. Bundle GSAP/Three as local .js assets (kept in the name
            // so the CLI still sees a gsap URL); skip every other script.
            if is_script && !(lower.contains("gsap") || lower.contains("three")) {
                pos = end + 1;
                continue;
            }
            if !is_script
                && (lower.ends_with(".js")
                    || lower.ends_with(".mjs")
                    || lower.ends_with(".css")
                    || lower.ends_with(".json"))
            {
                pos = end + 1;
                continue;
            }
            matches.push((start, end, src, is_script));
            pos = end + 1;
        }
        if matches.is_empty() {
            return (html.to_string(), Vec::new());
        }

        let mut out = html.to_string();
        let mut media = Vec::new();
        let mut script_assets = Vec::new();
        // Always bundle runtime libraries (they live in <head>, so a plain
        // "last 12" cap would drop them on a media-heavy page); cap images at
        // 11. Apply replacements newest-first so earlier byte offsets stay
        // valid.
        let mut selected = Vec::new();
        let mut media_only = Vec::new();
        for m in matches {
            if m.3 {
                selected.push(m);
            } else {
                media_only.push(m);
            }
        }
        selected.extend(media_only.into_iter().rev().take(11));
        selected.sort_by(|a, b| b.0.cmp(&a.0));
        for (start, end, url, is_script) in selected {
            let response = match self.client.get(&url).send().await {
                Ok(r) if r.status().is_success() => r,
                _ => continue,
            };
            let bytes = match response.bytes().await {
                Ok(b) if b.len() > 1_000 && b.len() < 5_000_000 => b.to_vec(),
                _ => continue,
            };
            let lower = url.to_ascii_lowercase();
            let ext = if lower.contains(".png") {
                "png"
            } else if lower.contains(".webp") {
                "webp"
            } else if lower.contains(".gif") {
                "gif"
            } else if lower.contains(".mp4") {
                "mp4"
            } else if lower.contains(".webm") {
                "webm"
            } else {
                "jpg"
            };
            let name = if is_script {
                if lower.contains("gsap") {
                    "gsap.min.js".to_string()
                } else {
                    "three.min.js".to_string()
                }
            } else {
                format!("media_{}.{}", uuid::Uuid::new_v4(), ext)
            };
            let entry = serde_json::json!({
                "name": name,
                "data": base64::engine::general_purpose::STANDARD.encode(&bytes),
            });
            if is_script {
                script_assets.push(entry);
            } else {
                media.push(entry);
            }
            out.replace_range(start..end, &format!("assets/{name}"));
        }
        // The shim caps the bundle at 12 items in array order. Put runtime
        // scripts first so a media-heavy page can never push GSAP out.
        script_assets.extend(media);
        (out, script_assets)
    }

    /// Local registry search through the shim's Node/CLI runtime. The Rust
    /// container has no Node, and hand-authoring a named effect is a quality
    /// failure when ~450 registry items already implement it.
    pub async fn catalog(
        &self,
        query: &str,
        kind: Option<&str>,
        tag: Option<&str>,
    ) -> Result<Value, String> {
        let mut body = serde_json::json!({ "query": query });
        if let Some(kind) = kind {
            body["type"] = serde_json::json!(kind);
        }
        if let Some(tag) = tag {
            body["tag"] = serde_json::json!(tag);
        }
        let resp = self
            .client
            .post(format!("{}/catalog", self.base_url))
            .json(&body)
            .send()
            .await
            .map_err(|e| format!("HyperFrames catalog failed: {e}"))?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(format!("HyperFrames catalog HTTP {status}: {text}"));
        }
        serde_json::from_str(&text).map_err(|e| format!("HyperFrames catalog parse failed: {e}"))
    }

    /// Install a named registry item in a throwaway project and return its
    /// source files. The agent adapts the snippet into the composition.
    pub async fn add_block(&self, name: &str) -> Result<Value, String> {
        let resp = self
            .client
            .post(format!("{}/add", self.base_url))
            .json(&serde_json::json!({ "name": name }))
            .send()
            .await
            .map_err(|e| format!("HyperFrames add failed: {e}"))?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(format!("HyperFrames add HTTP {status}: {text}"));
        }
        serde_json::from_str(&text).map_err(|e| format!("HyperFrames add parse failed: {e}"))
    }

    /// Transient site capture. Files are returned as base64 so the caller can
    /// upload them to our cloud bucket — nothing stays on the app server.
    pub async fn capture(&self, url: &str) -> Result<Value, String> {
        let resp = self
            .client
            .post(format!("{}/capture", self.base_url))
            .json(&serde_json::json!({ "url": url }))
            .send()
            .await
            .map_err(|e| format!("HyperFrames capture failed: {e}"))?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(format!("HyperFrames capture HTTP {status}: {text}"));
        }
        serde_json::from_str(&text).map_err(|e| format!("HyperFrames capture parse failed: {e}"))
    }

    pub async fn submit(&self, html: &str, resolution: Option<&str>) -> Result<String, String> {
        let (html_body, media) = self.media_bundle(html).await;
        let mut body = serde_json::json!({ "html": html_body });
        if !media.is_empty() {
            body["media"] = serde_json::json!(media);
        }
        if let Some(r) = resolution {
            if ["portrait", "landscape", "square"].contains(&r) {
                body["resolution"] = serde_json::Value::String(r.to_string());
            }
        }
        let resp = self
            .client
            .post(format!("{}/render", self.base_url))
            .json(&body)
            .send()
            .await
            .map_err(|e| format!("HyperFrames submit failed: {e}"))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return Err(format!("HyperFrames submit HTTP {status}: {text}"));
        }
        let json: Value = resp
            .json()
            .await
            .map_err(|e| format!("HyperFrames submit parse failed: {e}"))?;
        json.get("job_id")
            .and_then(|v| v.as_str())
            .map(String::from)
            .ok_or_else(|| "HyperFrames submit response missing job_id".to_string())
    }

    /// Poll one job until done/failed. Short requests, 10s cadence. Returns
    /// the final status envelope so callers can surface check findings and
    /// visual-review evidence to the agent.
    pub async fn poll(&self, job_id: &str, timeout_secs: u64) -> Result<Value, String> {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(timeout_secs);
        loop {
            if tokio::time::Instant::now() > deadline {
                return Err(format!(
                    "HyperFrames job {job_id} still not done after {timeout_secs}s (transient — retry)"
                ));
            }
            tokio::time::sleep(std::time::Duration::from_secs(10)).await;
            let resp = self
                .client
                .get(format!("{}/render/{}", self.base_url, job_id))
                .send()
                .await
                .map_err(|e| format!("HyperFrames poll failed: {e}"))?;
            if !resp.status().is_success() {
                continue;
            }
            let json: Value = match resp.json().await {
                Ok(j) => j,
                Err(_) => continue,
            };
            match json.get("status").and_then(|v| v.as_str()) {
                Some("done") => return Ok(json),
                Some("failed") => {
                    if let Some(msg) = format_check_failure(&json) {
                        return Err(msg);
                    }
                    let err = json
                        .get("error")
                        .and_then(|v| v.as_str())
                        .unwrap_or("render failed");
                    return Err(format!("HyperFrames render failed: {err}"));
                }
                _ => {}
            }
        }
    }

    /// Download the finished MP4 into outputs/. Returns the local path.
    pub async fn download(&self, job_id: &str, filename: &str) -> Result<String, String> {
        std::fs::create_dir_all("outputs")
            .map_err(|e| format!("Failed to create outputs/ dir: {e}"))?;
        let safe: String = filename
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let dest = format!("outputs/{safe}");
        let resp = self
            .client
            .get(format!("{}/render/{}/file", self.base_url, job_id))
            .send()
            .await
            .map_err(|e| format!("HyperFrames download failed: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("HyperFrames file HTTP {}", resp.status()));
        }
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| format!("Failed to read render body: {e}"))?;
        if (bytes.len() as u64) < 10_000 {
            return Err(format!(
                "HyperFrames render too small ({} bytes)",
                bytes.len()
            ));
        }
        std::fs::write(&dest, &bytes).map_err(|e| format!("Failed to write {dest}: {e}"))?;
        Ok(dest)
    }

    /// Full pipeline: submit HTML → poll → download. Returns local outputs/ path.
    /// Routes to Step Functions + S3 when HYPERFRAMES_MODE=lambda.
    pub async fn render_html(
        &self,
        html: &str,
        resolution: Option<&str>,
        filename: &str,
        timeout_secs: u64,
    ) -> Result<String, String> {
        if self.mode == "lambda" {
            return self
                .render_lambda(html, resolution, filename, timeout_secs)
                .await;
        }
        let job_id = self.submit(html, resolution).await?;
        tracing::info!("🎬 HyperFrames job submitted: {job_id}");
        let state = self.poll(&job_id, timeout_secs).await?;
        if let Some(check) = state.get("check") {
            tracing::info!("🔍 HyperFrames check findings: {}", check);
        }
        if let Some(review) = state.get("review") {
            let count = review
                .get("files")
                .and_then(|v| v.as_array())
                .map(|v| v.len())
                .unwrap_or(0);
            tracing::info!("🖼 HyperFrames review frames available: {count}");
        }
        let path = self.download(&job_id, filename).await?;
        tracing::info!("✅ HyperFrames render ready: {path}");
        Ok(path)
    }
}
