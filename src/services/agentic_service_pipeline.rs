use crate::render_review::{review_render, ReviewResult};
use crate::services::workflow_runtime::{NewWorkflow, WorkflowRuntime, WorkflowStatus};
use crate::AppState;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::Arc;
use uuid::Uuid;

pub const AGENT_MAX_RETRIES: i32 = 5;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum ServiceType {
    LandingPage,
    ProductMockup,
    Thumbnails,
    Education,
    Clipping,
    VoiceAudio,
    FullStack,
    BusinessExplainer,
    ManimExplainer,
    WhiteboardAnimation,
    KineticTypography,
    AnimatedInfographic,
    AlgorithmViz,
    InvestorPitch,
    YearInReview,
    IsometricExplainer,
}

impl ServiceType {
    pub fn from_normalized(s: &str) -> Self {
        match s {
            "landing_page" | "saas_demo" | "saas_demo_pack" | "long_form_video"
            | "saas_launch_pack" => Self::LandingPage,
            "product_mockup"
            | "product_explainer"
            | "product_mockup_pack"
            | "three_d_scene"
            | "blender_scene_pack" => Self::ProductMockup,
            "thumbnails" | "thumbnail" | "thumbnail_hero_pack" => Self::Thumbnails,
            "education"
            | "course_lesson"
            | "explainer"
            | "tutorial"
            | "education_explainer_pack" => Self::Education,
            "clipping" | "clip" | "short" | "clip_pack" | "kick_auto_clipper" | "kick" => {
                Self::Clipping
            }
            // Platform split (Oct 2026): youtube/twitch clipping share the clipping core.
            "youtube_clipping" | "youtube_clips" | "yt_clipping" => Self::Clipping,
            "twitch_clipping" | "twitch_clips" | "twitch" => Self::Clipping,
            "business_explainer"
            | "business"
            | "business_case_study"
            | "saas_explainer"
            | "business_explainer_pack" => Self::BusinessExplainer,
            "voice_audio" | "voice" | "voice_audio_pack" | "narration" | "podcast" => {
                Self::VoiceAudio
            }
            "full_stack"
            | "agency_bundle"
            | "agency"
            | "fullstack"
            | "full_stack_production_pack"
            | "agency_bundle_pack" => Self::FullStack,
            "manim_explainer" | "manim" | "manim_only" | "manim_pack" => Self::ManimExplainer,
            "whiteboard" | "whiteboard_animation" | "hand_drawn" | "sketch" | "whiteboard_pack" => {
                Self::WhiteboardAnimation
            }
            "kinetic_typography" | "kinetic_type" | "text_animation" | "type_pack" => {
                Self::KineticTypography
            }
            "animated_infographic"
            | "infographic"
            | "data_story"
            | "chart_animation"
            | "infographic_pack" => Self::AnimatedInfographic,
            "algorithm_viz"
            | "algorithm_visualization"
            | "code_viz"
            | "data_structure"
            | "algorithm_pack" => Self::AlgorithmViz,
            "investor_pitch" | "pitch_deck" | "investor_video" | "pitch_pack" => {
                Self::InvestorPitch
            }
            "year_in_review" | "wrapped" | "annual_recap" | "year_recap" | "wrapped_pack" => {
                Self::YearInReview
            }
            "isometric_explainer" | "isometric" | "isometric_pack" => Self::IsometricExplainer,
            "fallback_summary" | "summary" | "ad" | "advert" => Self::LandingPage,
            _ => Self::LandingPage,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::LandingPage => "landing_page",
            Self::ProductMockup => "product_mockup",
            Self::Thumbnails => "thumbnails",
            Self::Education => "education",
            Self::Clipping => "clipping",
            Self::VoiceAudio => "voice_audio",
            Self::FullStack => "full_stack",
            Self::BusinessExplainer => "business_explainer",
            Self::ManimExplainer => "manim_explainer",
            Self::WhiteboardAnimation => "whiteboard_animation",
            Self::KineticTypography => "kinetic_typography",
            Self::AnimatedInfographic => "animated_infographic",
            Self::AlgorithmViz => "algorithm_viz",
            Self::InvestorPitch => "investor_pitch",
            Self::YearInReview => "year_in_review",
            Self::IsometricExplainer => "isometric_explainer",
        }
    }

    pub fn default_style(&self) -> &'static str {
        match self {
            Self::LandingPage => "premium SaaS explainer, cinematic, clean motion graphics",
            Self::ProductMockup => "modern product showcase, minimal, device-focused",
            Self::Thumbnails => "bold, high-contrast, click-optimized, branded",
            Self::Education => "clear narrated educational explainer, technical diagrams, Manim animations",
            Self::Clipping => "high-retention creator clip pack, captions, branded lower thirds",
            Self::VoiceAudio => "professional podcast-quality audio production, clean mixing",
            Self::FullStack => "full-stack production backend, consistent branding across formats",
            Self::BusinessExplainer => "narrated business explainer, data-driven visuals, professional tone, clean motion graphics",
            Self::ManimExplainer => "Manim-powered animated explainer, clean motion graphics, narrated, no 3D required",
            Self::WhiteboardAnimation => "hand-drawn whiteboard sketch style, marker-on-board, educational, narrated",
            Self::KineticTypography => "dynamic text animation, word-by-word reveal, kinetic type, narrated",
            Self::AnimatedInfographic => "data-driven animated infographic, charts, counters, statistics, narrated",
            Self::AlgorithmViz => "algorithm visualization, code execution flow, data structures, narrated technical explainer",
            Self::InvestorPitch => "professional investor pitch video, motion graphics, narrated, clean brand presentation",
            Self::YearInReview => "personalized year-in-review recap, data-driven highlights, wrapped-style, narrated",
            Self::IsometricExplainer => "isometric 3D explainer, angled perspective view, clean motion graphics, narrated",
        }
    }

    pub fn default_duration_seconds(&self) -> f64 {
        match self {
            Self::LandingPage => 60.0,
            Self::ProductMockup => 30.0,
            Self::Thumbnails => 0.0,
            Self::Education => 90.0,
            Self::Clipping => 30.0,
            Self::VoiceAudio => 45.0,
            Self::FullStack => 90.0,
            Self::BusinessExplainer => 60.0,
            Self::ManimExplainer => 60.0,
            Self::WhiteboardAnimation => 60.0,
            Self::KineticTypography => 30.0,
            Self::AnimatedInfographic => 45.0,
            Self::AlgorithmViz => 90.0,
            Self::InvestorPitch => 90.0,
            Self::YearInReview => 60.0,
            Self::IsometricExplainer => 45.0,
        }
    }

    pub fn expects_video(&self) -> bool {
        matches!(
            self,
            Self::LandingPage
                | Self::ProductMockup
                | Self::Education
                | Self::Clipping
                | Self::BusinessExplainer
                | Self::ManimExplainer
                | Self::WhiteboardAnimation
                | Self::KineticTypography
                | Self::AnimatedInfographic
                | Self::AlgorithmViz
                | Self::InvestorPitch
                | Self::YearInReview
                | Self::IsometricExplainer
        )
    }

    pub fn expects_image(&self) -> bool {
        matches!(self, Self::Thumbnails)
    }

    pub fn expects_audio(&self) -> bool {
        matches!(self, Self::VoiceAudio)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServiceInput {
    pub title: String,
    pub brief: String,
    pub source_url: Option<String>,
    pub style: String,
    pub duration_seconds: f64,
    pub delivery_id: Uuid,
    pub prospect_id: Option<Uuid>,
    pub session_uuid: Option<String>,
    pub user_id: Option<i32>,
    pub source_table: Option<String>,
    pub source_record_id: Option<Uuid>,
    pub idempotency_key: Option<String>,
    pub reference_images: Vec<String>,
    /// Scheduling lane (owner design Nov 16 2026): "interactive" = someone is
    /// waiting (paid customers, prospecting samples, admin tests — claimed by
    /// vs-worker-1); "background" = scheduled batch (education-posting network,
    /// future campaigns — claimed by vs-edu-worker). Default: interactive.
    #[serde(default)]
    pub lane: String,
    /// NIM profile override (owner directive Nov 13 2026): when "education",
    /// the run uses the dedicated NVIDIA_API_KEY_EDUCATION key instead of the
    /// shared NIM key — education-posting jobs must not consume the main
    /// key's 40 RPM. Serde default keeps every existing caller compatible.
    #[serde(default)]
    pub nim_profile: Option<String>,
}

impl ServiceInput {
    pub fn service_filename(&self) -> &str {
        "output"
    }
}

pub struct AgenticServicePipeline;

impl AgenticServicePipeline {
    /// Enqueue a service render. Returns immediately after persisting the
    /// workflow row — execution is owned by the durable pipeline_worker pool,
    /// which claims queued rows with a DB lease. Work therefore survives
    /// Fargate task replacement, OOM kills, and deploys.
    pub async fn start(
        state: Arc<AppState>,
        service_slug: impl Into<String>,
        mut input: ServiceInput,
    ) -> Result<Uuid, String> {
        // Raw slug (pre-normalization): the pipeline core is shared by all three
        // Zernio clipping services, but the ON/OFF switch is per slug — a single
        // normalized "clipping" gate could not tell youtube_clipping (OFF) from
        // twitch_clipping (ON). Every caller passes the slug it already gated on.
        let service_slug = service_slug.into();
        let service_type = ServiceType::from_normalized(&service_slug);
        // Service switch (owner directive Sep 2026): only enabled services may
        // enqueue renders. In-run calls (QA, embeddings, skills) inherit this
        // verdict — there is intentionally no second flag to misconfigure.
        if !crate::services::service_flags::service_enabled(&state.db_pool, &service_slug).await {
            return Err(format!(
                "Service '{service_slug}' is currently disabled (service_flags)."
            ));
        }
        // Channel-URL resolution (Sep 2026): direct deliveries carrying channel
        // URLs (kick.com/{slug}, twitch.tv/{channel}, YouTube channel/handle)
        // resolve to an actual VOD/video URL before enqueue — the same step
        // campaign posts get. Without it the agent receives a channel page it
        // cannot clip from and misroutes (E2E-F). Fail-open: on any error the
        // raw URL is kept and the pipeline tries it as before. Scoped to
        // Clipping (the only service whose sources are channels); R2/presigned
        // artifacts are never touched.
        //
        // Already-direct media URLs (VOD/clip/watch/m3u8 links, incl. explicit
        // source_url overrides from sample packs) must NOT be re-resolved:
        // resolve_latest_video_url is channel-oriented and clobbers them back
        // to the latest full VOD (Oct 11: a 60s twitch clip became an 8GB VOD).
        fn is_direct_media_url(url: &str) -> bool {
            let u = url.to_ascii_lowercase();
            u.contains("/videos/")
                || u.contains("/clip/")
                || u.contains("/clips/")
                || u.contains("watch?v=")
                || u.contains("youtu.be/")
                || u.contains("/shorts/")
                || u.contains(".m3u8")
        }
        if service_type == ServiceType::Clipping {
            if let Some(url) = input.source_url.clone() {
                if !url.contains("r2.cloudflarestorage") && !is_direct_media_url(&url) {
                    match crate::services::campaign_engine::resolve_latest_video_url(&state, &url)
                        .await
                    {
                        Ok(resolved) => {
                            if resolved != url {
                                tracing::info!("Resolved clipping source {} -> {}", url, resolved);
                                input.source_url = Some(resolved);
                            }
                        }
                        Err(e) => tracing::warn!(
                            "Source resolve failed for {}: {e} (keeping raw URL)",
                            url
                        ),
                    }
                }
            }
        }
        // Full input snapshot so a worker on ANY Fargate task can reconstruct
        // and execute this job from the DB alone.
        let input_snapshot = serde_json::to_value(&input)
            .map_err(|e| format!("Failed to serialize ServiceInput: {e}"))?;

        let runtime = WorkflowRuntime::new(state.db_pool.clone());
        let workflow_id = runtime
            .create_or_reuse_workflow(NewWorkflow {
                workflow_type: format!("agentic_{}", service_type.as_str()),
                idempotency_key: input.idempotency_key.clone(),
                status: WorkflowStatus::Queued,
                session_uuid: input.session_uuid.clone(),
                user_id: input.user_id,
                source_table: input.source_table.clone(),
                source_record_id: input.source_record_id,
                request_summary: format!("{} ({})", input.title, service_type.as_str()),
                current_step: Some("queued".to_string()),
                metadata: json!({
                    "service_type": service_type.as_str(),
                    "service_slug": service_slug,
                    "delivery_id": input.delivery_id,
                    "source_url": input.source_url,
                    "style": input.style,
                    "duration": input.duration_seconds,
                    "input": input_snapshot,
                }),
                lane: if input.lane == "background" {
                    "background".to_string()
                } else {
                    "interactive".to_string()
                },
                artifact_requirements: json!({
                    "expects_video": service_type.expects_video(),
                    "expects_image": service_type.expects_image(),
                    "expects_audio": service_type.expects_audio(),
                }),
            })
            .await?;

        // Link the workflow to the source delivery so admin UI / campaign
        // watchdog can correlate render state.
        let _ = sqlx::query("UPDATE deliveries SET workflow_id = $1 WHERE id = $2")
            .bind(workflow_id)
            .bind(input.delivery_id)
            .execute(&state.db_pool)
            .await;

        // Queue priority band (owner directive Sep 2 2026 — business order):
        //   50  = campaign-sourced renders (Kick auto-clipper campaigns FIRST,
        //         then all 13 managed campaign services)
        //   100 = other deliveries (admin, app services)
        //   150 = NON-campaign clipping renders = YouTube auto-clipping
        //         (content_machine whitelisted users) — explicitly
        //         deprioritized: it starved the Kaysan Kick campaign queue
        //         (4 zombie YouTube runs held both worker slots for hours)
        //   200 = bulk/backfillable (portfolio samples, test runs)
        let is_campaign_sourced: bool = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM campaign_posts WHERE delivery_id = $1)",
        )
        .bind(input.delivery_id)
        .fetch_one(&state.db_pool)
        .await
        .unwrap_or(false);
        let priority: i16 = if is_campaign_sourced {
            50
        } else {
            match input.source_table.as_deref() {
                Some("deliveries") if input.prospect_id.is_none() => {
                    if service_type == ServiceType::Clipping {
                        150
                    } else {
                        50
                    }
                }
                Some("service_portfolio_samples")
                | Some("app_workflows")
                | Some("gig_sample_videos") => 200,
                _ => 100,
            }
        };
        let _ = sqlx::query("UPDATE app_workflows SET priority = $1 WHERE id = $2")
            .bind(priority)
            .bind(workflow_id)
            .execute(&state.db_pool)
            .await;

        tracing::info!(
            workflow_id = %workflow_id,
            service = %service_type.as_str(),
            delivery = %input.delivery_id,
            "📥 agentic render enqueued (durable queue)"
        );

        Ok(workflow_id)
    }

    /// Execute a claimed workflow. Called ONLY by pipeline_worker after it
    /// atomically claimed the row and while its lease-renewal ticker runs.
    ///
    /// `claimed_by` is threaded for future ownership probes; terminal failure
    /// marking stays in the worker (conditional, zombie-safe).
    pub async fn execute_claimed(
        state: Arc<AppState>,
        job: &crate::services::workflow_runtime::ClaimedWorkflow,
        claimed_by: &str,
    ) -> Result<(), String> {
        let workflow_id = job.id;

        let service_type = job
            .workflow_type
            .strip_prefix("agentic_")
            .map(ServiceType::from_normalized)
            .unwrap_or_else(|| {
                tracing::warn!(
                    "workflow {}: unexpected type '{}', defaulting to landing_page",
                    workflow_id,
                    job.workflow_type
                );
                ServiceType::from_normalized("")
            });

        let input: ServiceInput = match job.metadata.get("input") {
            Some(v) => serde_json::from_value(v.clone()).map_err(|e| {
                format!("Failed to deserialize ServiceInput for {workflow_id}: {e}")
            })?,
            None => {
                return Err(format!(
                    "Workflow {} has no serialized input snapshot — cannot execute",
                    workflow_id
                ));
            }
        };

        Self::run(state, workflow_id, service_type, input, Some(claimed_by)).await
    }

    async fn run(
        state: Arc<AppState>,
        workflow_id: Uuid,
        service_type: ServiceType,
        input: ServiceInput,
        claimed_by: Option<&str>,
    ) -> Result<(), String> {
        let runtime = WorkflowRuntime::new(state.db_pool.clone());

        runtime
            .heartbeat(
                workflow_id,
                WorkflowStatus::Running,
                Some("agentic_workflow_started"),
                &format!("Agentic {} workflow started", service_type.as_str()),
                json!({}),
            )
            .await;

        let gemini_client = match state
            .video_gemini_client
            .as_ref()
            .or(state.gemini_client.as_ref())
        {
            Some(c) => Arc::new(c.clone()),
            None => return Err("No Gemini client available for agentic workflow".to_string()),
        };

        let ollama_client = state.ollama_client.clone().map(Arc::new);

        let output_dir = format!("outputs/agentic_{}", input.delivery_id);
        std::fs::create_dir_all(&output_dir)
            .map_err(|e| format!("Failed to create output dir: {e}"))?;

        // ── PLAN-THEN-EXECUTE (§36.9 rec #1) ──
        // One cheap pre-flight LLM call emits an explicit stage plan that is
        // injected into every attempt's context. Regular workflow classes
        // benefit from synthesize-once/execute-deterministically: the agent
        // stops improvising detours mid-render and operators get an inspectable
        // plan artifact (app_workflow_events / trace endpoint). Bounded cost:
        // exactly one extra fast-chain call per RUN (not per attempt).
        // Plan-then-execute for every workflow, including samples: the planner
        // reviews the brief and commits the agent to a service-specific tool
        // sequence, which is part of the sample quality. Keep the deterministic
        // gate + one retry + canned fallback for junk plans.
        let execution_plan = generate_execution_plan(&state, service_type, &input).await;
        let mut plan_source = "llm";
        let execution_plan: Result<String, String> = match execution_plan {
            Ok(plan) if plan_is_valid(&plan, service_type) => Ok(plan),
            Ok(invalid) => {
                tracing::warn!(workflow_id = %workflow_id, "planner output invalid — retrying once");
                let _ = invalid;
                let retry = generate_execution_plan(&state, service_type, &input).await;
                match retry {
                    Ok(plan) if plan_is_valid(&plan, service_type) => Ok(plan),
                    _ => {
                        plan_source = "canned_fallback";
                        Ok(canned_plan(service_type, input.delivery_id))
                    }
                }
            }
            Err(e) => {
                tracing::warn!(workflow_id = %workflow_id, "execution plan generation failed — using canned plan: {e}");
                plan_source = "canned_fallback";
                Ok(canned_plan(service_type, input.delivery_id))
            }
        };
        let mut agent_prompt = Self::build_agent_prompt(service_type, &input, &output_dir);

        // Progressive-disclosure skill catalogue + lessons from past renders.
        // The model can call load_skill(id) for any of these; the full bodies
        // are NOT injected here, keeping context small.
        let skill_catalog = crate::services::skill_registry::catalog_text(
            &state.db_pool,
            Some(service_type.as_str()),
            input.user_id,
        )
        .await;
        if !skill_catalog.is_empty() {
            agent_prompt = format!("{skill_catalog}\n\n{agent_prompt}");
        }
        if let Ok(learned) = crate::services::skill_registry::search_learned_skills(
            &state.db_pool,
            state.qdrant_client.as_ref(),
            Some(service_type.as_str()),
            input.user_id,
            &input.brief,
            5,
        )
        .await
        {
            if !learned.is_empty() {
                let mut block = String::from("## LESSONS LEARNED FROM PAST RENDERS\nApply these unless the brief explicitly overrides them:\n");
                for skill in learned {
                    block.push_str(&format!(
                        "- **{}** (id {}): {}\n",
                        skill.name,
                        skill.id,
                        skill.description.unwrap_or_default()
                    ));
                }
                agent_prompt = format!("{block}\n{agent_prompt}");
            }
        }

        match &execution_plan {
            Ok(plan) if !plan.trim().is_empty() => {
                let _ = runtime
                    .append_event(
                        workflow_id,
                        "execution_plan",
                        None,
                        "Execution plan generated",
                        json!({ "plan": plan, "source": plan_source }),
                    )
                    .await;
                tracing::info!(workflow_id = %workflow_id, "🗺️ execution plan generated");
                agent_prompt = format!(
                    "## YOUR PRE-COMMITTED EXECUTION PLAN\n\
                     A planner reviewed this brief and produced the following step plan.\n\
                     Follow it sequentially. If a step fails, fix it and continue — do NOT\n\
                     skip steps or invent replacements. Mark progress as you go.\n\n{plan}\n\n\
                     ──────────── FULL PIPELINE INSTRUCTIONS ────────────\n\n{agent_prompt}"
                );
            }
            Ok(_) => {
                tracing::warn!(workflow_id = %workflow_id, "execution plan empty — continuing without")
            }
            Err(e) => {
                tracing::warn!(workflow_id = %workflow_id, "execution plan generation failed (non-fatal): {e}")
            }
        }

        let mut current_prompt = agent_prompt.clone();
        let mut best_output_path: Option<String> = None;
        let mut best_score: i32 = -1;
        let mut best_feedback = String::new();
        let mut retries_used: i32 = 0;
        // Last-attempt evidence for the terminal error (Oct 2026 — "No usable
        // output" used to carry zero diagnosability; now it names the cause).
        let mut last_attempt_tail = String::new();

        for attempt in 0..AGENT_MAX_RETRIES {
            // Cooperative cancellation probe — checked between every attempt
            // so a cancelled workflow stops burning GPU immediately.
            if runtime
                .is_cancel_requested(workflow_id)
                .await
                .unwrap_or(false)
            {
                return Err("WORKFLOW_CANCELLED: cancellation requested".to_string());
            }

            let session_id = format!(
                "{}-{}-try{}",
                service_type.as_str(),
                input.delivery_id,
                attempt
            );

            runtime
                .heartbeat(
                    workflow_id,
                    WorkflowStatus::Running,
                    Some("agentic_attempt"),
                    &format!("Attempt {} of {}", attempt + 1, AGENT_MAX_RETRIES),
                    json!({ "attempt": attempt + 1 }),
                )
                .await;

            // Notes sent while the workflow was between attempts are durable.
            // Pull them before the attempt starts and mark them consumed so a
            // restart does not apply the same note twice.
            let pending_notes = drain_pending_feedback(&state.db_pool, workflow_id).await;
            if !pending_notes.is_empty() {
                let notes = pending_notes.join("\n- ");
                current_prompt.push_str(&format!(
                    "\n\n## CUSTOMER NOTES (apply these to the next cut)\n- {notes}\n\
                     These notes came from the customer while the production was running. \
                     Address them in this attempt. Do not discard the existing good work; \
                     change only the parts the note targets."
                ));
            }

            // NIM profile override (owner directive Nov 13 2026): education-post
            // runs use the dedicated NVIDIA_API_KEY_EDUCATION key so the shared
            // NIM key keeps its full 40 RPM budget. Falls back to the main
            // client when the profile is unset or the env key is missing.
            let nim_for_run: Option<Arc<crate::nvidia_nim_client::NvidiaNimClient>> = match input
                .nim_profile
                .as_deref()
            {
                Some("education") => match std::env::var("NVIDIA_API_KEY_EDUCATION") {
                    Ok(k) if !k.trim().is_empty() => {
                        Some(Arc::new(crate::nvidia_nim_client::NvidiaNimClient::new(k)))
                    }
                    _ => {
                        tracing::warn!(
                            workflow_id = %workflow_id,
                            "nim_profile=education but NVIDIA_API_KEY_EDUCATION unset — using main NIM key"
                        );
                        state.nvidia_nim_client.clone().map(Arc::new)
                    }
                },
                _ => state.nvidia_nim_client.clone().map(Arc::new),
            };

            let agent = crate::agent::stateful_agent::StatefulGeminiAgent::new_with_nvidia(
                gemini_client.clone(),
                state.bedrock_client.clone(),
                nim_for_run,
                ollama_client.clone(),
            )
            .with_tool_scope(Some(service_type.as_str().to_string()));

            // ── PROGRESS BRIDGE ──
            // Connect agent's progress_tx to the workflow_events table so callers
            // can poll GET /api/workflows/{workflow_id}/events for live progress.
            let (progress_tx, mut progress_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
            let pool = state.db_pool.clone();
            let wf_id = workflow_id;
            let progress_task = tokio::spawn(async move {
                while let Some(msg) = progress_rx.recv().await {
                    // `message` is the customer-safe label; the raw line stays
                    // in `details` for operator traces only. The public
                    // campaign-activity endpoint never returns `details`.
                    let safe = crate::services::activity::public_progress_label(&msg);
                    let _ = sqlx::query(
                        r#"INSERT INTO app_workflow_events
                           (workflow_id, event_type, node_name, message, details)
                           VALUES ($1, 'agent_progress', NULL, $2, $3)"#,
                    )
                    .bind(wf_id)
                    .bind(&safe)
                    .bind(serde_json::json!({ "raw": msg }))
                    .execute(&pool)
                    .await;
                }
            });

            // ── RE-EDITING CHANNEL (Redis pub/sub) ──
            // Subscribe to a Redis feedback channel so
            // POST /api/workflows/{workflow_id}/feedback can send messages to the
            // running agent (re-editing / add-on requests) across Fargate instances.
            // Customer notes are addressed by workflow id (the campaign UI only
            // knows the workflow). The chat path uses a session id, so the
            // feedback endpoint publishes to both channels.
            let feedback_rx = if let Some(ref bus) = state.pubsub_bus {
                match bus.subscribe(&format!("feedback:{}", workflow_id)).await {
                    Ok(rx) => Some(rx),
                    Err(e) => {
                        tracing::warn!("Failed to subscribe to feedback channel: {}", e);
                        let (_tx, rx) = tokio::sync::mpsc::unbounded_channel::<String>();
                        Some(rx)
                    }
                }
            } else {
                let (_tx, rx) = tokio::sync::mpsc::unbounded_channel::<String>();
                Some(rx)
            };

            let agent_result = agent
                .chat(
                    &current_prompt,
                    &session_id,
                    String::new(),
                    state.clone(),
                    state.job_manager.clone(),
                    Some(progress_tx),
                    Some(workflow_id),
                    feedback_rx,
                    input.user_id,
                )
                .await;
            // Dropping progress_tx closes the channel, stopping progress_task

            // Deterministic finalization: the agent's claimed final answer is
            // NOT trusted. Use the newest VALID video this run actually
            // produced. Only when none exists do we fall back to the old
            // text/registry locator.
            let produced =
                match deterministic_video_output(&output_dir, workflow_id, &state.db_pool).await {
                    Some(loc) => Some(loc),
                    None => match locate_output_from_result(&agent_result, &output_dir) {
                        Some(loc) => Some(loc),
                        None => {
                            let wanted_kind = if service_type == ServiceType::Thumbnails {
                                "image"
                            } else {
                                "video"
                            };
                            let recovered: Option<String> = sqlx::query_scalar(
                                "SELECT public_url FROM generated_artifacts \
                              WHERE workflow_id = $1 AND kind = $2 AND public_url IS NOT NULL \
                                AND COALESCE(bytes, 0) >= 50000 \
                              ORDER BY created_at DESC LIMIT 1",
                            )
                            .bind(workflow_id)
                            .bind(wanted_kind)
                            .fetch_optional(&state.db_pool)
                            .await
                            .ok()
                            .flatten();
                            recovered.map(|canonical| LocatedOutput {
                                canonical,
                                review_path: None,
                            })
                        }
                    },
                };
            retries_used = attempt as i32;
            // Evidence capture for terminal diagnosability.
            last_attempt_tail = match &agent_result {
                Err(e) => format!("AGENT_ERROR: {}", e.chars().take(400).collect::<String>()),
                Ok(text) => {
                    let tail: String = text
                        .chars()
                        .rev()
                        .take(400)
                        .collect::<String>()
                        .chars()
                        .rev()
                        .collect();
                    format!("AGENT_OK_TAIL: {}", tail)
                }
            };

            // Capture all clip URLs from the agent response for gallery view.
            // The generate_clip_compilation tool emits "Cloud URL:" lines.
            // Store as extra_args.clip_urls so the delivery page can show each clip.
            if service_type == ServiceType::Clipping {
                if let Ok(text) = &agent_result {
                    let clip_urls: Vec<String> = text
                        .lines()
                        .filter_map(|line| {
                            let t = line.trim();
                            t.strip_prefix("📤 Cloud URL: ")
                                .or_else(|| t.strip_prefix("Cloud URL: "))
                                .map(|u| u.trim().to_string())
                        })
                        .collect();
                    if !clip_urls.is_empty() {
                        let clip_meta = serde_json::json!({"clip_urls": clip_urls});
                        let _ = sqlx::query(
                            "UPDATE deliveries SET \
                             extra_args = COALESCE(extra_args, '{}'::jsonb) || $1::jsonb \
                             WHERE id = $2",
                        )
                        .bind(&clip_meta.to_string())
                        .bind(input.delivery_id)
                        .execute(&state.db_pool)
                        .await
                        .map_err(|e| {
                            tracing::warn!(
                                "Failed to store clip URLs for delivery {}: {e}",
                                input.delivery_id
                            )
                        });
                    }
                }
            }

            let template_name = match service_type {
                ServiceType::Thumbnails => "agentic_thumbnail",
                _ => "agentic_service_video",
            };

            let review = if let Some(ref loc) = produced {
                // Use local path for review if available; otherwise skip review
                let review_target = loc.review_path.as_deref().unwrap_or(&loc.canonical);
                review_render(
                    &state,
                    review_target,
                    &input.brief,
                    template_name,
                    Some(input.delivery_id),
                )
                .await
            } else {
                ReviewResult {
                    pass: false,
                    score: 0,
                    feedback: "Agent did not produce expected output".to_string(),
                    retry_hint: Some(
                        "Produce the output file in the specified output directory".to_string(),
                    ),
                    failing_section: None,
                }
            };

            // A reviewer-unavailable result (pass=true, score=0) means the
            // artifact cleared the deterministic gate but no model could review
            // it. Ship this attempt rather than an older known-failing one, and
            // do not treat 0 as a real verdict.
            let reviewer_outage = crate::render_review::reviewer_unavailable(&review);
            if reviewer_outage || review.score > best_score {
                best_score = review.score;
                best_output_path = produced.as_ref().map(|loc| loc.canonical.clone());
                best_feedback = review.feedback.clone();
            }

            if review.pass {
                let event = if reviewer_outage {
                    "agentic_review_unavailable"
                } else {
                    "agentic_review_passed"
                };
                runtime
                    .heartbeat(
                        workflow_id,
                        WorkflowStatus::Running,
                        Some(event),
                        &format!(
                            "Review {} on attempt {} (score {})",
                            if reviewer_outage { "unavailable" } else { "passed" },
                            attempt + 1,
                            review.score
                        ),
                        json!({ "score": review.score, "attempt": attempt + 1, "reviewer_unavailable": reviewer_outage }),
                    )
                    .await;
                break;
            }

            if attempt + 1 < AGENT_MAX_RETRIES {
                let mut hint = review
                    .retry_hint
                    .clone()
                    .unwrap_or_else(|| review.feedback.clone());
                // Section-scoped repair: if the reviewer identified a specific
                // failing section, narrow the retry hint to that part only.
                if let Some(section) = &review.failing_section {
                    hint = format!(
                        "SECTION-SCOPED REPAIR — only fix the '{}' section; keep all other sections unchanged. {}",
                        section, hint
                    );
                }

                // ── TARGETED REPAIR (§36.9 rec: repair beats regenerate) ──
                // One fast call decides whether the QA failure can be fixed by
                // redoing ONLY the flagged aspect while reusing surviving
                // artifacts, instead of burning GPU on a full rebuild.
                let artifacts = list_local_artifacts(&output_dir);
                let repair = plan_repair_scope(&state, &review.feedback, &artifacts).await;
                current_prompt = match repair {
                    RepairScope::Partial { instructions } => {
                        tracing::info!(
                            workflow_id = %workflow_id,
                            "🔧 targeted repair on attempt {} (artifacts: {})",
                            attempt + 2,
                            artifacts.len()
                        );
                        format!(
                            "PARTIAL REPAIR REQUIRED — DO NOT REBUILD FROM SCRATCH.\n\
                             Previous attempt produced artifacts that are STILL VALID:\n{artifacts}\n\n\
                             QA review (score {score}/10) flagged ONE issue:\nFeedback: {feedback}\n\n\
                             YOUR REPAIR SCOPE — do exactly this and nothing more:\n{instructions}\n\n\
                             Reuse the existing artifacts wherever possible; re-render only the\n\
                             failing segment/aspect, then merge with the survivors and produce the\n\
                             final output again. Then run the full pipeline reference below:\n\n{agent_prompt}",
                            artifacts = artifacts.join("\n"),
                            score = review.score,
                            feedback = review.feedback,
                            instructions = instructions,
                            agent_prompt = agent_prompt,
                        )
                    }
                    RepairScope::Full => format!(
                        "PREVIOUS ATTEMPT FAILED QA REVIEW (score {}/10).\n\
                         Feedback: {}\n\
                         Retry hint: {}\n\n\
                         Apply the feedback above, then run the full pipeline below:\n\n{}",
                        review.score, review.feedback, hint, agent_prompt,
                    ),
                };
            }
        }

        let Some(output_path) = best_output_path else {
            return Err(format!(
                "No usable output from {} attempts for delivery {}. Last attempt: {}",
                retries_used + 1,
                input.delivery_id,
                if last_attempt_tail.is_empty() {
                    "(no agent response recorded)".to_string()
                } else {
                    last_attempt_tail.clone()
                },
            ));
        };

        Self::publish_output(
            &state,
            &input,
            &output_path,
            best_score,
            &best_feedback,
            retries_used + 1,
        )
        .await?;

        // Clean up local files — all media lives in R2 now
        let _ = std::fs::remove_dir_all(&output_dir);
        // /tmp/vs_dl is SHARED by every worker in this process. Deleting the
        // whole directory after one run broke other concurrent workflows that
        // were mid-download (empty/partial renders). Only evict stale files.
        cleanup_stale_downloads(std::time::Duration::from_secs(6 * 3600));

        // Terminal completion — ownership-aware when running under the
        // durable queue: if our lease was lost (process replaced, supervisor
        // requeued, newer attempt claimed), discard rather than clobber.
        match claimed_by {
            Some(owner) => {
                let owned = runtime
                    .mark_completed_if_owned(
                        workflow_id,
                        owner,
                        Some("completed"),
                        &format!(
                            "Agentic {} workflow completed with score {}/10",
                            service_type.as_str(),
                            best_score
                        ),
                        json!({
                            "output_path": output_path,
                            "delivery_id": input.delivery_id,
                            "qa_score": best_score,
                            "retries_used": retries_used + 1,
                        }),
                    )
                    .await
                    .unwrap_or(false);
                if !owned {
                    return Err(
                        "WORKFLOW_LEASE_LOST: ownership lost before completion — discarding result"
                            .to_string(),
                    );
                }
            }
            None => {
                runtime
                    .mark_completed(
                        workflow_id,
                        Some("completed"),
                        &format!(
                            "Agentic {} workflow completed with score {}/10",
                            service_type.as_str(),
                            best_score
                        ),
                        json!({
                            "output_path": output_path,
                            "delivery_id": input.delivery_id,
                            "qa_score": best_score,
                            "retries_used": retries_used + 1,
                        }),
                    )
                    .await?;
            }
        }

        // Skill capture: extract a reusable pattern from this successful render
        // and store it (PG + Qdrant) so future renders of the same service type
        // benefit. Best-effort; failures are logged, not fatal.
        let skill_prompt = format!(
            "You analyzed a successful '{}' render with brief: '{}'.\n\n             Extract a reusable skill. Respond in JSON: {{\"name\": \"...\", \"description\": \"...\", \"trigger_conditions\": {{\"brief_contains\": \"...\"}}}}",
            service_type.as_str(),
            input.brief,
        );
        if let Ok(text) = crate::llm_utils::generate_text_fast(
            state.qwen_client.as_ref(),
            state.deepseek_client.as_ref(),
            state.gemini_client.as_ref(),
            &skill_prompt,
        )
        .await
        {
            let parsed: serde_json::Value =
                serde_json::from_str(&text).unwrap_or(serde_json::json!({}));
            let name = parsed["name"].as_str().unwrap_or("Workflow pattern");
            let description = parsed["description"]
                .as_str()
                .unwrap_or("Learned from successful render");
            let trigger_conditions = parsed
                .get("trigger_conditions")
                .cloned()
                .unwrap_or(serde_json::json!({}));
            let _ = crate::services::skills::store_skill(
                &state.db_pool,
                state.qdrant_client.as_ref(),
                state.gemini_client.as_ref(),
                input.user_id,
                Some(service_type.as_str()),
                None,
                name,
                description,
                trigger_conditions,
                serde_json::json!({"output_path": output_path, "qa_score": best_score}),
                "successful_workflow",
                None,
                "service",
            )
            .await;
        }

        Ok(())
    }

    async fn publish_output(
        state: &Arc<AppState>,
        input: &ServiceInput,
        output_path: &str,
        qa_score: i32,
        qa_feedback: &str,
        retries_used: i32,
    ) -> Result<(), String> {
        let output_key = format!(
            "agentic_output/{}/{}.mp4",
            input.delivery_id,
            input.service_filename()
        );
        let mut final_path = output_path.to_string();

        // If the agent already uploaded to cloud storage, pull it DOWN for the
        // validation backstops below — the agent's own upload path is exactly
        // where the silent-video leak happened (Monica run #2 published the
        // same silent file through this shortcut). After validation/repair the
        // canonical copy is re-uploaded under OUR key.
        let mut agent_uploaded = false;
        if final_path.starts_with("https://") {
            agent_uploaded = true;
            // Same-process fast path: the agent uploaded this artifact moments
            // ago from a local file that is still on disk. Reuse it instead of
            // downloading it back — B2 egress is our scarcest resource and the
            // account's download cap has been exhausted (Nov 2026).
            if let Some(local) = crate::cloud_storage::lookup_local_artifact(&final_path) {
                tracing::info!(
                    "publish_output: reusing local artifact {local} — skipping cloud download"
                );
                final_path = local;
            } else {
                let tmp = format!("/tmp/publish_{}.mp4", uuid::Uuid::new_v4());
                let dl = reqwest::get(&final_path).await.map_err(|e| {
                    format!("publish_output: cannot fetch agent-uploaded artifact: {e}")
                })?;
                // A storage-cap / auth denial returns a small XML body with 403.
                // Downloading it as ".mp4" made validation report a phantom
                // "NO video stream" (Nov 2026 B2 cap). Fail loudly and correctly.
                if !dl.status().is_success() {
                    let status = dl.status();
                    let snippet = dl
                        .text()
                        .await
                        .unwrap_or_default()
                        .chars()
                        .take(160)
                        .collect::<String>();
                    return Err(format!(
                        "publish_output: agent-uploaded artifact download blocked (HTTP {status}) — {final_path}: {snippet}"
                    ));
                }
                let bytes = dl.bytes().await.map_err(|e| {
                    format!("publish_output: cannot read agent-uploaded artifact: {e}")
                })?;
                tokio::fs::write(&tmp, &bytes)
                    .await
                    .map_err(|e| format!("publish_output: cannot stage agent artifact: {e}"))?;
                tracing::info!(
                    "publish_output: agent-uploaded artifact pulled down for validation ({} bytes)",
                    bytes.len()
                );
                final_path = tmp;
            }
        }

        // Always publish under OUR storage key (validation + repair happened above)
        let (upload_backend, public_url) = {
            let _ = agent_uploaded;
            let storage = state
                .r2_client
                .as_ref()
                .ok_or("Object storage not configured for publishing")?;

            // ── LAST-LINE BACKSTOP (§CRIT, Sep 2 2026) ──
            // Never upload a provably-empty/corrupt artifact. The 0-byte
            // incident published 4 empty MP4s to paying campaign slots.
            // Videos smaller than this are garbage by construction.
            let ext = final_path.rsplit('.').next().unwrap_or("").to_lowercase();
            if matches!(
                ext.as_str(),
                "mp4" | "mov" | "mkv" | "webm" | "avi" | "mp3" | "wav" | "m4a"
            ) {
                // ── VIDEO-STREAM BACKSTOP (Nov 18 2026) ──
                // 20 education renders were published as narration-only audio
                // files (ffprobe: codec=mp3, zero video stream) under .mp4
                // keys. The audio backstop below can't catch them (an audio
                // file trivially "has audio"). A final video deliverable MUST
                // have a video stream — refuse and let the workflow retry.
                // ffprobe MUST succeed — a None result means the file is corrupt
                // (e.g. moov atom not found, truncated upload). Treat as invalid.
                let meta = match crate::core::analyze_video(&final_path) {
                    Ok(m) => m,
                    Err(e) => {
                        let msg = format!(
                            "ARTIFACT_INVALID: ffprobe failed on {} — {} (file may be corrupt/truncated). Re-render and re-upload.",
                            final_path, e
                        );
                        tracing::error!("publish_output: {}", msg);
                        return Err(msg);
                    }
                };
                if !meta.has_video {
                    let msg = format!(
                        "ARTIFACT_INVALID: final deliverable has NO video stream ({} — duration {:.1}s, {} bytes). The visual render step did not run. Re-run the hyperframes render then add_audio before export_video.",
                        final_path, meta.duration_seconds,
                        tokio::fs::metadata(&final_path).await.map(|x| x.len()).unwrap_or(0)
                    );
                    tracing::error!("publish_output: {}", msg);
                    return Err(msg);
                }
                let min_bytes: u64 = std::env::var("ARTIFACT_MIN_BYTES")
                    .ok()
                    .and_then(|v| v.parse::<usize>().ok())
                    .map(|v| v as u64)
                    .unwrap_or(50_000);
                let size = tokio::fs::metadata(&final_path)
                    .await
                    .map(|m| m.len())
                    .map_err(|e| format!("ARTIFACT_INVALID: cannot stat {}: {e}", final_path))?;
                if size < min_bytes {
                    let msg = format!(
                        "ARTIFACT_INVALID: refusing to publish {}-byte video (minimum {}) — {}",
                        size, min_bytes, output_path
                    );
                    tracing::error!("publish_output: {}", msg);
                    return Err(msg);
                }

                // ── AUDIO BACKSTOP (Nov 10 2026) ──
                // Narration-bearing renders were published SILENT when a later
                // corrective ffmpeg pass (agent-chosen) dropped the audio track
                // (observed: Monica sample published without the 5 narration
                // segments it had generated). If the final video has no audio
                // stream, mux the newest narration audio sitting next to it;
                // if none exists, refuse to publish so the agent re-runs
                // generate_text_to_speech + add_audio before exporting.
                let has_audio = crate::core::analyze_video(&final_path)
                    .map(|m| m.has_audio)
                    .unwrap_or(false); // ffprobe failure = no audio (fail closed)
                if !has_audio {
                    let dir = std::path::Path::new(&final_path)
                        .parent()
                        .map(|p| p.to_path_buf())
                        .unwrap_or_else(|| std::path::PathBuf::from("."));
                    // The final render is often staged in /tmp, while narration
                    // lives in outputs/agentic_<delivery>/narration.mp3. Search
                    // both, then fall back to the narration artifact URL.
                    let delivery_output_dir =
                        std::path::PathBuf::from(format!("outputs/agentic_{}", input.delivery_id));
                    let mut candidates: Vec<std::path::PathBuf> = Vec::new();
                    if let Some(p) = newest_audio_in_dir(&dir) {
                        candidates.push(p);
                    }
                    if delivery_output_dir != dir {
                        if let Some(p) = newest_audio_in_dir(&delivery_output_dir) {
                            candidates.push(p);
                        }
                    }
                    let artifact_audio = if candidates.is_empty() {
                        fetch_narration_artifact(&state, input.delivery_id).await
                    } else {
                        None
                    };
                    let audio_file = candidates
                        .into_iter()
                        .next()
                        .map(|p| p.to_string_lossy().to_string())
                        .or(artifact_audio);
                    match audio_file {
                        Some(audio_file) => {
                            let stem = std::path::Path::new(&final_path)
                                .file_stem()
                                .and_then(|x| x.to_str())
                                .unwrap_or("output")
                                .to_string();
                            let repaired = format!("{}/{}_with_audio.mp4", dir.display(), stem);
                            tracing::warn!(
                                "publish_output: final video has NO audio — auto-muxing narration {} -> {}",
                                audio_file,
                                repaired
                            );
                            // Use final_path (the validated local file), NOT
                            // output_path (which may be a cloud URL).
                            crate::audio::add_audio(&final_path, &audio_file, &repaired)?;
                            let repaired_meta =
                                crate::core::analyze_video(&repaired).map_err(|e| {
                                    format!(
                                        "ARTIFACT_INVALID: auto-muxed file cannot be probed ({e})"
                                    )
                                })?;
                            if !repaired_meta.has_audio || !repaired_meta.has_video {
                                return Err(format!(
                                    "ARTIFACT_INVALID: auto-mux produced an invalid deliverable ({} — audio={}, video={})",
                                    repaired, repaired_meta.has_audio, repaired_meta.has_video
                                ));
                            }
                            final_path = repaired;
                        }
                        None => {
                            let msg = format!(
                                "ARTIFACT_INVALID: final video has NO audio stream and no narration audio file was found next to {} or in {} (nor a narration artifact). Re-run generate_narration then add_audio before export_video.",
                                final_path,
                                delivery_output_dir.display()
                            );
                            tracing::error!("publish_output: {}", msg);
                            return Err(msg);
                        }
                    }
                }
            }

            // Hard blocker: a video with a valid stream but literally no
            // changing pixels (one flat colour) is NOT a deliverable. The
            // dead-frame QA gate is soft-degrading, so enforce at publish too.
            if let Some(msg) = flat_video_reject(&final_path) {
                tracing::error!("publish_output: {}", msg);
                return Err(msg);
            }

            let (backend, url) = storage
                .upload_file_tracked(&final_path, &output_key)
                .await
                .map_err(|e| format!("Object storage upload failed: {e}"))?;
            // Register the canonical artifact for same-process readers (QA,
            // education YouTube upload) so they read the local file instead of
            // re-downloading the published object from B2.
            crate::cloud_storage::register_local_artifact(&output_key, &final_path);
            tracing::info!(
                backend = backend.as_str(),
                key = %output_key,
                "publish_output: artifact stored"
            );
            (Some(backend), url)
        };

        let qa_note: Option<String> = if qa_score < 6 {
            Some(format!(
                "QA final score {} after {} retries: {}",
                qa_score, retries_used, qa_feedback
            ))
        } else {
            None
        };

        if input.source_table.as_deref() == Some("deliveries") {
            let update_result = if let Some(backend) = upload_backend {
                sqlx::query(
                    "UPDATE deliveries SET status = 'completed', output_r2_url = $1, \
                     output_filename = $2, final_qa_score = $3, storage_backend = $4, \
                     completed_at = NOW() WHERE id = $5",
                )
                .bind(&public_url)
                .bind(&output_key)
                .bind(qa_score)
                .bind(backend.as_str())
                .bind(input.delivery_id)
                .execute(&state.db_pool)
                .await
            } else {
                sqlx::query(
                    "UPDATE deliveries SET status = 'completed', output_r2_url = $1, \
                     output_filename = $2, final_qa_score = $3, completed_at = NOW() \
                     WHERE id = $4",
                )
                .bind(&public_url)
                .bind(&output_key)
                .bind(qa_score)
                .bind(input.delivery_id)
                .execute(&state.db_pool)
                .await
            };
            if let Err(e) = update_result {
                tracing::warn!(
                    "publish_output: failed to update delivery {}: {e}",
                    input.delivery_id
                );
            }

            crate::handlers::social_publish::try_publish_delivery_to_zernio(
                input.delivery_id,
                state,
            )
            .await;

            if let Some(prospect_id) = input.prospect_id {
                let _ = sqlx::query(
                    "UPDATE prospects SET sample_delivery_id = $1, updated_at = NOW() WHERE id = $2",
                )
                .bind(input.delivery_id)
                .bind(prospect_id)
                .execute(&state.db_pool)
                .await;
            }
        } else if let Some(workflow_id) = input.source_record_id {
            let bytes = tokio::fs::read(output_path).await.unwrap_or_default();
            let _ = crate::services::GeneratedArtifactService::register_local_artifact(
                &state.db_pool,
                input.session_uuid.as_deref(),
                Some(workflow_id),
                "agentic_service_video",
                output_path,
                Some("video/mp4"),
                Some(bytes.len() as i64),
                "app_workflows",
                &workflow_id.to_string(),
            )
            .await;
        }

        Ok(())
    }

    fn landing_page_prompt(input: &ServiceInput) -> String {
        let url = input.source_url.as_deref().unwrap_or("");
        let duration_seconds = input.duration_seconds;
        // Duration-aware scene budget (owner directive Nov 12 2026): longer
        // videos need proportionally more scenes, not 4-6 fixed.
        let scene_count = ((duration_seconds / 22.0).ceil() as i32).clamp(4, 12);
        format!(
            r#"## SERVICE: Business Landing Page Video
GOAL: Create a polished landing page video for the business at {url} (target ~{duration_seconds}s — can be longer if the content requires it).

Source: {url}
Title: {title}
Brief: {brief}
Style: {style}

## ⚠️ CRITICAL: DO NOT USE generate_long_form_video or auto_generate_video
These tools delegate to another agent — they will NOT produce the correct output for this Managed Campaign service, and in production they hung for 12+ hours. You MUST call the rendering tools directly yourself.

## STEP 0: UNDERSTAND THE PROSPECT — FACTUALITY CONTRACT
Before making anything, call `extract_site_profile(url="{url}")` FIRST. It returns a compact SiteProfile with the prospect's name, tagline, description, category, audience, features, pricing, own CTA, social proof, contact channels, source URLs, and warnings.

Use ONLY facts explicitly present in that profile:
- The video is FOR the prospect. The subject is THEIR product, not ours.
- Never mention VideoSync, our video service, our plans, our pricing, "starter offer", "AI-generated video", "buyer-facing sample", or any capability the prospect does not have.
- If the profile does not contain a fact, omit it. Do not guess, invent, or fill gaps with our service.
- End with the prospect's own CTA text/URL from the profile.

If `extract_site_profile` fails, call `browserbase_crawl_website(url="{url}")` as a fallback and treat that content as the only fact source. Do not substitute our offer when either source is thin.

Then use:
- `hyperframes_capture(url="{url}")` for real screenshots and brand fonts/palette (STEP 0.5-0.7 below).
- The profile's features/pricing/CTA to plan the story and narration.

## STEP 0.5: CAPTURE THE REAL PRODUCT VISUALS (MANDATORY)
Call `hyperframes_capture(url="{url}")`. This returns real screenshots of the site and uploads them to the cloud. The render gate REQUIRES at least one of those exact cloud URLs inside an `<img>`, `<video>`, or CSS `background`/`background-image: url(...)`. Stock photos, Pexels images, data URIs, and text/particle-only compositions are rejected before render. Keep the capture URL list; you will paste one into the composition.

## STEP 0.6: USE THE CAPTURED BRAND FONTS (MANDATORY)
The capture response includes a `Site fonts` list from the real page. Use one of those exact families for headlines/body (`font-family: "<family>", ...`), and declare `@font-face` when the capture returns a font URL. Do not substitute Inter/system fonts unless the site itself uses them — the render gate rejects a landing-page composition that ignores every captured family.

## STEP 0.7: USE THE CAPTURED BRAND PALETTE (MANDATORY)
The capture response includes a `Brand palette` list and brand CSS variables from the real page. Use at least one of those exact hex colors for the background or accent, and keep the rest of the palette coherent with it. Do not substitute a generic theme — the render gate rejects a landing-page composition that ignores every captured color.

Do NOT use `hyperframes_catalog` or `hyperframes_add_block` for this service — write the composition HTML directly from the timeline and the captured visuals.

## MANDATORY TOOL SEQUENCE (NARRATION-FIRST — DO NOT SKIP OR REORDER)
1. generate_video_script(topic, duration, style, tone) — plan {scene_count} scenes (20-25s each), one narration line per scene (1-3 sentences). Pass a topic that starts with "Factual landing-page video for <prospect name>" and includes only the SiteProfile facts. Target 70-85% speech coverage. Each scene names 2-3 HyperFrames features from: VFX shaders, Slug typography, d3 charts, GSAP, Lottie, audio-reactive motion, masks, CSS parallax. At least 3 distinct features across the video.
2. generate_narration(lines=[...], voice="Emma", output_file="{output_dir}/narration.mp3", gap_seconds=0.35) — synthesize audio + get SCENE_TIMELINE_JSON. Call ONCE. If it errors, fix args and retry once. Do NOT fall back to per-line TTS. SELF-CHECK: speech coverage ≥ 0.6 (target 0.70-0.85). If lower, rewrite lines denser and re-run.
3. Render ONE hyperframes_render(html, resolution="landscape") from the timeline:
   - **Format: 1920x1080 landscape.** This is a website/product promo, not a vertical short. Do not use portrait/9:16.
   - Use a real capture URL from STEP 0.5 in an `<img>` or CSS background. If the gate says "no site capture is on record", call hyperframes_capture first.
   - ONE root: the element carrying `data-composition-id` MUST also carry `data-width`, `data-height`, and `data-duration` = total audio duration. Scenes are direct children of that root. NEVER put `data-composition-id` on a scene — the renderer then treats that scene as the whole composition and truncates the video.
   - Text elements must NOT carry `class="clip"` (that class is `position:absolute;inset:0`, which stacks the headline and body on top of each other and clips them). Put headline + body inside one centered `.content-layer`, max-width 85vw, on a subtle palette-tinted glass card over the capture.
   - Root data-duration = total audio duration. Scenes tile end-to-end, no gaps/overlaps.
   - Never cut mid-sentence. Last element enters by 50% of scene. No fade-to-black mid-sentence.
   - Text: 8-10% margins, max-width headlines, clamp() fonts, overflow-wrap:anywhere. Headlines 6-8 words max.
   - Use 3+ distinct HyperFrames features (VFX shaders, Slug typography, d3 charts, GSAP, Lottie, audio-reactive, masks, parallax). Pick based on brief.
   - NEVER call manim or blender — they are disabled. Report error if hyperframes fails.
4. Mux: add_audio(input_file=<render.mp4>, audio_file="{output_dir}/narration.mp3", output_file="{output_dir}/output.mp4"). Do NOT call add_voiceover_to_video.
5. POST-PRODUCTION (optional): trim/merge keeping timing; captions via transcribe_audio_url (never placeholders). No music masking narration.
6. review_video(video_path, original_request=<brief>) — fix issues, re-render affected scenes only.
7. submit_final_answer(summary, output_files=[path]) — only after review passes

## TOOL FALLBACK CHAIN (if a rendering tool fails or is unavailable)
- hyperframes_render (PRIMARY and ONLY renderer on this deployment) — CPU-rendered, always available. Use it for EVERY scene: motion graphics, VFX, kinetic typography, d3 charts, 3D-looking depth via CSS perspective/parallax, equations via HTML/CSS + d3, diagrams, code animations, data charts, LaTeX-style formulas. There is NO Blender or Manim backend on this deployment — never call manim_execute_script, blender_generate_scene_type, or blender_execute_bpy_script; they will fail with connection refused.
- If hyperframes_render fails, report the specific error and do NOT substitute a generated video or retry with unrelated tools.

OUTPUT to: {output_dir}/
Save your final video with .mp4 extension"#,
            url = url,
            title = input.title,
            brief = input.brief,
            style = input.style,
            duration_seconds = input.duration_seconds as i32,
            output_dir = format!("outputs/agentic_{}", input.delivery_id),
        )
    }

    fn product_mockup_prompt(input: &ServiceInput) -> String {
        let url = input.source_url.as_deref().unwrap_or("");
        format!(
            r#"## SERVICE: Product Mockup Video
GOAL: Create an animated product/UI mockup video (target ~{duration_seconds}s — can be longer if the content requires it).

Source: {url}
Title: {title}
Brief: {brief}
Style: {style}

## ⚠️ CRITICAL: DO NOT USE generate_long_form_video
The tool `generate_long_form_video` delegates to another agent and will NOT produce the correct output. Call the rendering tools directly.

## STEP 0: UNDERSTAND THE WEBSITE (if source URL is provided)
If a source URL is provided, use it as reference context for the product's look and features (crawling is OPTIONAL for this service — only LandingPage requires it). If you do crawl, get the `feature_tag` and `pages`, then call `vectorize_crawled_content(feature_tag="<tag>", pages=<array>)` to store in Qdrant, and use `search_crawled_content(query="design and features", feature_tag="<tag>")` to get specific product details. Use the extracted content to understand the product's features, design, and brand style.

## MANDATORY TOOL SEQUENCE
1. generate_video_script(topic, duration, style, tone) — split into scenes ~20-25s each, one short narration line per scene. NARRATION DENSITY: target 70-85% speech coverage (hard floor 60%) — for a scene of T seconds its narration must run ~T*0.6s of speech. Then SELF-CHECK from SCENE_TIMELINE_JSON: (sum of speech / duration) >= 0.6 — if lower, rewrite the lines denser and re-run generate_narration BEFORE rendering.
2. generate_narration(lines=[<one line per scene>], voice="Emma", output_file="{output_dir}/narration.mp3", gap_seconds=0.35) — AUDIO-FIRST: this call returns the exact SCENE_TIMELINE_JSON that is the clock for the whole video. Call it ONCE with all scene lines; if it errors, fix the arguments and retry once. NEVER use add_voiceover_to_video or generate_text_to_speech for this service.
3. Render each scene to EXACTLY its timeline duration: hyperframes_render(composition=(duration, palette.bg, global_css, timeline_js, scenes=[(start, duration, html, css, media)]), resolution=...) — PRIMARY (FULL HyperFrames feature access: UI mockups, device frames, screen flows; Blender is DISABLED — never call blender_*). call polyfork_search_assets for real 3D set pieces (buildings, vehicles, products, characters — import createAsset() or the GLB via three.js inside the composition; wait for load before the timeline starts)
4. merge_videos the scene clips in narration order, then add_audio(input_file="{output_dir}/merged.mp4", audio_file="{output_dir}/narration.mp3", output_file="{output_dir}/output.mp4").
5. review_video(video_path="{output_dir}/output.mp4", original_request="product_mockup video", expected_features=["audible narration","scene changes stay in sync with narration","no cropped or overflowing text","every scene implements the HyperFrames features named in its plan"]) — this runs the timestamped AV-sync QA; fix ONLY the flagged timestamps if it fails.
6. submit_final_answer(summary="product_mockup video", output_files=["{output_dir}/output.mp4"])

OUTPUT to: {output_dir}/
Save final video as .mp4"#,
            url = url,
            title = input.title,
            brief = input.brief,
            style = input.style,
            duration_seconds = input.duration_seconds as i32,
            output_dir = format!("outputs/agentic_{}", input.delivery_id),
        )
    }

    fn thumbnail_prompt(input: &ServiceInput) -> String {
        format!(
            r#"## SERVICE: Thumbnail & Hero Visual
GOAL: Create a click-optimized thumbnail image.

Title: {title}
Brief: {brief}
Style: {style}

## ⚠️ CRITICAL: DO NOT USE generate_long_form_video
This is a STATIC IMAGE task — do NOT call any video generation tools.

## MANDATORY TOOL SEQUENCE
1. Create the image using create_thumbnail_hd(prompt, ...) or generate_image(prompt, ...) — whichever you think produces the best click-through result
2. review_video or view_image — verify quality
3. If it's not right, regenerate with improved prompt
4. submit_final_answer with the image path

OUTPUT to: {output_dir}/
Save as .png or .jpg"#,
            title = input.title,
            brief = input.brief,
            style = input.style,
            output_dir = format!("outputs/agentic_{}", input.delivery_id),
        )
    }

    fn education_prompt(input: &ServiceInput) -> String {
        let out = format!("outputs/agentic_{}", input.delivery_id);
        // Duration-aware scene budget (owner directive Nov 12 2026).
        let scene_count = ((input.duration_seconds / 22.0).ceil() as i32).clamp(4, 12);
        format!(
            r#"## SERVICE: Education Explainer Video
GOAL: Create a narrated educational video (target ~{duration_seconds}s — can be longer if the content requires it).

Topic: {brief}
Title: {title}
Style: {style}

## ⚠️ CRITICAL: DO NOT USE generate_long_form_video
That tool delegates to another agent and will NOT produce the correct educational video. Render directly.

## STEP 0: RESEARCH THE TOPIC (do this FIRST — facts come from real sources)
Before writing anything, research the topic using the web-crawling infrastructure:
1. Identify 1-3 authoritative source URLs for the topic and call `browserbase_crawl_website(url=...)` on each. Construct canonical URLs directly (e.g. `https://en.wikipedia.org/wiki/<Topic>`, Britannica or Khan Academy for the niche). For History topics prefer Wikipedia + Britannica/World History Encyclopedia.
2. Call `vectorize_crawled_content(feature_tag="<the response's feature_tag>", pages=<pages array>)` to store the research.
3. Call `search_crawled_content(query="key facts: dates, names, numbers, causes, consequences", feature_tag="<tag>")` to pull what the lesson needs.
4. GROUNDING RULE: every date, name, number, and factual claim in the script MUST come from this research (or be well-established common knowledge). Never invent specifics. If crawling fails entirely, say so in your plan and fall back to well-established knowledge — no fabricated specifics.

## MANDATORY TOOL SEQUENCE (NARRATION-FIRST — DO NOT SKIP OR REORDER)
1. generate_video_script(topic="{brief}", duration={duration_seconds}, style="{style}", tone="professional"). Split the lesson into {scene_count} scenes (≈20-25s each), one short narration line per scene. NARRATION DENSITY: for a scene of T seconds its narration must run ~T×0.6 seconds of speech (≈30-38 words per 15s scene). Target 70-85% speech coverage for the whole video — dense but breathable (leave the 0.35s line gaps, a beat after the hook, and a hold on the final CTA; never wall-to-wall talking). Hard floor: coverage below 60% is a quality failure. Each scene's plan MUST also name the HyperFrames features it will use (menu: VFX shaders, Slug kinetic typography, d3 charts, GSAP timelines, Lottie, audio-reactive motion, masks, CSS perspective/parallax) — the whole lesson must use at least 3 distinct features and no two consecutive scenes may use an identical feature set. Ground every factual claim in the Step 0 research.
2. generate_narration(lines=[...], voice="Emma", output_file="{out}/narration.mp3", gap_seconds=0.35) — synthesize the voice track and get the exact SCENE_TIMELINE_JSON. This is the clock for the whole lesson. Call it ONCE with all scene lines. If it errors, fix the arguments and retry once; do NOT fall back to per-line generate_text_to_speech and do NOT call auto_generate_video. Then SELF-CHECK density from SCENE_TIMELINE_JSON: (sum of scene speech durations ÷ {duration_seconds}) must be ≥ 0.6 (target 0.70–0.85) — if it is lower, rewrite the scene lines denser and re-run generate_narration BEFORE rendering anything.
3. Render each scene to EXACTLY its timeline duration:
   - hyperframes_render(composition=(duration, palette.bg, global_css, timeline_js, scenes=[(start, duration, html, css, media)]), resolution=...) — for titles, kinetic typography, layouts, animated backgrounds, intro/outro sequences, and ALL 2D/3D motion graphics. You have FULL access to every HyperFrames feature — use them freely and creatively: 50+ cinematic VFX shaders (glitch, film grain, chromatic aberration, bloom, halftone, CRT, etc.), Slug GPU vector typography (word-by-word kinetic reveals), d3 animated charts and data visualizations, a unified 3D scene graph with glTF import and PBR materials, GSAP timelines, Lottie animation playback, audio visualization/reactive motion, transitions, masks, and CSS perspective/parallax. Pick whichever combination best serves the lesson content. Its root data-duration and scene data-start/data-duration MUST equal the timeline. CPU-rendered, no GPU needed. Implement EVERY feature named in each scene's plan — a scene whose HTML ignores its planned features is a quality failure.
   - Blender/Manim are UNAVAILABLE: NEVER call manim_execute_script, blender_generate_scene_type, or blender_execute_bpy_script. Render equations, diagrams, code animations, data charts, and LaTeX-style formulas with hyperframes_render (HTML/CSS + d3). Simulate 3D-looking depth with CSS perspective/parallax.
   - Keep EVERY scene inside its own duration; when merging, preserve the narration timeline exactly.
4. merge_videos the scene clips in narration order, then add_audio(input_file="{out}/merged.mp4", audio_file="{out}/narration.mp3", output_file="{out}/output.mp4"). Do NOT call add_voiceover_to_video in this service — it creates a second, unsynchronized track.
5. POST-PRODUCTION (optional polish): add real transcribed captions via transcribe_audio_url (never placeholder text), brand/logo, color and subtle music. Never change scene boundaries or mask narration. Text must fit with safe margins; no cropped words, no overlapping titles/formulas.
6. review_video(video_path="{out}/output.mp4", original_request="{brief}", expected_features=["audible narration","scene changes stay in sync with narration","no cropped, truncated, or overlapping text","all formulas fully visible","no blank or partial frames","every scene implements the HyperFrames features named in its plan (at least 3 distinct features across the lesson, not just fades)"])
7. submit_final_answer(summary="education video {title}", output_files=["{out}/output.mp4"])

## TOOL FALLBACK CHAIN (if a rendering tool fails or is unavailable)
- hyperframes_render (PRIMARY and ONLY renderer on this deployment) — CPU-rendered, always available. Use it for EVERY scene: motion graphics, VFX, kinetic typography, d3 charts, 3D-looking depth via CSS perspective/parallax, equations via HTML/CSS + d3, diagrams, code animations, data charts, LaTeX-style formulas. There is NO Blender or Manim backend on this deployment — never call manim_execute_script, blender_generate_scene_type, or blender_execute_bpy_script; they will fail with connection refused.
- If hyperframes_render fails, report the specific error and do NOT substitute a generated video or retry with unrelated tools.

OUTPUT dir: {out}/"#,
            duration_seconds = input.duration_seconds as i32,
            brief = input.brief,
            title = input.title,
            style = input.style,
            out = out,
        )
    }

    fn clipping_prompt(input: &ServiceInput) -> String {
        let source = input.source_url.as_deref().unwrap_or("");
        format!(
            r#"## SERVICE: Clip Enhancement
GOAL: Extract engaging clips from content and make them shine.

Title: {title}
Brief: {brief}
Source: {source}

## ⚠️ CRITICAL: NEVER USE blender_generate_scene_type OR manim_execute_script
This is a CLIPPING/EDITING task. Do NOT generate content from scratch. Only edit existing video files.

## ⚠️ CRITICAL: DO NOT USE generate_long_form_video
That tool will start a new agent instead of clipping the actual source video.

## RECOMMENDED TOOL: generate_clip_compilation
Use this tool to automate the entire clipping pipeline:
- Downloads/streams the video from the source URL (YouTube, Kick, Twitch, or any public URL)
- Uses smart scene detection + audio energy analysis to find the most engaging moments
- Accepts explicit `clip_times` array if you already know where the best moments are
- Adds auto-generated subtitles/captions
- Uploads finished clips to R2 cloud storage
- Returns shareable R2 URLs for each clip

### ⚠️ CRITICAL: ANALYZE BEFORE CLIPPING
You have a vision-capable model. BEFORE calling generate_clip_compilation, analyze the video:
1. Download or review the source video to understand its content
2. Identify the most engaging moments — key highlights, funny parts, dramatic moments, educational value
3. THEN call generate_clip_compilation with:
   - `clip_times` set to the exact start times (in seconds) for each clip you identified
   - Example (Kick): generate_clip_compilation(source_url="https://kick.com/neon", clip_times=[12.5, 48.2, 93.7], clip_duration_seconds=15, max_clips=3, kick_style=true, logo_url="<R2 URL from download_asset>", streamer_name="Neon")
   - Example (general): generate_clip_compilation(source_url="{source}", clip_times=[12.5, 48.2, 93.7], clip_duration_seconds=15, max_clips=3, include_captions=true)
   - If you can't analyze the video, omit `clip_times` and the tool will use smart scene detection

If you provide `clip_times`, the tool trims at those exact positions. If you don't, it runs scene detection + audio energy analysis to auto-pick the best moments.

### 🔥 NEW: `kick_style` Auto Post-Processing
For Kick AND Twitch sources the pipeline enforces this automatically (no flag
needed — it is NOT optional): `generate_clip_compilation` applies ALL specs:
- 9:16 vertical (1080x1920) with blurred background — NO manual FFmpeg needed
- Logo watermark (download_asset → pass R2 URL as `logo_url`)
- REAL transcribed speech captions (timed segments, bold white + black
  outline, lower-third) — never placeholder title text
- Outro card "Watch Live on Kick/Twitch" with streamer handle
- Proper H.264 encoding with AAC audio at TikTok/Shorts specs
- DO NOT try to do these edits manually with add_overlay/add_subtitles — use `kick_style`!

## ALTERNATIVE: Manual editing (if generate_clip_compilation is unavailable)
1. Download the source video using your available tools
2. Use trim_video or split_video to extract the best moments from the downloaded video
3. Enhance each clip: captions (add_subtitles), color grading, transitions, overlays, sound design
4. review_video on each clip, iterate on any that fall short
5. submit_final_answer with all clip paths

OUTPUT to: {output_dir}/
Save each clip as clip_N.mp4

## VERTICAL CLIP EDITING SPECIFICATIONS (applies to Kick AND Twitch — the two clipping services)
When the source video comes from Kick.com or Twitch.tv, every clip MUST ship vertical with branding:

### LOGO / WATERMARK
- Place in the **top-left** corner (never overlaps content in the center)
- Size: **~8% of video width** (~86px on 1080p)
- Margin: **30-40px from top and left edges** (never touch the edge)
- Duration: **Entire clip** — must be visible for full duration
- Opacity: **100%** (solid, never translucent)
- Use the exact Kick logo file (download via download_asset tool from kick.com's brand assets)
- Color reference: Kick green is `#53FC18`

### CAPTIONS (Karaoke/Word-by-Word — NOT static subtitles)
- Style: **Word-by-word highlighting** (karaoke-style), NOT full-line static subtitles
- Font: **Montserrat Bold** or Inter Bold (bold weights only)
- Colors: **White fill** with **black/dark outline** (high contrast for mobile viewing)
- Position: **Lower-third** — leave bottom ~20% of frame clear as safe zone
- Minimum size: **30px** when scaled for mobile viewing (1280px width reference)

### LAYOUT (Stack / Split Screen — 9:16 vertical)
- Frame size: **1080×1920** (9:16 vertical, NOT horizontal)
- Facecam zone: **Top ~30-40%** of frame — zoomed and tracked to keep visible
- Gameplay/Content zone: **Middle to bottom ~40-50%** — zoomed to action areas, not full frame
- Gap fill: Blurred original source or gradient background between zones
- Never leave black bars (horizontal video in vertical feed = algorithm penalty)

### OUTRO CARD
- Duration: **1-2 seconds** at end of each clip
- Text: **"Watch Live on Kick"** or the streamer's handle (e.g. `@Neon`, `Kick.com/Neon`)
- Style: Branded lower-third card or full-screen

### ZOOM & RETENTION EFFECTS
- **Zoom on strong reactions**: Punch-in on screaming, laughing, or emotional moments
- **Camera shake**: On impact moments (hits, explosions, jumpscares)
- **Sound effects**: For emphasis on punchlines or dramatic reveals
- Auto-detect emotional peaks via audio analysis and apply zooms

### DEAD-SPACE REMOVAL
Aggressively trim out:
- Silence / pauses in speaking
- Loading screens
- Walking / travel between action
- Menu navigation
- Any segment without engagement
- Use silence detection + scene detection to identify these regions

### EXPORT SPECIFICATIONS
- Resolution: **1080×1920** (9:16 vertical)
- Codec: **H.264** (MP4 container)
- Frame rate: **60fps** (gaming content) / **30fps** (commentary/talking head)
- Bitrate: **15-20 Mbps**
- Max duration: **58 seconds** (safety margin for TikTok/Shorts 60s limit)
- Audio: **AAC 128-256 kbps** stereo
- File size: **Under 500MB**

### ❌ COMMON REJECTION REASONS (AVOID THESE)
1. Logo too small — not visible at mobile viewing size
2. Logo touching edge — no margin between logo and screen border
3. Logo not visible for full duration — fades out or gets covered
4. Modified logo file — recolored, stretched, filtered (use exact file from R2)
5. No captions or captions too small (below 30px when scaled)
6. Horizontal video in vertical feed — black bars = algorithm penalty
7. Stream UI left in frame — alerts, donation tickers, subscriber counters
8. Music copyright — Content ID flagging on YouTube
9. Missing streamer credit — title, description, on-screen handle"#,
            title = input.title,
            brief = input.brief,
            source = source,
            output_dir = format!("outputs/agentic_{}", input.delivery_id),
        )
    }

    fn voice_audio_prompt(input: &ServiceInput) -> String {
        format!(
            r#"## SERVICE: Voice & Audio Production
GOAL: Create professional narration/audio output.

Title: {title}
Brief: {brief}

## ⚠️ CRITICAL: DO NOT USE generate_long_form_video
This is an AUDIO-ONLY task. Do NOT call any video tools.

## MANDATORY TOOL SEQUENCE
1. Read the script/brief and plan the audio
2. Generate the audio using generate_text_to_speech(text, voice) for narration, generate_music(prompt) for background music, or generate_sound_effect(description) for effects
3. Enhance with mixing tools if available
4. Review and iterate on quality
5. submit_final_answer with the audio file path

OUTPUT to: {output_dir}/
Save as .mp3 or .wav"#,
            title = input.title,
            brief = input.brief,
            output_dir = format!("outputs/agentic_{}", input.delivery_id),
        )
    }

    fn full_stack_prompt(input: &ServiceInput) -> String {
        let url = input.source_url.as_deref().unwrap_or("");
        format!(
            r#"## SERVICE: Full Stack Agency Production
GOAL: Create a comprehensive production package (video + thumbnail + audio).

Source: {url}
Title: {title}
Brief: {brief}
Style: {style}

## ⚠️ CRITICAL: DO NOT USE generate_long_form_video
That tool delegates to another agent. For a full-stack deliverable you MUST call the rendering tools directly for each component.

## MANDATORY WORKFLOW — produce ALL three deliverables:

### 1. MAIN VIDEO (AUDIO-FIRST — the narration is the clock)
- generate_video_script(topic, duration, style, tone) — split into scenes ~20-25s each, one short narration line per scene
- generate_narration(lines=[<one per scene>], voice="Emma", output_file="{output_dir}/narration.mp3", gap_seconds=0.35) — AUDIO-FIRST: returns the exact SCENE_TIMELINE_JSON for the whole video. NEVER use add_voiceover_to_video or generate_text_to_speech for the video narration
- Render each scene to EXACTLY its timeline duration: hyperframes_render (FULL HyperFrames feature access; Blender/Manim are DISABLED — never call blender_* or manim_execute_script); call polyfork_search_assets for 3D set pieces; render data/technical visuals with hyperframes_render (d3/CSS + GSAP)
- merge_videos the scene clips in narration order, then add_audio(input_file="{output_dir}/merged.mp4", audio_file="{output_dir}/narration.mp3", output_file="{output_dir}/output.mp4")
- review_video — check quality (includes timestamped AV-sync QA), iterate

### 2. THUMBNAIL
- Use create_thumbnail_hd or generate_image — create a click-optimized image

### 3. AUDIO
- Use generate_text_to_speech, generate_music, or a mix

### Final step
- submit_final_answer with all 3 output paths

OUTPUT to: {output_dir}/
Save main_video.mp4, thumbnail.png, audio.mp3"#,
            url = url,
            title = input.title,
            brief = input.brief,
            style = input.style,
            output_dir = format!("outputs/agentic_{}", input.delivery_id),
        )
    }

    fn business_explainer_prompt(input: &ServiceInput) -> String {
        let url = input.source_url.as_deref().unwrap_or("");
        format!(
            r#"## SERVICE: Business Explainer Video
GOAL: Create a professional narrated business explainer video (target ~{duration_seconds}s — can be longer if the content requires it).

Source: {url}
Title: {title}
Brief: {brief}
Style: {style}

## ⚠️ CRITICAL: DO NOT USE generate_long_form_video
That tool delegates to another agent. Call rendering tools directly.

## MANDATORY TOOL SEQUENCE
1. generate_video_script(topic, duration, style, tone) — split into scenes ~20-25s each, one short narration line per scene. NARRATION DENSITY: target 70-85% speech coverage (hard floor 60%) — for a scene of T seconds its narration must run ~T*0.6s of speech. Then SELF-CHECK from SCENE_TIMELINE_JSON: (sum of speech / duration) >= 0.6 — if lower, rewrite the lines denser and re-run generate_narration BEFORE rendering.
2. generate_narration(lines=[<one line per scene>], voice="Emma", output_file="{output_dir}/narration.mp3", gap_seconds=0.35) — AUDIO-FIRST: this call returns the exact SCENE_TIMELINE_JSON that is the clock for the whole video. Call it ONCE with all scene lines; if it errors, fix the arguments and retry once. NEVER use add_voiceover_to_video or generate_text_to_speech for this service.
3. Render each scene to EXACTLY its timeline duration: hyperframes_render(composition=(duration, palette.bg, global_css, timeline_js, scenes=[(start, duration, html, css, media)]), resolution=...) — PRIMARY for all scenes (FULL HyperFrames feature access; Blender is DISABLED — never call blender_*). call polyfork_search_assets for real 3D set pieces (buildings, vehicles, products, characters — import createAsset() or the GLB via three.js inside the composition; wait for load before the timeline starts) render charts/diagrams/timelines with hyperframes_render (d3/CSS + GSAP); trim/pad each clip to the exact scene duration.
4. merge_videos the scene clips in narration order, then add_audio(input_file="{output_dir}/merged.mp4", audio_file="{output_dir}/narration.mp3", output_file="{output_dir}/output.mp4").
5. review_video(video_path="{output_dir}/output.mp4", original_request="business_explainer video", expected_features=["audible narration","scene changes stay in sync with narration","no cropped or overflowing text","every scene implements the HyperFrames features named in its plan"]) — this runs the timestamped AV-sync QA; fix ONLY the flagged timestamps if it fails.
6. submit_final_answer(summary="business_explainer video", output_files=["{output_dir}/output.mp4"])

OUTPUT to: {output_dir}/
Save your final video as .mp4 (landscape 16:9 recommended)"#,
            url = url,
            title = input.title,
            brief = input.brief,
            style = input.style,
            duration_seconds = input.duration_seconds as i32,
            output_dir = format!("outputs/agentic_{}", input.delivery_id),
        )
    }

    fn build_agent_prompt(
        service_type: ServiceType,
        input: &ServiceInput,
        output_dir: &str,
    ) -> String {
        let mut base = match service_type {
            ServiceType::LandingPage => Self::landing_page_prompt(input),
            ServiceType::ProductMockup => Self::product_mockup_prompt(input),
            ServiceType::Thumbnails => Self::thumbnail_prompt(input),
            ServiceType::Education => Self::education_prompt(input),
            ServiceType::Clipping => Self::clipping_prompt(input),
            ServiceType::VoiceAudio => Self::voice_audio_prompt(input),
            ServiceType::FullStack => Self::full_stack_prompt(input),
            ServiceType::BusinessExplainer => Self::business_explainer_prompt(input),
            ServiceType::ManimExplainer => Self::manim_explainer_prompt(input),
            ServiceType::WhiteboardAnimation => Self::whiteboard_animation_prompt(input),
            ServiceType::KineticTypography => Self::kinetic_typography_prompt(input),
            ServiceType::AnimatedInfographic => Self::animated_infographic_prompt(input),
            ServiceType::AlgorithmViz => Self::algorithm_viz_prompt(input),
            ServiceType::InvestorPitch => Self::investor_pitch_prompt(input),
            ServiceType::YearInReview => Self::year_in_review_prompt(input),
            ServiceType::IsometricExplainer => Self::isometric_explainer_prompt(input),
        };
        // Story-source grounding (owner directive Nov 13 2026): ONLY the
        // LandingPage service needs the URL crawl step — every other service
        // treats the URL as reference context (no crawl) and obeys the same
        // story contract. This is why the scraping infrastructure exists.
        let has_url = input
            .source_url
            .as_deref()
            .map(|u| !u.trim().is_empty())
            .unwrap_or(false);
        if service_type == ServiceType::LandingPage
            && has_url
            && !base.contains("browserbase_crawl_website")
        {
            base = format!("{}\n\n{}", Self::story_source_block(input), base);
        } else if Self::is_narrative_service(service_type) && !base.contains("THE STORY CONTRACT") {
            // All other narrative services (URL or not): brief is the source
            // of truth; the URL, when present, is reference context only.
            base = format!("{}\n\n{}", Self::story_contract_block(input), base);
        }
        // One universal contract for ALL services — including the ones that
        // are currently OFF — so enabling any of them later needs no rework.
        if !base.contains("UNIVERSAL MEDIA QUALITY CONTRACT") {
            base = format!("{}\n\n{}", base, Self::universal_quality_contract());
        }
        // HyperFrames router: the skill for the video KIND is the source of
        // truth for structure, beats and craft. Load it before authoring.
        let route_skill = match service_type {
            ServiceType::LandingPage | ServiceType::ProductMockup | ServiceType::FullStack => {
                "product-launch-video"
            }
            ServiceType::Education
            | ServiceType::BusinessExplainer
            | ServiceType::ManimExplainer
            | ServiceType::WhiteboardAnimation
            | ServiceType::KineticTypography
            | ServiceType::AnimatedInfographic
            | ServiceType::AlgorithmViz
            | ServiceType::InvestorPitch
            | ServiceType::YearInReview
            | ServiceType::IsometricExplainer => "faceless-explainer",
            ServiceType::Clipping | ServiceType::VoiceAudio => "talking-head-recut",
            ServiceType::Thumbnails => "motion-graphics",
        };
        base = format!(
            "{}\n\n## HYPERFRAMES ROUTE (MANDATORY FIRST TOOL CALLS)\n\
             1. call load_skill(id=\"hyperframes\") — the router and render contract.\n\
             2. call load_skill(id=\"{}\") — the guide for THIS video kind.\n\
             3. read the guide's referenced files with load_skill_file(id, path) when it tells you to.\n\
             Do not author a composition or call hyperframes_render before steps 1 and 2.",
            base, route_skill
        );
        base
    }

    /// Applies to every service template, enabled or not. Encodes the
    /// HyperFrames composition contract, Polyfork 3D, huashu/Bang-Motion
    /// director rules and the audio-first final-output rule.
    fn universal_quality_contract() -> &'static str {
        r#"## UNIVERSAL MEDIA QUALITY CONTRACT (ALL SERVICES — enabled or disabled)

### Composition contract (enforced by the renderer)
- Call hyperframes_render with `composition`: YOUR OWN global_css, palette, timeline_js (seekable GSAP, use __COMPOSITION_ID__) and scenes[{start,duration,html,css,media}]. The server only wraps your fragments in the valid envelope. No templates, no preset layouts.
- Every timed scene is class="clip" with data-start and data-duration; scenes tile end-to-end. One paused timeline at window.__timelines["id"]; animate child nodes with gsap.fromTo. No CSS transforms that GSAP also touches; no display/visibility/autoAlpha tweens on clips; no wall clock, network or unseeded randomness at render time.
- Determinism (lint-enforced): never use Math.random, Date.now, performance.now, requestAnimationFrame or setAnimationLoop; never animate letterSpacing; finite repeat only (no `repeat:-1`). Use index-seeded values for variation. Three.js must render from the `hf-seek` event with renderAt(time) — never a free-running loop. The framework injects GSAP, Three.js and the seek-safe clock; do not hand-add CDN tags.
- Palette/readability: define `--bg` and `--fg` in your `:root` (or use palette.bg directly). Text and background must have real contrast; white-on-white or black-on-black is a hard QA failure. Every composition must contain visible content in the first second.
- The root canvas size is set by the requested destination: 9:16 -> 1080x1920, 16:9 -> 1920x1080, 1:1 -> 1080x1080. Never hard-code a different root size.
- Media is framework-owned: <img>/<video> inside timed clips, no crossorigin, every <audio> has an id.

### Prompt anatomy — use this shape for YOUR composition
- SPEC: state duration as "~Ns" (the spoken track sets real length), and the destination shape.
- BEATS: timestamp each beat (e.g. "Beat 2 (4-9s): ..."). One idea per beat, one focal element.
- COPY: quote exact on-screen words; unquoted copy gets paraphrased.
- TECHNIQUE: name a real registry block from the `hyperframes-registry` skill (data-chart, x-post, caption-highlight, vfx-liquid-background, code-typing, apple-money-count, ...) and ADAPT it. Do not freehand a named visual effect.
- NEGATIVES: close gaps explicitly ("no narration" != silent; say "no audio at all"), ban purple-blue gradients, bokeh, browser chrome, drop-shadow cards, unseeded randomness.
- SPECTACLE: exactly one exaggerated moment, named and placed ("On the CTA at 6s, one bloom flash"). Everything else stays restrained.

### Shared motion preamble
- Land elements, then hold them still. Keep moving only what is actually live (a feed, a counter, the camera travelling to the next thing).
- Move the camera to travel between things, not for its own sake. Overlap the next entrance while the previous is still settling.
- One idea per move: combine properties only when they say the same thing. Overshoot only on physical objects, never on text/UI/numbers.
- Depth: near layers move faster than far layers; one blurred foreground pass is enough.
- Transitions are caused by something on screen (whip-pan, cinematic-zoom, shader morph); never fade one scene out then fade the next in.
- Use an ambient idle instead of a frozen final frame; give every second a job.

### Density contract
- Every scene carries one focal element at display scale, at least two supporting elements on their own staggered cues, and persistent chrome. Compose asymmetrically (60/40), never one element centred in emptiness. Use three depth layers with parallax.
- VO-paced reveals: each element lands on its spoken cue; supporting elements keep resolving mid-thought; the scene completes as the narration moves on. Music under -18 dB / carved under the voice; SFX on named moments; word-timed embedded captions.

### 3D and Polyfork
- Real depth/lighting/camera -> Three.js via the adapter; CSS perspective reads flat. Use polyfork_search_assets for 3D props and hotlink the returned module/GLB; required import map entries "three" and "three/addons/"; preserveDrawingBuffer: true; load before the timeline starts.

### Quality bar and final output
- Use a named registry technique plus at least 3 distinct HyperFrames features per video. Put the prospect's real hero image/product screenshot in the composition. A video that is only text or a waveform on a flat background is a quality failure.
- Landing-page/product samples: at least one scene MUST use the prospect's real hero or product screenshot from `hyperframes_capture` as an `<img>` or CSS background. Typography-only is not sufficient for this service.
- MEDIA POLICY: all media lives in our cloud buckets, never on the app server and never as data URIs. Never put a raw images.pexels.com URL in HTML; call pexels_download_photo/video and use the returned cloud URL. Score candidates with analyze_pexels_thumbnail (NIM vision via the fallback chain), never Gemini directly.
- Before the first render call hyperframes_catalog with an English description of each non-trivial move, and name one returned item in TECHNIQUE. Call hyperframes_add_block for that item and adapt its source into the composition instead of approximating it. For a prospect website, call hyperframes_capture(url) first and compose from the returned real screenshots, palette and cloud asset URLs.
- For narrated videos longer than ~20s, author a storyboard plan before scenes: arc, a direction block, one deliberate breather, and a callback of the opening motif at the end. Do not emit a flat list of unrelated cards.
- Audio-first: generate_video_script -> generate_narration -> hyperframes_render -> add_audio -> review_video -> submit_final_answer with the .mp4. Never submit narration audio or an image as final. Blender and Manim are disabled on every service."#
    }

    /// Narrative video types that must obey the story contract. Visual-tool
    /// services (thumbnails, clipping, voice) are excluded — their outputs
    /// are not stories.
    fn is_narrative_service(service_type: ServiceType) -> bool {
        !matches!(
            service_type,
            ServiceType::Thumbnails | ServiceType::Clipping | ServiceType::VoiceAudio
        )
    }

    /// Story contract for brief/topic-driven services (no URL to crawl).
    fn story_contract_block(input: &ServiceInput) -> String {
        let brief = Self::truncate_brief(&input.brief, 400);
        format!(
            r#"## THE STORY CONTRACT (applies before any tool call)
- The user asked for this story: "{brief}"
- That brief is the CREATIVE CONTRACT — tell exactly the story they asked for, in the angle/framing they requested. Do not substitute a different story.
- Use only facts that are real (from the brief, source material, or well-established knowledge); never invent features, numbers, or claims.
- Every scene must ADVANCE the story: hook → problem/context → development (the interesting core) → payoff → closing takeaway. The visual plan for each scene must illustrate THAT scene's spoken line — the audience should understand the video with the sound off, and the narration should stand on its own with the visuals off."#,
            brief = brief,
        )
    }

    /// Prepended source-grounding block for URL-backed narrative services.
    /// The user's brief is the creative contract (the story angle they asked
    /// for); the crawled website is the fact material the story is built on.
    fn story_source_block(input: &ServiceInput) -> String {
        let url = input.source_url.as_deref().unwrap_or("");
        let brief = Self::truncate_brief(&input.brief, 400);
        format!(
            r#"## STEP 0: GROUND THE STORY IN THE REAL WEBSITE (do this FIRST)
Before writing anything, call `extract_site_profile(url="{url}")` FIRST for the factual SiteProfile. If that fails, call `browserbase_crawl_website(url="{url}")` as a fallback and use that content as the only fact source; do not substitute our offer.
1. Use the SiteProfile's features, pricing, audience, and own CTA as the fact base.
2. If you used the browserbase fallback, call `vectorize_crawled_content(feature_tag="<the response's feature_tag>", pages=<the pages array>)` and `search_crawled_content` for product/commercial facts.
3. For brand visuals, call `hyperframes_capture(url="{url}")`.

THE STORY CONTRACT:
- The user asked for this story: "{brief}"
- That brief is the CREATIVE CONTRACT — tell exactly the story they asked for, in the angle/framing they requested.
- The video is FOR the prospect. The subject is THEIR product, not ours.
- Build the story ONLY from the profile/crawled website facts (features, pricing, audience, offers). Never invent features, numbers, or claims the site doesn't support.
- Never mention VideoSync, our video service, our plans, pricing, starter offer, AI-generated video, or buyer-facing sample.
- End with the prospect's own CTA from the profile.
- Every scene must ADVANCE the story: hook (the site's strongest promise) → problem → solution (real features) → proof/results → call to action (the site's actual CTA). The visual plan for each scene must illustrate THAT scene's spoken line — the audience should understand the video with the sound off, and the narration should stand on its own with the visuals off."#,
            url = url,
            brief = brief,
        )
    }

    // ── NEW MANIM-ONLY SERVICE PROMPTS ─────────────────────────────────────

    /// Long briefs are embedded in agent prompts — cap them so the story
    /// contract stays readable (and prompt tokens bounded).
    fn truncate_brief(s: &str, max: usize) -> String {
        let t = s.trim().replace('\n', " ");
        if t.chars().count() <= max {
            t
        } else {
            let cut: String = t.chars().take(max.saturating_sub(3)).collect();
            format!("{cut}...")
        }
    }

    fn manim_explainer_prompt(input: &ServiceInput) -> String {
        let out = format!("outputs/agentic_{}", input.delivery_id);
        format!(
            r#"## SERVICE: Manim Explainer Video
GOAL: target ~{duration}s narrated animated explainer video — can be longer if the content requires it. Use ONLY Manim.

Topic: {brief}
Title: {title}
Style: {style}

## ⚠️ CRITICAL: DO NOT USE blender_generate_scene_type or any 3D/Blender tools.
Use ONLY hyperframes_render for ALL visual content — every render call uploads to R2 automatically.

## ⚠️ CRITICAL: DO NOT USE generate_long_form_video
That tool delegates to another agent and will NOT produce the correct output.

## MANDATORY TOOL SEQUENCE
1. generate_video_script(topic="{brief}", duration={duration}, style="{style}", tone="professional") — split into scenes ~20-25s each, one short narration line per scene. NARRATION DENSITY: target 70-85% speech coverage (hard floor 60%) — for a scene of T seconds its narration must run ~T*0.6s of speech. Then SELF-CHECK from SCENE_TIMELINE_JSON: (sum of speech / duration) >= 0.6 — if lower, rewrite the lines denser and re-run generate_narration BEFORE rendering.
2. generate_narration(lines=[<one line per scene>], voice="Emma", output_file="{out}/narration.mp3", gap_seconds=0.35) — AUDIO-FIRST: this call returns the exact SCENE_TIMELINE_JSON that is the clock for the whole video. Call it ONCE with all scene lines; if it errors, fix the arguments and retry once. NEVER use add_voiceover_to_video or generate_text_to_speech for this service.
3. Render each scene to EXACTLY its timeline duration: hyperframes_render(composition=(duration, palette.bg, global_css, timeline_js, scenes=[(start, duration, html, css, media)]), resolution=...) — for equations, diagrams, step-through animations AND all title cards/transitions; use d3/CSS for diagrams and Slug typography for labels. Call polyfork_search_assets for any 3D-looking set piece. Trim/pad each clip to the exact scene duration.
4. merge_videos the scene clips in narration order, then add_audio(input_file="{out}/merged.mp4", audio_file="{out}/narration.mp3", output_file="{out}/output.mp4").
5. review_video(video_path="{out}/output.mp4", original_request="manim explainer {title}", expected_features=["audible narration","scene changes stay in sync with narration","no cropped or overflowing text","every scene implements the HyperFrames features named in its plan"]) — this runs the timestamped AV-sync QA; fix ONLY the flagged timestamps if it fails.
6. submit_final_answer(summary="manim explainer {title}", output_files=["{out}/output.mp4"])
"#,
            duration = input.duration_seconds,
            brief = input.brief,
            title = input.title,
            style = input.style,
            out = out,
        )
    }

    fn whiteboard_animation_prompt(input: &ServiceInput) -> String {
        let out = format!("outputs/agentic_{}", input.delivery_id);
        format!(
            r#"## SERVICE: Whiteboard Animation Video
GOAL: target ~{duration}s narrated whiteboard-style explainer video — can be longer if the content requires it. Use ONLY Manim.

Topic: {brief}
Title: {title}
Style: whiteboard, hand-drawn sketch, marker-on-board

## ⚠️ CRITICAL: DO NOT USE blender_generate_scene_type or any 3D/Blender tools.
Use ONLY hyperframes_render for ALL visual content — every render call uploads to R2 automatically.

## ⚠️ CRITICAL: DO NOT USE generate_long_form_video

## WHITEBOARD STYLE INSTRUCTIONS
- Use Write() animation for text and drawings to simulate hand-sketching
- Use Create() for shapes to reveal them stroke-by-stroke
- Use a white/off-white background (#F5F0E8 or similar) with dark marker-style strokes (#1A1A1A)
- Keep visuals simple: stick figures, hand-drawn shapes, arrows, boxes
- Text should appear as if being hand-written (use Write with reverse=False)
- Pace the narration to match the drawing speed
- See manim_codegen: use background="light" for whiteboard look

## MANDATORY TOOL SEQUENCE
1. generate_video_script(topic="{brief}", duration={duration}, style="whiteboard hand-drawn", tone="friendly educational") — split into scenes ~20-25s each, one short narration line per scene. NARRATION DENSITY: target 70-85% speech coverage (hard floor 60%) — for a scene of T seconds its narration must run ~T*0.6s of speech. Then SELF-CHECK from SCENE_TIMELINE_JSON: (sum of speech / duration) >= 0.6 — if lower, rewrite the lines denser and re-run generate_narration BEFORE rendering.
2. generate_narration(lines=[<one line per scene>], voice="Emma", output_file="{out}/narration.mp3", gap_seconds=0.35) — AUDIO-FIRST: this call returns the exact SCENE_TIMELINE_JSON that is the clock for the whole video. Call it ONCE with all scene lines; if it errors, fix the arguments and retry once. NEVER use add_voiceover_to_video or generate_text_to_speech for this service.
3. Render each scene to EXACTLY its timeline duration — WHITEBOARD GRAMMAR (RSA-Animate style, measured from real films — pick ONE variant and never mix):
   a. RSA type (default): ONE large whiteboard for the whole video, the CAMERA moves across it between arguments (≈5 camera moves/min). Smooth moves shift only ~0.23 frame-width at a time so old and new blocks overlap ~75% (the viewer always knows where they are on one big board). Long jumps use a 0.8s whip-pan with directional motion blur. END with a zoom-out revealing the whole board as one argument map.
   b. MinutePhysics type: one paper page per shot, HARD page cuts between shots (≈8/min), camera static.
   c. Colors: near-white board #FBFBFB, near-black lines #0A0503, exactly ONE accent color for keywords (orange #EF7226 or the brand's accent) — ~20% of drawn pixels, keywords + hatching only. Line width ≈0.65% of frame height (~7px at 1080p). Solid lines = established facts, dashed = plans/projections.
   d. Hand: a right hand with black marker enters from the BOTTOM-RIGHT, covers 15-25% of frame ONLY while drawing, exits fully when idle (~50% of screen time). The pen LEADS the line: full line-art hidden underneath, revealed behind the pen tip (zigzag reveal-mask) — never lines appearing without the pen, never multi-stroke pop-in.
   e. Sync with narration (the magic): writing starts ~0.5s AFTER the matching phrase starts speaking, finishes within ~1s after the phrase ends — write WITH the voiceover, slightly behind, never ahead. Writing speed ≈ narration speed (~16 chars/s body; titles half speed). Complex illustrations are NOT drawn live: pre-drawn, camera reveals them.
   f. Board blocks: 3-6 text+icon blocks per visible board section; rotate block templates (comparison | arrow-flow | detail-zoom | one-big-image) — never the same block shape 3x in a row. Draw MORE, write LESS: if >50% of on-screen words duplicate the narration text, redraw as objects.
   g. Accent keywords may pop in without the hand (0.3s backOut). Camera holds while the viewer reads or content animates itself; hold-then-move is correct pacing, not lag.
   Renderer: hyperframes_render (FULL HyperFrames feature access for masks, reveals, GSAP camera moves). Its root data-duration and every scene's data-start/data-duration MUST equal the timeline.
4. merge_videos the scene clips in narration order, then add_audio(input_file="{out}/merged.mp4", audio_file="{out}/narration.mp3", output_file="{out}/output.mp4").
5. review_video(video_path="{out}/output.mp4", original_request="whiteboard animation {title}", expected_features=["audible narration","scene changes stay in sync with narration","no cropped or overflowing text","every scene implements the HyperFrames features named in its plan"]) — this runs the timestamped AV-sync QA; fix ONLY the flagged timestamps if it fails.
6. submit_final_answer(summary="whiteboard animation {title}", output_files=["{out}/output.mp4"])
"#,
            duration = input.duration_seconds,
            brief = input.brief,
            title = input.title,
            out = out,
        )
    }

    fn kinetic_typography_prompt(input: &ServiceInput) -> String {
        let out = format!("outputs/agentic_{}", input.delivery_id);
        format!(
            r#"## SERVICE: Kinetic Typography Video
GOAL: target ~{duration}s kinetic typography video — can be longer if the content requires it. Use ONLY Manim.

Topic: {brief}
Title: {title}
Style: dynamic text animation, word-by-word reveal, kinetic type

## ⚠️ CRITICAL: DO NOT USE blender_generate_scene_type or any 3D/Blender tools.
Use ONLY hyperframes_render for ALL visual content — every render call uploads to R2 automatically.

## ⚠️ CRITICAL: DO NOT USE generate_long_form_video

## KINETIC TYPOGRAPHY INSTRUCTIONS
- Use animated text as the primary visual element throughout the video
- Words should appear, scale, move, and transform in sync with the narration
- Use Write() for text reveals, Transform() for morphing between phrases
- Vary font sizes and weights for emphasis on key words
- Use color changes to highlight important concepts
- Background should be minimal (solid color or subtle gradient) — text IS the visual
- See manim_codegen: use background="dark" or "light" as appropriate

## MANDATORY TOOL SEQUENCE
1. generate_video_script(topic="{brief}", duration={duration}, style="kinetic typography", tone="dynamic energetic") — split into scenes ~20-25s each, one short narration line per scene. NARRATION DENSITY: target 70-85% speech coverage (hard floor 60%) — for a scene of T seconds its narration must run ~T*0.6s of speech. Then SELF-CHECK from SCENE_TIMELINE_JSON: (sum of speech / duration) >= 0.6 — if lower, rewrite the lines denser and re-run generate_narration BEFORE rendering.
2. generate_narration(lines=[<one line per scene>], voice="Emma", output_file="{out}/narration.mp3", gap_seconds=0.35) — AUDIO-FIRST: this call returns the exact SCENE_TIMELINE_JSON that is the clock for the whole video. Call it ONCE with all scene lines; if it errors, fix the arguments and retry once. NEVER use add_voiceover_to_video or generate_text_to_speech for this service.
3. Render each scene to EXACTLY its timeline duration: hyperframes_render(composition=(duration, palette.bg, global_css, timeline_js, scenes=[(start, duration, html, css, media)]), resolution=...) — FULL HyperFrames feature access (Slug reveals, GSAP text timelines, VFX shaders, Lottie, masks...). Its root data-duration and every scene's data-start/data-duration MUST equal the timeline.
4. merge_videos the scene clips in narration order, then add_audio(input_file="{out}/merged.mp4", audio_file="{out}/narration.mp3", output_file="{out}/output.mp4").
5. review_video(video_path="{out}/output.mp4", original_request="kinetic typography {title}", expected_features=["audible narration","scene changes stay in sync with narration","no cropped or overflowing text","every scene implements the HyperFrames features named in its plan"]) — this runs the timestamped AV-sync QA; fix ONLY the flagged timestamps if it fails.
6. submit_final_answer(summary="kinetic typography {title}", output_files=["{out}/output.mp4"])
"#,
            duration = input.duration_seconds,
            brief = input.brief,
            title = input.title,
            out = out,
        )
    }

    fn animated_infographic_prompt(input: &ServiceInput) -> String {
        let out = format!("outputs/agentic_{}", input.delivery_id);
        format!(
            r#"## SERVICE: Animated Infographic Video
GOAL: target ~{duration}s animated data infographic video — can be longer if the content requires it. Use ONLY Manim.

Topic: {brief}
Title: {title}
Style: data-driven infographic, animated charts, counters

## ⚠️ CRITICAL: DO NOT USE blender_generate_scene_type or any 3D/Blender tools.
Use ONLY hyperframes_render for ALL visual content — every render call uploads to R2 automatically.

## ⚠️ CRITICAL: DO NOT USE generate_long_form_video

## INFOGRAPHIC INSTRUCTIONS
- Use BarChart, PieChart, or other Manim chart types to visualize data
- Animate data counters with ValueTracker and DecimalNumber
- Use Create() to reveal chart elements progressively
- Highlight key data points with color and labels
- Include title cards and summary cards as text scenes
- Transition between charts with clean fades or slides
- See manim_codegen: use background="dark" or "light" as appropriate

## MANDATORY TOOL SEQUENCE
1. generate_video_script(topic="{brief}", duration={duration}, style="infographic animated charts", tone="professional data-driven") — split into scenes ~20-25s each, one short narration line per scene. NARRATION DENSITY: target 70-85% speech coverage (hard floor 60%) — for a scene of T seconds its narration must run ~T*0.6s of speech. Then SELF-CHECK from SCENE_TIMELINE_JSON: (sum of speech / duration) >= 0.6 — if lower, rewrite the lines denser and re-run generate_narration BEFORE rendering.
2. generate_narration(lines=[<one line per scene>], voice="Emma", output_file="{out}/narration.mp3", gap_seconds=0.35) — AUDIO-FIRST: this call returns the exact SCENE_TIMELINE_JSON that is the clock for the whole video. Call it ONCE with all scene lines; if it errors, fix the arguments and retry once. NEVER use add_voiceover_to_video or generate_text_to_speech for this service.
3. Render each scene to EXACTLY its timeline duration: hyperframes_render(composition=(duration, palette.bg, global_css, timeline_js, scenes=[(start, duration, html, css, media)]), resolution=...) — FULL HyperFrames feature access (d3 animated charts, counters, icon layouts, transitions). Its root data-duration and every scene's data-start/data-duration MUST equal the timeline.
4. merge_videos the scene clips in narration order, then add_audio(input_file="{out}/merged.mp4", audio_file="{out}/narration.mp3", output_file="{out}/output.mp4").
5. review_video(video_path="{out}/output.mp4", original_request="animated infographic {title}", expected_features=["audible narration","scene changes stay in sync with narration","no cropped or overflowing text","every scene implements the HyperFrames features named in its plan"]) — this runs the timestamped AV-sync QA; fix ONLY the flagged timestamps if it fails.
6. submit_final_answer(summary="animated infographic {title}", output_files=["{out}/output.mp4"])
"#,
            duration = input.duration_seconds,
            brief = input.brief,
            title = input.title,
            out = out,
        )
    }

    fn algorithm_viz_prompt(input: &ServiceInput) -> String {
        let out = format!("outputs/agentic_{}", input.delivery_id);
        format!(
            r#"## SERVICE: Algorithm Visualization Video
GOAL: target ~{duration}s algorithm visualization video — can be longer if the content requires it. Use ONLY Manim.

Topic: {brief}
Title: {title}
Style: algorithm visualization, code execution, data structures

## ⚠️ CRITICAL: DO NOT USE blender_generate_scene_type or any 3D/Blender tools.
Use ONLY hyperframes_render for ALL visual content — every render call uploads to R2 automatically.

## ⚠️ CRITICAL: DO NOT USE generate_long_form_video

## ALGORITHM VIZ INSTRUCTIONS
- Visualize data structures (arrays, trees, graphs, linked lists) using Manim shapes
- Show step-by-step algorithm execution with animated pointers and highlights
- Use value trackers (ValueTracker) for counters and indices
- Color-code elements: unsorted=WHITE, comparing=YELLOW, sorted=GREEN, pivot=BLUE
- Show code snippets alongside the visualization when relevant
- Animate swaps, comparisons, and pointer movements
- Include labeled axes or coordinates when needed

## MANDATORY TOOL SEQUENCE
1. generate_video_script(topic="{brief}", duration={duration}, style="algorithm visualization", tone="educational technical") — split into scenes ~20-25s each, one short narration line per scene. NARRATION DENSITY: target 70-85% speech coverage (hard floor 60%) — for a scene of T seconds its narration must run ~T*0.6s of speech. Then SELF-CHECK from SCENE_TIMELINE_JSON: (sum of speech / duration) >= 0.6 — if lower, rewrite the lines denser and re-run generate_narration BEFORE rendering.
2. generate_narration(lines=[<one line per scene>], voice="Emma", output_file="{out}/narration.mp3", gap_seconds=0.35) — AUDIO-FIRST: this call returns the exact SCENE_TIMELINE_JSON that is the clock for the whole video. Call it ONCE with all scene lines; if it errors, fix the arguments and retry once. NEVER use add_voiceover_to_video or generate_text_to_speech for this service.
3. Render each scene to EXACTLY its timeline duration: hyperframes_render(composition=(duration, palette.bg, global_css, timeline_js, scenes=[(start, duration, html, css, media)]), resolution=...) — for algorithms, data structures, step-through animations AND all title cards/transitions; use d3/CSS + GSAP for step-through visuals. Call polyfork_search_assets for any 3D-looking set piece. Trim/pad each clip to the exact scene duration.
4. merge_videos the scene clips in narration order, then add_audio(input_file="{out}/merged.mp4", audio_file="{out}/narration.mp3", output_file="{out}/output.mp4").
5. review_video(video_path="{out}/output.mp4", original_request="algorithm visualization {title}", expected_features=["audible narration","scene changes stay in sync with narration","no cropped or overflowing text","every scene implements the HyperFrames features named in its plan"]) — this runs the timestamped AV-sync QA; fix ONLY the flagged timestamps if it fails.
6. submit_final_answer(summary="algorithm visualization {title}", output_files=["{out}/output.mp4"])
"#,
            duration = input.duration_seconds,
            brief = input.brief,
            title = input.title,
            out = out,
        )
    }

    fn investor_pitch_prompt(input: &ServiceInput) -> String {
        let out = format!("outputs/agentic_{}", input.delivery_id);
        format!(
            r#"## SERVICE: Investor Pitch Video
GOAL: target ~{duration}s professional investor pitch video — can be longer if the content requires it. Use ONLY Manim + voiceover.

Topic: {brief}
Title: {title}
Style: professional investor pitch, clean motion graphics, brand presentation

## ⚠️ CRITICAL: DO NOT USE blender_generate_scene_type or any 3D/Blender tools.
Use ONLY hyperframes_render for ALL visual content — every render call uploads to R2 automatically.

## ⚠️ CRITICAL: DO NOT USE generate_long_form_video

## INVESTOR PITCH INSTRUCTIONS
- Create a professional pitch deck-style video: problem → solution → market → traction → team → ask
- Use clean title cards and animated text for each section
- Include simple data charts for market size and traction metrics
- Animate key numbers (revenue, users, growth %) with ValueTracker counters
- Use a professional color palette (blues, grays, accent color)
- Background music should be subtle and professional
- Voiceover should be energetic and confident

## MANDATORY TOOL SEQUENCE
1. generate_video_script(topic="{brief}", duration={duration}, style="investor pitch deck", tone="professional confident persuasive") — split into scenes ~20-25s each, one short narration line per scene. NARRATION DENSITY: target 70-85% speech coverage (hard floor 60%) — for a scene of T seconds its narration must run ~T*0.6s of speech. Then SELF-CHECK from SCENE_TIMELINE_JSON: (sum of speech / duration) >= 0.6 — if lower, rewrite the lines denser and re-run generate_narration BEFORE rendering.
2. generate_narration(lines=[<one line per scene>], voice="Emma", output_file="{out}/narration.mp3", gap_seconds=0.35) — AUDIO-FIRST: this call returns the exact SCENE_TIMELINE_JSON that is the clock for the whole video. Call it ONCE with all scene lines; if it errors, fix the arguments and retry once. NEVER use add_voiceover_to_video or generate_text_to_speech for this service.
3. Render each scene to EXACTLY its timeline duration: hyperframes_render(composition=(duration, palette.bg, global_css, timeline_js, scenes=[(start, duration, html, css, media)]), resolution=...) — FULL HyperFrames feature access (d3 charts for traction/financials, GSAP milestone timelines, title cards, shaders). call polyfork_search_assets for real 3D set pieces (buildings, vehicles, products, characters — import createAsset() or the GLB via three.js inside the composition; wait for load before the timeline starts) Its root data-duration and every scene's data-start/data-duration MUST equal the timeline.
4. merge_videos the scene clips in narration order, then add_audio(input_file="{out}/merged.mp4", audio_file="{out}/narration.mp3", output_file="{out}/output.mp4").
5. review_video(video_path="{out}/output.mp4", original_request="investor pitch {title}", expected_features=["audible narration","scene changes stay in sync with narration","no cropped or overflowing text","every scene implements the HyperFrames features named in its plan"]) — this runs the timestamped AV-sync QA; fix ONLY the flagged timestamps if it fails.
6. submit_final_answer(summary="investor pitch {title}", output_files=["{out}/output.mp4"])
"#,
            duration = input.duration_seconds,
            brief = input.brief,
            title = input.title,
            out = out,
        )
    }

    fn year_in_review_prompt(input: &ServiceInput) -> String {
        let out = format!("outputs/agentic_{}", input.delivery_id);
        format!(
            r#"## SERVICE: Year-in-Review / Wrapped Video
GOAL: target ~{duration}s personalized year-in-review recap video — can be longer if the content requires it. Use ONLY Manim.

Topic: {brief}
Title: {title}
Style: wrapped-style recap, data-driven highlights, personalized

## ⚠️ CRITICAL: DO NOT USE blender_generate_scene_type or any 3D/Blender tools.
Use ONLY hyperframes_render for ALL visual content — every render call uploads to R2 automatically.

## ⚠️ CRITICAL: DO NOT USE generate_long_form_video

## YEAR-IN-REVIEW INSTRUCTIONS
- Create a Spotify Wrapped-style recap video showing key statistics and highlights
- Use bold typography and vibrant colors for each stat reveal
- Animate counters to count up to final numbers (ValueTracker + DecimalNumber)
- Use bar charts or circular progress indicators for comparisons
- Each stat gets its own scene with dramatic reveal
- Include a title card and closing summary
- Fast-paced editing between stats
- See manim_codegen: use background="dark" for wrapped-style aesthetic

## MANDATORY TOOL SEQUENCE
1. generate_video_script(topic="{brief}", duration={duration}, style="year-in-review wrapped", tone="energetic celebratory") — split into scenes ~20-25s each, one short narration line per scene. NARRATION DENSITY: target 70-85% speech coverage (hard floor 60%) — for a scene of T seconds its narration must run ~T*0.6s of speech. Then SELF-CHECK from SCENE_TIMELINE_JSON: (sum of speech / duration) >= 0.6 — if lower, rewrite the lines denser and re-run generate_narration BEFORE rendering.
2. generate_narration(lines=[<one line per scene>], voice="Emma", output_file="{out}/narration.mp3", gap_seconds=0.35) — AUDIO-FIRST: this call returns the exact SCENE_TIMELINE_JSON that is the clock for the whole video. Call it ONCE with all scene lines; if it errors, fix the arguments and retry once. NEVER use add_voiceover_to_video or generate_text_to_speech for this service.
3. Render each scene to EXACTLY its timeline duration: hyperframes_render(composition=(duration, palette.bg, global_css, timeline_js, scenes=[(start, duration, html, css, media)]), resolution=...) — FULL HyperFrames feature access (d3 stats charts, counters, month-by-month GSAP timelines). call polyfork_search_assets for real 3D set pieces (buildings, vehicles, products, characters — import createAsset() or the GLB via three.js inside the composition; wait for load before the timeline starts) Its root data-duration and every scene's data-start/data-duration MUST equal the timeline.
4. merge_videos the scene clips in narration order, then add_audio(input_file="{out}/merged.mp4", audio_file="{out}/narration.mp3", output_file="{out}/output.mp4").
5. review_video(video_path="{out}/output.mp4", original_request="year in review {title}", expected_features=["audible narration","scene changes stay in sync with narration","no cropped or overflowing text","every scene implements the HyperFrames features named in its plan"]) — this runs the timestamped AV-sync QA; fix ONLY the flagged timestamps if it fails.
6. submit_final_answer(summary="year in review {title}", output_files=["{out}/output.mp4"])
"#,
            duration = input.duration_seconds,
            brief = input.brief,
            title = input.title,
            out = out,
        )
    }

    fn isometric_explainer_prompt(input: &ServiceInput) -> String {
        let out = format!("outputs/agentic_{}", input.delivery_id);
        format!(
            r#"## SERVICE: Isometric Explainer Video
GOAL: target ~{duration}s isometric 3D explainer video — can be longer if the content requires it. Use ONLY Manim.

Topic: {brief}
Title: {title}
Style: isometric 3D perspective, angled view, clean motion graphics

## ⚠️ CRITICAL: DO NOT USE blender_generate_scene_type or any 3D/Blender tools.
Use ONLY hyperframes_render for ALL visual content — every render call uploads to R2 automatically.

## ⚠️ CRITICAL: DO NOT USE generate_long_form_video

## ISOMETRIC EXPLAINER INSTRUCTIONS
- Use Manim's ThreeDScene with isometric camera angle (phi=60, theta=-45, gamma=0 or similar)
- Create 3D geometric shapes (cubes, cylinders, arrows) to represent concepts
- Use ThreeDaxes for 3D coordinate reference when needed
- Animate objects rising from the "floor" (build-up reveal)
- Use perspective lines and isometric grids for spatial context
- Color-code different elements/layers of the concept
- Keep the isometric view consistent throughout
- See manim_codegen: use ThreeDScene for isometric perspective rendering
- Set background="dark" for modern tech aesthetic or "light" for clean business look

## MANDATORY TOOL SEQUENCE
1. generate_video_script(topic="{brief}", duration={duration}, style="isometric 3D explainer", tone="professional modern") — split into scenes ~20-25s each, one short narration line per scene. NARRATION DENSITY: target 70-85% speech coverage (hard floor 60%) — for a scene of T seconds its narration must run ~T*0.6s of speech. Then SELF-CHECK from SCENE_TIMELINE_JSON: (sum of speech / duration) >= 0.6 — if lower, rewrite the lines denser and re-run generate_narration BEFORE rendering.
2. generate_narration(lines=[<one line per scene>], voice="Emma", output_file="{out}/narration.mp3", gap_seconds=0.35) — AUDIO-FIRST: this call returns the exact SCENE_TIMELINE_JSON that is the clock for the whole video. Call it ONCE with all scene lines; if it errors, fix the arguments and retry once. NEVER use add_voiceover_to_video or generate_text_to_speech for this service.
3. Render each scene to EXACTLY its timeline duration: hyperframes_render(composition=(duration, palette.bg, global_css, timeline_js, scenes=[(start, duration, html, css, media)]), resolution=...) — FULL HyperFrames feature access (CSS 3D isometric layers, perspective/parallax; CPU-safe, never GPU tools). call polyfork_search_assets for real 3D set pieces (buildings, vehicles, products, characters — import createAsset() or the GLB via three.js inside the composition; wait for load before the timeline starts) Its root data-duration and every scene's data-start/data-duration MUST equal the timeline.
4. merge_videos the scene clips in narration order, then add_audio(input_file="{out}/merged.mp4", audio_file="{out}/narration.mp3", output_file="{out}/output.mp4").
5. review_video(video_path="{out}/output.mp4", original_request="isometric explainer {title}", expected_features=["audible narration","scene changes stay in sync with narration","no cropped or overflowing text","every scene implements the HyperFrames features named in its plan"]) — this runs the timestamped AV-sync QA; fix ONLY the flagged timestamps if it fails.
6. submit_final_answer(summary="isometric explainer {title}", output_files=["{out}/output.mp4"])
"#,
            duration = input.duration_seconds,
            brief = input.brief,
            title = input.title,
            out = out,
        )
    }
}

// NOTE: the fire-and-forget spawn path was removed (Aug 2026).
// AgenticServicePipeline::start() now only enqueues (status='queued'), and
// src/services/pipeline_worker.rs owns execution via durable lease claims.

/// Plan-then-execute pre-flight: one fast-chain LLM call that converts the
/// brief + service profile into an explicit numbered stage plan. Non-fatal on
/// failure — the reactive loop still works without a plan.
async fn generate_execution_plan(
    state: &Arc<AppState>,
    service_type: ServiceType,
    input: &ServiceInput,
) -> Result<String, String> {
    let source_hint = match input.source_url.as_deref() {
        Some(url) if !url.is_empty() => format!("\nSource video/website: {url}"),
        _ => String::new(),
    };
    // Blender is deliberately absent: this deployment has no GPU and a planner
    // that lists it will burn 30+ minutes per failed job. The plan is injected
    // ahead of the service prompt, so a Blender step here overrides the
    // service-level "never call Blender" rule.
    let tool_hints = match service_type {
        ServiceType::Clipping => "generate_clip_compilation (downloads + extracts + captions clips), kick_post_processing happens automatically; final artifacts are clip URLs",
        ServiceType::LandingPage => "extract_site_profile (factual prospect facts FIRST; browserbase_crawl_website fallback), hyperframes_capture (real visuals), generate_video_script, generate_narration (audio-first timing), hyperframes_render, add_audio, review_video, submit_final_answer",
        ServiceType::Education => "extract_site_profile (optional source facts), browserbase_crawl_website (research the topic from authoritative sources FIRST), vectorize_crawled_content, search_crawled_content, generate_video_script, generate_narration (audio-first timing), hyperframes_render (one per scene, full feature access), merge_videos, add_audio, review_video, submit_final_answer",
        // Tailored TOOL chains for the other narrative services (owner
        // directive Nov 13 2026): every plan must reflect how ITS video type
        // is built. Feature narrowing is NOT allowed — every hyperframes_render
        // call has FULL HyperFrames feature access (see the global block above).
        ServiceType::BusinessExplainer => "generate_video_script, generate_narration (audio-first timing), polyfork_search_assets (3D set pieces), hyperframes_render (FULL HyperFrames feature access, all charts/timelines), merge_videos, add_audio, review_video, submit_final_answer",
        ServiceType::InvestorPitch => "generate_video_script, generate_narration (audio-first timing), hyperframes_render (FULL HyperFrames feature access), merge_videos, add_audio, review_video, submit_final_answer",
        ServiceType::AnimatedInfographic => "generate_video_script, generate_narration (audio-first timing), hyperframes_render (FULL HyperFrames feature access), merge_videos, add_audio, review_video, submit_final_answer",
        ServiceType::KineticTypography => "generate_video_script, generate_narration (audio-first timing), hyperframes_render ONLY (FULL HyperFrames feature access), merge_videos, add_audio, review_video, submit_final_answer",
        ServiceType::WhiteboardAnimation => "generate_video_script, generate_narration (audio-first timing), hyperframes_render ONLY (FULL HyperFrames feature access), merge_videos, add_audio, review_video, submit_final_answer",
        ServiceType::ManimExplainer | ServiceType::AlgorithmViz => "generate_video_script, generate_narration (audio-first timing), polyfork_search_assets (3D set pieces), hyperframes_render (FULL HyperFrames feature access — equations, algorithms, data structures, step-through animations via d3/CSS + GSAP), merge_videos, add_audio, review_video, submit_final_answer",
        ServiceType::YearInReview => "generate_video_script, generate_narration (audio-first timing), hyperframes_render (FULL HyperFrames feature access), merge_videos, add_audio, review_video, submit_final_answer",
        ServiceType::IsometricExplainer => "generate_video_script, generate_narration (audio-first timing), hyperframes_render ONLY (FULL HyperFrames feature access; CPU-safe: no GPU tools), merge_videos, add_audio, review_video, submit_final_answer",
        ServiceType::FullStack | ServiceType::ProductMockup => "generate_video_script, generate_narration (audio-first timing), polyfork_search_assets (3D set pieces), hyperframes_render (FULL HyperFrames feature access, all technical diagrams), merge_videos, add_audio, review_video, submit_final_answer",
        ServiceType::Thumbnails => "hyperframes_render (static cover frames), submit_final_answer",
        ServiceType::VoiceAudio => "generate_text_to_speech, generate_music, generate_sound_effect, adjust_volume, apply_audio_ffmpeg_filter, review_video, submit_final_answer",
        _ => "generate_video_script, generate_narration (audio-first timing), polyfork_search_assets (3D set pieces), hyperframes_render (FULL HyperFrames feature access, all math/diagrams), merge_videos, add_audio, review_video, submit_final_answer",
    };
    // Music/SFX are part of every narrative video. The agent must choose or
    // generate a bed and place cues; narration-only is a failure.
    let tool_hints = if matches!(service_type, ServiceType::Thumbnails) {
        tool_hints.to_string()
    } else if matches!(service_type, ServiceType::VoiceAudio) {
        format!(
            "{tool_hints}, generate_music (model-selected bed), generate_sound_effect (cues), adjust_volume, apply_audio_ffmpeg_filter (mix under voice)"
        )
    } else {
        format!(
            "{tool_hints}, generate_music (model-selected music bed; prompt or catalog fallback), generate_sound_effect (2-4 timed SFX at transitions), add_audio_delay (place SFX at a cue time), add_background_music (sidechain-ducked bed under narration), add_audio (final mix)"
        )
    };

    let prompt = format!(
        "You are a render-pipeline planner for the '{service}' Managed Campaign service.\n\
         Title: {title}\nBrief: {brief}\nTarget duration: {duration}s\nStyle: {style}{source}\n\n\
         Available pipeline tools: {tools}\n\n\
         HYPERFRAMES FEATURE ACCESS (owner directive Nov 13 2026): hyperframes_render\n\
         grants FULL access to EVERY HyperFrames feature for EVERY service — 50+ cinematic\n\
         VFX shaders (glitch, film grain, chromatic aberration, bloom, halftone, CRT...),\n\
         Slug GPU vector typography, d3 animated charts, 3D scene graph (glTF + PBR),\n\
         GSAP timelines, Lottie playback, audio-reactive motion, transitions, masks, CSS\n\
         perspective/parallax. CPU RENDER CONSTRAINT: this deployment's headless\n\
         Chrome has no usable GPU and WebGL/three.js/glTF/3D scene graphs render\n\
         black — plan CSS perspective/SVG/d3 depth instead, never WebGL or glTF.\n\
         The planner only ever runs for services whose model-access\n\
         flag is ON, so every planned service already has the full feature menu — flipping\n\
         a service flag ON (POST /api/admin/service-flags) needs zero re-engineering.\n\
         Pick whichever combination best serves the brief (>=3 distinct features per video).\n\
         ANTI-SLIDE LAWS (Bang-Motion-derived): every scene is one continuous world with a\n\
         persistent subject and a moving camera; scenes cut on motion (never fade-sections);\n\
         no page chrome (no corner labels/counters/timecodes/progress bars); text lives\n\
         inside the scene world, max 2 text levels, >=30px on 1080-wide; entries decelerate\n\
         in, exits accelerate out, nothing grows from zero; end card <=2s.\n\
         DIRECTOR RULES (huashu-art-motion-derived): camera language is punctuation, not\n\
         decoration — if the content itself moves, HOLD the camera; slow moves for\n\
         transitions (push/pan/pull-out), fast moves ONLY for reveals/twists/key numbers\n\
         (a handful per video, never 3 pushes in a row — push in then come back out);\n\
         shots run 2-6s with a concrete OBJECT doing a concrete ACTION in every scene\n\
         (no abstract concepts as floating icons); ONE art style + ONE palette for the\n\
         whole video (people/props drawn in the same stroke as the scenes — never a\n\
         different style per scene); NO blue-purple gradients, dark-purple starfields,\n\
         or neon cyan-purple glows (measured AI-slop tells) unless the client asks;\n\
         real material first — client screenshots/photos full-bleed, code only annotates\n\
         and moves the camera around them; ending lands on an ACTION of the hero object\n\
         (a pocket drop, a book closing, a pull-back to the whole scene), not a centered\n\
         quote card.\n\n\
         Write a concise numbered execution plan (5-9 steps) to produce this video.\n\
         Each step must be ONE line in exactly this format:\n\
         STEP <n>: <tool_name>(<key args>) -> <expected artifact>\n\n\
         Rules:\n\
         - Blender is DISABLED (no GPU): never plan blender_generate_scene_type or any blender_* step; use hyperframes_render for 3D-looking depth\n\
         - The FINAL step must yield outputs/agentic_{delivery_id}/output.mp4 (or clip URLs for clipping)\n\
         - Include a review_video QA step before submit_final_answer\n\
         - No prose, no markdown headers — ONLY the STEP lines\n",
        service = service_type.as_str(),
        title = input.title,
        brief = input.brief.chars().take(1200).collect::<String>(),
        duration = input.duration_seconds as i32,
        style = input.style,
        source = source_hint,
        tools = tool_hints,
        delivery_id = input.delivery_id,
    );

    // NIM profile override: education-post runs plan with the dedicated key.
    let edu_nim = match input.nim_profile.as_deref() {
        Some("education") => std::env::var("NVIDIA_API_KEY_EDUCATION")
            .ok()
            .filter(|k| !k.trim().is_empty())
            .map(crate::nvidia_nim_client::NvidiaNimClient::new),
        _ => None,
    };
    crate::llm_utils::generate_text_fast_with_nim(
        state.qwen_client.as_ref(),
        state.deepseek_client.as_ref(),
        state.gemini_client.as_ref(),
        edu_nim.as_ref(),
        &prompt,
    )
    .await
    .map_err(|e| e.to_string())
    .map(|t| {
        t.lines()
            .filter(|l| l.trim_start().to_uppercase().starts_with("STEP"))
            .collect::<Vec<_>>()
            .join("\n")
    })
}

/// Deterministic gate for a generated plan (owner directive Nov 12 2026: the
/// planner's output must be structurally sound BEFORE it steers a 30-minute
/// agent run — junk plans used to ship with only a warning in the logs).
fn plan_is_valid(plan: &str, service_type: ServiceType) -> bool {
    let steps: Vec<&str> = plan
        .lines()
        .filter(|l| l.trim_start().to_uppercase().starts_with("STEP"))
        .collect();
    if steps.len() < 4 || steps.len() > 12 {
        return false;
    }
    let lower = plan.to_lowercase();
    // Every narrated video service must plan a narration step.
    let narrated = !matches!(
        service_type,
        ServiceType::Clipping | ServiceType::VoiceAudio | ServiceType::Thumbnails
    );
    if narrated
        && !lower.contains("generate_narration")
        && !lower.contains("add_voiceover")
        && !lower.contains("generate_text_to_speech")
    {
        return false;
    }
    // QA step is mandatory for every service.
    if !lower.contains("review_video") {
        return false;
    }
    // The final step must produce the final artifact.
    let last = steps.last().unwrap_or(&"").to_lowercase();
    if service_type == ServiceType::Clipping {
        last.contains("clip") || last.contains("compilation")
    } else {
        last.contains("output.mp4")
    }
}

/// Deterministic canned plan built from the per-service tool chain — the
/// guaranteed-sane fallback when the LLM planner fails validation twice.
fn canned_plan(service_type: ServiceType, delivery_id: Uuid) -> String {
    let chains: &[&str] = match service_type {
        ServiceType::Clipping => &[
            "download_source_media -> source.mp4",
            "generate_clip_compilation(highlights, captions) -> clip URLs",
            "review_video(clip compilation) -> QA pass",
            "submit_final_answer(clip URLs) -> delivered clips",
        ],
        ServiceType::VoiceAudio => &[
            "generate_narration(script lines) -> audio.mp3",
            "review_video(audio levels) -> QA pass",
            "submit_final_answer(audio files) -> delivered audio",
        ],
        ServiceType::LandingPage => &[
            "extract_site_profile(source url) -> factual SiteProfile; browserbase_crawl_website -> fallback crawled facts",
            "generate_video_script(facts, brief) -> scene plan",
            "generate_narration(scene lines) -> narration.mp3 + timeline",
            "hyperframes_render(scene compositions) -> visuals.mp4",
            "add_audio(visuals, narration) -> output.mp4",
            "review_video(output.mp4) -> QA pass",
            "submit_final_answer(output.mp4) -> delivered video",
        ],
        ServiceType::Education => &[
            "browserbase_crawl_website(topic source URLs) -> researched facts",
            "vectorize_crawled_content + search_crawled_content -> grounded fact set",
            "generate_video_script(grounded facts, brief) -> scene plan",
            "generate_narration(scene lines) -> narration.mp3 + timeline",
            "hyperframes_render(scene compositions) -> visuals.mp4",
            "merge_videos(scene clips) -> merged.mp4",
            "add_audio(merged, narration) -> output.mp4",
            "review_video(output.mp4) -> QA pass",
            "submit_final_answer(output.mp4) -> delivered video",
        ],
        ServiceType::BusinessExplainer
        | ServiceType::InvestorPitch
        | ServiceType::IsometricExplainer
        | ServiceType::AnimatedInfographic
        | ServiceType::YearInReview => &[
            "generate_video_script(brief) -> scene plan",
            "generate_narration(scene lines) -> narration.mp3 + timeline",
            "hyperframes_render(scene compositions) -> visuals.mp4",
            "merge_videos(scene clips) -> merged.mp4",
            "add_audio(merged, narration) -> output.mp4",
            "review_video(output.mp4) -> QA pass",
            "submit_final_answer(output.mp4) -> delivered video",
        ],
        _ => &[
            "generate_video_script(brief) -> scene plan",
            "generate_narration(scene lines) -> narration.mp3 + timeline",
            "hyperframes_render(scene compositions) -> visuals.mp4",
            "merge_videos(scene clips) -> merged.mp4",
            "add_audio(merged, narration) -> output.mp4",
            "review_video(output.mp4) -> QA pass",
            "submit_final_answer(output.mp4) -> delivered video",
        ],
    };
    chains
        .iter()
        .enumerate()
        .map(|(i, s)| format!("STEP {}: {} (outputs/agentic_{delivery_id}/)", i + 1, s))
        .collect::<Vec<_>>()
        .join("\n")
}

// ── Targeted repair scope (QA-failure triage) ────────────────────────────────

enum RepairScope {
    /// Nothing reusable — full pipeline re-run (previous behavior).
    Full,
    /// Re-render only the flagged aspect; reuse surviving artifacts.
    Partial { instructions: String },
}

/// Claim and return notes the customer sent while the workflow was between
/// attempts. The update is atomic, so two workers cannot apply the same note.
async fn drain_pending_feedback(pool: &sqlx::PgPool, workflow_id: Uuid) -> Vec<String> {
    sqlx::query_scalar::<_, String>(
        "WITH pending AS ( \
             SELECT id, message FROM workflow_feedback \
              WHERE workflow_id = $1 AND consumed_at IS NULL \
              ORDER BY created_at \
              FOR UPDATE SKIP LOCKED \
         ) \
         UPDATE workflow_feedback f SET consumed_at = NOW() \
           FROM pending p WHERE f.id = p.id \
         RETURNING p.message",
    )
    .bind(workflow_id)
    .fetch_all(pool)
    .await
    .unwrap_or_default()
}

/// Local files the previous attempt left in its output dir — candidates for
/// reuse during partial repair. Cloud-only outputs (clipping) return empty.
fn list_local_artifacts(output_dir: &str) -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(entries) = std::fs::read_dir(output_dir) {
        for e in entries.flatten() {
            if let Ok(name) = e.file_name().into_string() {
                if name.ends_with(".mp4") || name.ends_with(".png") || name.ends_with(".wav") {
                    out.push(format!("{output_dir}/{name}"));
                }
            }
        }
    }
    out.truncate(20);
    out
}

/// One fast-chain call: given QA feedback + surviving artifacts, decide
/// full-rebuild vs targeted repair with concrete instructions.
/// Defaults to Full on any ambiguity — correctness over cost.
async fn plan_repair_scope(
    state: &Arc<AppState>,
    feedback: &str,
    artifacts: &[String],
) -> RepairScope {
    if artifacts.is_empty() {
        return RepairScope::Full;
    }
    let prompt = format!(
        "A video render failed QA review.\nFeedback: {}\n\n\
         Surviving artifacts from the attempt:\n{}\n\n\
         Can this be fixed by re-rendering ONLY part of the video and merging with\n\
         the survivors, or does it require a full rebuild?\n\
         Respond with ONLY JSON:\n\
         {{\"strategy\": \"partial\" or \"full\", \"instructions\": \"if partial: exactly what to re-render and how to merge; else empty\"}}\n",
        feedback.chars().take(800).collect::<String>(),
        artifacts.join("\n"),
    );
    match crate::llm_utils::generate_text_fast(
        state.qwen_client.as_ref(),
        state.deepseek_client.as_ref(),
        state.gemini_client.as_ref(),
        &prompt,
    )
    .await
    {
        Ok(text) => {
            // Lenient JSON extraction (same pattern as skill extraction).
            let json_text = text.trim();
            let parsed: serde_json::Value = serde_json::from_str(json_text).unwrap_or_else(|_| {
                regex::Regex::new(r"\{[^{}]*\}")
                    .ok()
                    .and_then(|re| re.find(json_text))
                    .and_then(|m| serde_json::from_str(m.as_str()).ok())
                    .unwrap_or(serde_json::json!({}))
            });
            match parsed["strategy"].as_str() {
                Some("partial") => RepairScope::Partial {
                    instructions: parsed["instructions"]
                        .as_str()
                        .unwrap_or("Re-render only the flagged segment and merge.")
                        .to_string(),
                },
                _ => RepairScope::Full,
            }
        }
        Err(_) => RepairScope::Full,
    }
}

struct LocatedOutput {
    /// The canonical output path — may be a cloud URL or a local path.
    canonical: String,
    /// A local path suitable for QA review (None if only a cloud URL exists).
    review_path: Option<String>,
}

/// Extract the output location from the agent result.
/// Returns a LocatedOutput with a canonical path (cloud URL preferred) and
/// a review path (local file for QA review).
fn is_video_url(url: &str) -> bool {
    url.contains(".mp4") || url.contains(".webm") || url.contains(".mov") || url.contains(".avi")
}

fn is_image_url(url: &str) -> bool {
    url.contains(".jpg")
        || url.contains(".jpeg")
        || url.contains(".png")
        || url.contains(".gif")
        || url.contains(".webp")
}

fn is_audio_url(url: &str) -> bool {
    url.contains(".mp3")
        || url.contains(".wav")
        || url.contains(".m4a")
        || url.contains(".aac")
        || url.contains(".ogg")
}

/// Pick the most deliverable media when an agent result mentions several URLs.
/// A video must always beat narration audio — otherwise publish_output grabs
/// the first narration.mp3 URL and fails with "NO video stream".
fn media_rank(url: &str) -> u8 {
    if is_video_url(url) {
        3
    } else if is_image_url(url) {
        2
    } else if is_audio_url(url) {
        1
    } else {
        0
    }
}

/// Evict stale files from the shared download cache. Never removes the
/// directory itself: concurrent workers may be reading another file from it.
fn cleanup_stale_downloads(max_age: std::time::Duration) {
    let Ok(entries) = std::fs::read_dir("/tmp/vs_dl") else {
        return;
    };
    let now = std::time::SystemTime::now();
    for entry in entries.flatten() {
        let expired = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| now.duration_since(t).ok())
            .map(|age| age > max_age)
            .unwrap_or(false);
        if expired {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Reject a "video" whose sampled frames are all the same luminance — the
/// failure signature seen when a HyperFrames composition rendered nothing.
/// Pick the best video actually produced by this run, ignoring whichever file
/// the model *claims* is final. Local files and registered artifacts are
/// sorted newest-first and validated (streams, duration, non-flat) before one
/// is handed to QA and publish. Returns None only when nothing usable exists.
async fn deterministic_video_output(
    output_dir: &str,
    workflow_id: uuid::Uuid,
    pool: &sqlx::PgPool,
) -> Option<LocatedOutput> {
    // The mux artifact is the canonical deliverable. add_audio has already
    // validated video+audio and uploaded it. The API finalizer runs on a
    // different disk than the worker, so scanning output_dir only finds the
    // narration there and discards the real video. Download the latest mux and
    // select it before any local scan.
    if let Ok(Some(url)) = sqlx::query_scalar::<_, String>(
        "SELECT storage_url FROM workflow_artifacts
          WHERE workflow_id = $1 AND stage = 'mux' AND storage_url IS NOT NULL
          ORDER BY updated_at DESC LIMIT 1",
    )
    .bind(workflow_id)
    .fetch_optional(pool)
    .await
    {
        let local = format!("/tmp/vs_dl/final_mux_{workflow_id}.mp4");
        let downloaded = match reqwest::get(&url).await {
            Ok(resp) if resp.status().is_success() => match resp.bytes().await {
                Ok(bytes) if bytes.len() > 50_000 => tokio::fs::write(&local, &bytes).await.is_ok(),
                _ => false,
            },
            _ => false,
        };
        if downloaded {
            if let Ok(meta) = crate::core::analyze_video(&local) {
                if meta.has_video
                    && meta.has_audio
                    && meta.duration_seconds >= 3.0
                    && flat_video_reject(&local).is_none()
                {
                    tracing::info!(
                        workflow_id = %workflow_id,
                        %url,
                        "🎯 deterministic final output selected: mux artifact"
                    );
                    let details = json!({
                        "path": &url,
                        "local_path": &local,
                        "source": "mux_artifact",
                        "duration_seconds": meta.duration_seconds,
                        "bytes": std::fs::metadata(&local).map(|m| m.len()).unwrap_or(0),
                    });
                    let _ = sqlx::query(
                        "INSERT INTO app_workflow_events (workflow_id, event_type, message, details)
                         VALUES ($1, 'output_selected', $2, $3)",
                    )
                    .bind(workflow_id)
                    .bind("Deterministic final output selected: mux artifact")
                    .bind(details)
                    .execute(pool)
                    .await;
                    return Some(LocatedOutput {
                        canonical: url,
                        review_path: Some(local),
                    });
                }
            }
        }
    }
    let mut candidates: Vec<String> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(output_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if !matches!(ext.as_str(), "mp4" | "webm" | "mov" | "mkv") {
                continue;
            }
            if std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0) < 50_000 {
                continue;
            }
            candidates.push(path.to_string_lossy().to_string());
        }
    }
    // Prefer a composed final file over an intermediate scene/clip/visual,
    // then newest-first. This prevents a stray scene with an audio track from
    // winning over the actual finished video.
    candidates.sort_by(|a, b| {
        let name_a = std::path::Path::new(a)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let name_b = std::path::Path::new(b)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let rank = |name: &str| {
            if name.contains("output") || name.contains("final") || name.contains("with_audio") {
                1
            } else {
                0
            }
        };
        let ma = std::fs::metadata(a).and_then(|m| m.modified()).ok();
        let mb = std::fs::metadata(b).and_then(|m| m.modified()).ok();
        rank(&name_b).cmp(&rank(&name_a)).then_with(|| mb.cmp(&ma))
    });

    if let Ok(rows) = sqlx::query_as::<_, (Option<String>, Option<String>)>(
        "SELECT file_path, public_url FROM generated_artifacts
          WHERE workflow_id = $1 AND kind = 'video'
          ORDER BY created_at DESC LIMIT 12",
    )
    .bind(workflow_id)
    .fetch_all(pool)
    .await
    {
        for (file_path, public_url) in rows {
            if let Some(path) = file_path {
                if std::path::Path::new(&path).exists() {
                    candidates.push(path);
                }
            }
            if let Some(url) = public_url {
                if let Some(local) = crate::cloud_storage::lookup_local_artifact(&url) {
                    candidates.push(local);
                }
            }
        }
    }

    // The narration timeline is the source of truth for the intended length.
    // Reject drafts that are far shorter/longer than the spoken script.
    let expected_duration: Option<f64> = sqlx::query_scalar(
        "SELECT (metadata->>'duration_seconds')::float8
           FROM workflow_artifacts
          WHERE workflow_id = $1 AND stage LIKE 'narration%'
          ORDER BY updated_at DESC LIMIT 1",
    )
    .bind(workflow_id)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten();

    let mut seen = std::collections::HashSet::new();
    let mut silent_fallback: Option<(String, f64)> = None;
    for path in candidates {
        if !seen.insert(path.clone()) {
            continue;
        }
        let meta = match crate::core::analyze_video(&path) {
            Ok(meta) => meta,
            Err(_) => continue,
        };
        if !meta.has_video || meta.duration_seconds < 3.0 || flat_video_reject(&path).is_some() {
            continue;
        }
        if let Some(expected) = expected_duration {
            if (meta.duration_seconds - expected).abs() > expected * 0.25 + 2.0 {
                tracing::warn!(
                    workflow_id = %workflow_id,
                    path = %path,
                    duration = meta.duration_seconds,
                    expected,
                    "deterministic selector rejected candidate with wrong duration"
                );
                continue;
            }
        }
        // A silent HyperFrames render is a valid visual track: publish_output
        // will mux the narration into it. Keep it as a fallback behind any
        // already-muxed candidate, instead of falling through to narration.mp3.
        if !meta.has_audio {
            if silent_fallback.is_none() {
                silent_fallback = Some((path, meta.duration_seconds));
            }
            continue;
        }
        tracing::info!(
            workflow_id = %workflow_id,
            "🎯 deterministic final output selected: {path}"
        );
        // Auditable decision record — inspect via the workflow events endpoint.
        let details = json!({
            "path": path,
            "duration_seconds": meta.duration_seconds,
            "expected_duration_seconds": expected_duration,
            "bytes": std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0),
        });
        let _ = sqlx::query(
            "INSERT INTO app_workflow_events (workflow_id, event_type, message, details)
             VALUES ($1, 'output_selected', $2, $3)",
        )
        .bind(workflow_id)
        .bind(format!("Deterministic final output selected: {path}"))
        .bind(details)
        .execute(pool)
        .await;
        return Some(LocatedOutput {
            canonical: path.clone(),
            review_path: Some(path),
        });
    }
    if let Some((path, duration)) = silent_fallback {
        tracing::warn!(
            workflow_id = %workflow_id,
            path = %path,
            "deterministic selector: only silent video found; publish_output will mux narration"
        );
        let details = json!({
            "path": path,
            "duration_seconds": duration,
            "expected_duration_seconds": expected_duration,
            "needs_audio_mux": true,
        });
        let _ = sqlx::query(
            "INSERT INTO app_workflow_events (workflow_id, event_type, message, details)
             VALUES ($1, 'output_selected', $2, $3)",
        )
        .bind(workflow_id)
        .bind(format!(
            "Deterministic final output selected (silent; mux narration): {path}"
        ))
        .bind(details)
        .execute(pool)
        .await;
        return Some(LocatedOutput {
            canonical: path.clone(),
            review_path: Some(path),
        });
    }
    None
}

fn flat_video_reject(path: &str) -> Option<String> {
    let output = std::process::Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-i",
            path,
            "-vf",
            "fps=2,signalstats,metadata=print:key=lavfi.signalstats.YAVG:file=-",
            "-an",
            "-f",
            "null",
            "-",
        ])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    let values: Vec<f64> = text
        .lines()
        .filter_map(|line| line.trim().strip_prefix("lavfi.signalstats.YAVG="))
        .filter_map(|v| v.parse::<f64>().ok())
        .collect();
    if values.len() < 4 {
        return None; // short clip or probe failed — other validators handle it
    }
    let min = values.iter().copied().fold(f64::INFINITY, f64::min);
    let max = values.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    if max - min < 1.0 {
        return Some(format!(
            "ARTIFACT_INVALID: final video is a flat {min:.1}-luminance frame with no changing visuals ({} sampled frames) — re-render the composition",
            values.len()
        ));
    }
    // A white-on-white (or black-on-black) render can still move grain or
    // particles, so the luma-spread check above misses it. Reuse the craft
    // readability audit (edge energy + ink coverage) as a hard publish gate.
    if let Some(msg) = crate::services::craft_qa::readability_reject(std::path::Path::new(path)) {
        return Some(msg);
    }
    None
}

/// Newest audio file in a directory (mp3/wav/m4a/aac/ogg).
fn newest_audio_in_dir(dir: &std::path::Path) -> Option<std::path::PathBuf> {
    let mut newest: Option<(std::path::PathBuf, std::time::SystemTime)> = None;
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        let p = entry.path();
        let ext = p
            .extension()
            .and_then(|x| x.to_str())
            .unwrap_or("")
            .to_lowercase();
        if !matches!(ext.as_str(), "mp3" | "wav" | "m4a" | "aac" | "ogg") {
            continue;
        }
        let modified = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        if newest.as_ref().map(|(_, t)| modified > *t).unwrap_or(true) {
            newest = Some((p, modified));
        }
    }
    newest.map(|(p, _)| p)
}

/// Pull the narration artifact recorded by generate_narration down to /tmp.
/// publish_output stages the final video in /tmp, so looking only "next to"
/// that file missed narrations in outputs/agentic_<delivery>/ — the cause of
/// the recurring "NO audio stream and no narration found next to /tmp/..." errors.
async fn fetch_narration_artifact(state: &AppState, delivery_id: Uuid) -> Option<String> {
    let url: Option<String> = sqlx::query_scalar(
        "SELECT a.storage_url
           FROM workflow_artifacts a
           JOIN deliveries d ON d.workflow_id = a.workflow_id
          WHERE d.id = $1 AND a.stage LIKE 'narration%' AND a.storage_url IS NOT NULL
          ORDER BY a.updated_at DESC
          LIMIT 1",
    )
    .bind(delivery_id)
    .fetch_optional(&state.db_pool)
    .await
    .ok()
    .flatten();

    let url = url?;
    let resp = reqwest::get(&url).await.ok()?;
    if !resp.status().is_success() {
        tracing::warn!(
            "fetch_narration_artifact: HTTP {} for {}",
            resp.status(),
            url
        );
        return None;
    }
    let bytes = resp.bytes().await.ok()?;
    if bytes.len() < 1_000 {
        tracing::warn!(
            "fetch_narration_artifact: only {} bytes from {}",
            bytes.len(),
            url
        );
        return None;
    }
    let path = format!("/tmp/narration_{}.mp3", uuid::Uuid::new_v4());
    tokio::fs::write(&path, &bytes).await.ok()?;
    Some(path)
}

fn locate_output_from_result(
    agent_result: &Result<String, String>,
    output_dir: &str,
) -> Option<LocatedOutput> {
    let text = match agent_result {
        Ok(t) => t.as_str(),
        Err(t) => t.as_str(),
    };

    tracing::debug!(len = text.len(), output_dir, "locate_output_from_result");

    let mut cloud_url: Option<String> = None;
    let mut local_path: Option<String> = None;

    for line in text.lines() {
        let trimmed = line.trim();
        // Cloud URL via "📤 Cloud URL:" or "Cloud URL:"
        if let Some(url) = trimmed
            .strip_prefix("📤 Cloud URL: ")
            .or_else(|| trimmed.strip_prefix("Cloud URL: "))
        {
            let url = url.trim().to_string();
            let should_replace = cloud_url
                .as_deref()
                .map(|current| media_rank(&url) > media_rank(current))
                .unwrap_or(true);
            if should_replace {
                cloud_url = Some(url);
            }
        }
        // Raw https:// URL
        if trimmed.starts_with("https://")
            && (trimmed.contains(".mp4")
                || trimmed.contains(".png")
                || trimmed.contains(".mp3")
                || trimmed.contains(".webm")
                || trimmed.contains(".jpg"))
        {
            let should_replace = cloud_url
                .as_deref()
                .map(|current| media_rank(trimmed) > media_rank(current))
                .unwrap_or(true);
            if should_replace {
                cloud_url = Some(trimmed.to_string());
            }
        }
        // Local file path that exists
        if trimmed.contains(output_dir)
            || trimmed.contains(".mp4")
            || trimmed.contains(".png")
            || trimmed.contains(".mp3")
            || trimmed.contains(".wav")
            || trimmed.contains(".webm")
        {
            let path = trimmed
                .trim_start_matches('`')
                .trim_end_matches('`')
                .trim_start_matches("**")
                .trim_end_matches("**")
                .trim();
            if std::path::Path::new(path).exists() {
                let should_replace = local_path
                    .as_deref()
                    .map(|current| media_rank(path) > media_rank(current))
                    .unwrap_or(true);
                if should_replace {
                    local_path = Some(path.to_string());
                }
            }
        }
    }

    // Fallback: scan output_dir only (not global outputs/ — avoids picking up stale files
    // from other deliveries). Only consider files modified within the last hour.
    if local_path.is_none() {
        let cutoff = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .and_then(|n| n.checked_sub(std::time::Duration::from_secs(3600)))
            .and_then(|past| std::time::UNIX_EPOCH.checked_add(past));
        if let Ok(entries) = std::fs::read_dir(output_dir) {
            let mut candidates: Vec<_> = entries
                .flatten()
                .filter_map(|e| {
                    let p = e.path();
                    let ext = p.extension()?.to_str()?;
                    if !matches!(
                        ext,
                        "mp4"
                            | "webm"
                            | "mov"
                            | "avi"
                            | "mkv"
                            | "png"
                            | "jpg"
                            | "jpeg"
                            | "gif"
                            | "mp3"
                            | "wav"
                            | "aac"
                    ) {
                        return None;
                    }
                    // Only accept files modified within the last hour
                    if let Some(ref cutoff) = cutoff {
                        if let Ok(meta) = std::fs::metadata(&p) {
                            if let Ok(modified) = meta.modified() {
                                if modified < *cutoff {
                                    return None;
                                }
                            }
                        }
                    }
                    let priority = if matches!(ext, "mp4" | "webm" | "mov" | "avi" | "mkv") {
                        2
                    } else if matches!(ext, "png" | "jpg" | "jpeg" | "gif") {
                        1
                    } else {
                        0
                    };
                    Some((p, priority))
                })
                .collect();
            if !candidates.is_empty() {
                candidates.sort_by(|a, b| {
                    b.1.cmp(&a.1).then_with(|| {
                        std::fs::metadata(&b.0)
                            .ok()
                            .and_then(|m| m.modified().ok())
                            .cmp(&std::fs::metadata(&a.0).ok().and_then(|m| m.modified().ok()))
                    })
                });
                if let Some((p, _)) = candidates.first() {
                    let p = p.to_string_lossy().to_string();
                    tracing::warn!(path = %p, dir = %output_dir, "locate_output_from_result found local file via dir scan");
                    local_path = Some(p);
                }
            }
        }
    }

    // Prefer cloud URL as canonical, fall back to local path
    let canonical = cloud_url.clone().or_else(|| local_path.clone())?;

    tracing::info!(
        canonical = %canonical,
        has_review_path = local_path.is_some(),
        "locate_output_from_result: found output"
    );

    Some(LocatedOutput {
        canonical,
        review_path: local_path,
    })
}

pub fn normalize_to_service_type(s: &str) -> ServiceType {
    ServiceType::from_normalized(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_service_type_from_normalized() {
        assert_eq!(
            ServiceType::from_normalized("landing_page"),
            ServiceType::LandingPage
        );
        assert_eq!(
            ServiceType::from_normalized("landing"),
            ServiceType::LandingPage
        );
        assert_eq!(
            ServiceType::from_normalized("product_mockup"),
            ServiceType::ProductMockup
        );
        assert_eq!(
            ServiceType::from_normalized("product_explainer"),
            ServiceType::ProductMockup
        );
        assert_eq!(
            ServiceType::from_normalized("thumbnails"),
            ServiceType::Thumbnails
        );
        assert_eq!(
            ServiceType::from_normalized("thumbnail"),
            ServiceType::Thumbnails
        );
        assert_eq!(
            ServiceType::from_normalized("education"),
            ServiceType::Education
        );
        assert_eq!(
            ServiceType::from_normalized("clipping"),
            ServiceType::Clipping
        );
        assert_eq!(ServiceType::from_normalized("clip"), ServiceType::Clipping);
        assert_eq!(
            ServiceType::from_normalized("youtube_clipping"),
            ServiceType::Clipping
        );
        assert_eq!(
            ServiceType::from_normalized("twitch_clipping"),
            ServiceType::Clipping
        );
        assert_eq!(
            ServiceType::from_normalized("kick_auto_clipper"),
            ServiceType::Clipping
        );
        assert_eq!(
            ServiceType::from_normalized("voice_audio"),
            ServiceType::VoiceAudio
        );
        assert_eq!(
            ServiceType::from_normalized("voice"),
            ServiceType::VoiceAudio
        );
        assert_eq!(
            ServiceType::from_normalized("podcast"),
            ServiceType::VoiceAudio
        );
        assert_eq!(
            ServiceType::from_normalized("full_stack"),
            ServiceType::FullStack
        );
        assert_eq!(
            ServiceType::from_normalized("business_explainer"),
            ServiceType::BusinessExplainer
        );
        assert_eq!(
            ServiceType::from_normalized("saas_explainer"),
            ServiceType::BusinessExplainer
        );
        assert_eq!(
            ServiceType::from_normalized("unknown"),
            ServiceType::LandingPage
        );
    }

    #[test]
    fn test_service_type_as_str() {
        assert_eq!(ServiceType::LandingPage.as_str(), "landing_page");
        assert_eq!(ServiceType::ProductMockup.as_str(), "product_mockup");
        assert_eq!(ServiceType::Thumbnails.as_str(), "thumbnails");
        assert_eq!(ServiceType::Education.as_str(), "education");
        assert_eq!(ServiceType::Clipping.as_str(), "clipping");
        assert_eq!(ServiceType::VoiceAudio.as_str(), "voice_audio");
        assert_eq!(ServiceType::FullStack.as_str(), "full_stack");
        assert_eq!(
            ServiceType::BusinessExplainer.as_str(),
            "business_explainer"
        );
        assert_eq!(ServiceType::ManimExplainer.as_str(), "manim_explainer");
        assert_eq!(
            ServiceType::WhiteboardAnimation.as_str(),
            "whiteboard_animation"
        );
        assert_eq!(
            ServiceType::KineticTypography.as_str(),
            "kinetic_typography"
        );
        assert_eq!(
            ServiceType::AnimatedInfographic.as_str(),
            "animated_infographic"
        );
        assert_eq!(ServiceType::AlgorithmViz.as_str(), "algorithm_viz");
        assert_eq!(ServiceType::InvestorPitch.as_str(), "investor_pitch");
        assert_eq!(ServiceType::YearInReview.as_str(), "year_in_review");
        assert_eq!(
            ServiceType::IsometricExplainer.as_str(),
            "isometric_explainer"
        );
    }

    #[test]
    fn test_service_type_round_trip() {
        let variants = [
            ServiceType::LandingPage,
            ServiceType::ProductMockup,
            ServiceType::Thumbnails,
            ServiceType::Education,
            ServiceType::Clipping,
            ServiceType::VoiceAudio,
            ServiceType::FullStack,
            ServiceType::BusinessExplainer,
            ServiceType::ManimExplainer,
            ServiceType::WhiteboardAnimation,
            ServiceType::KineticTypography,
            ServiceType::AnimatedInfographic,
            ServiceType::AlgorithmViz,
            ServiceType::InvestorPitch,
            ServiceType::YearInReview,
            ServiceType::IsometricExplainer,
        ];
        for v in variants {
            let s = v.as_str();
            let back = ServiceType::from_normalized(s);
            assert_eq!(
                v, back,
                "round-trip failed for {:?} -> {} -> {:?}",
                v, s, back
            );
        }
    }

    #[test]
    fn test_service_type_default_style_non_empty() {
        let variants = [
            ServiceType::LandingPage,
            ServiceType::ProductMockup,
            ServiceType::Thumbnails,
            ServiceType::Education,
            ServiceType::Clipping,
            ServiceType::VoiceAudio,
            ServiceType::FullStack,
            ServiceType::BusinessExplainer,
            ServiceType::ManimExplainer,
            ServiceType::WhiteboardAnimation,
            ServiceType::KineticTypography,
            ServiceType::AnimatedInfographic,
            ServiceType::AlgorithmViz,
            ServiceType::InvestorPitch,
            ServiceType::YearInReview,
            ServiceType::IsometricExplainer,
        ];
        for v in variants {
            let style = v.default_style();
            assert!(!style.is_empty(), "empty style for {:?}", v);
        }
    }

    #[test]
    fn test_service_type_duration_positive() {
        let variants = [
            ServiceType::LandingPage,
            ServiceType::ProductMockup,
            ServiceType::Thumbnails,
            ServiceType::Education,
            ServiceType::Clipping,
            ServiceType::VoiceAudio,
            ServiceType::FullStack,
            ServiceType::BusinessExplainer,
        ];
        for v in variants {
            let d = v.default_duration_seconds();
            assert!(d >= 0.0, "negative duration {} for {:?}", d, v);
        }
    }

    #[test]
    fn test_service_type_expects_video() {
        assert!(ServiceType::LandingPage.expects_video());
        assert!(ServiceType::ProductMockup.expects_video());
        assert!(ServiceType::Education.expects_video());
        assert!(ServiceType::Clipping.expects_video());
        assert!(ServiceType::BusinessExplainer.expects_video());
        assert!(!ServiceType::Thumbnails.expects_video());
        assert!(!ServiceType::VoiceAudio.expects_video());
        assert!(!ServiceType::FullStack.expects_video());
    }

    #[test]
    fn test_old_ugc_deleted() {
        assert!(!matches!(
            ServiceType::from_normalized("ugc"),
            ServiceType::BusinessExplainer
        ));
        assert_ne!(ServiceType::from_normalized("ugc").as_str(), "ugc");
    }
}
