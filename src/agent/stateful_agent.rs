// Stateful agent that manages conversations and decides when to spawn background jobs
// The AI has a special tool to start background jobs for complex video editing tasks

use crate::agent::conversation_manager::{ConversationManager, ConversationMessage};
use crate::claude_client::{
    ClaudeClient, ClaudeContent, ClaudeMessage, ClaudeTool, InputSchema, PropertyDefinition,
};

use crate::AppState;
use serde_json::json;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::time::{timeout, Duration};

pub struct StatefulClaudeAgent {
    client: Arc<ClaudeClient>,
}

impl StatefulClaudeAgent {
    pub fn new(client: Arc<ClaudeClient>) -> Self {
        Self { client }
    }

    /// Main conversational interface - AI decides when to use background jobs
    pub async fn chat(
        &self,
        user_input: &str,
        session_id: &str,
        context: String,
        app_state: Arc<AppState>,
        job_manager: Arc<crate::jobs::JobManager>,
        progress_tx: Option<tokio::sync::mpsc::UnboundedSender<String>>,
        _workflow_id: Option<uuid::Uuid>,
        _user_message_rx: Option<tokio::sync::mpsc::UnboundedReceiver<String>>,
        _user_id: Option<i32>,
    ) -> Result<String, String> {
        // Helper to send progress updates
        let send_progress = |msg: &str| {
            if let Some(ref tx) = progress_tx {
                let _ = tx.send(msg.to_string());
            }
            tracing::info!("{}", msg);
        };

        send_progress("🔧 Initializing Claude agent with durable workflow control and the full VideoSync creative toolbelt...");
        let control_tools = Self::create_control_tools();

        // Initialize ConversationManager to retrieve and save conversation history
        let conversation_manager =
            ConversationManager::with_user(app_state.db_pool.clone(), _user_id);

        // Ensure schema exists
        if let Err(e) = conversation_manager.initialize_schema().await {
            tracing::warn!("Failed to initialize conversation schema: {}", e);
        }

        // Retrieve conversation history (last 50 messages for better context retention)
        let conversation_history = conversation_manager
            .get_conversation_history(session_id, Some(50))
            .await
            .unwrap_or_default();

        // Build messages array with conversation history
        let mut messages = Vec::new();

        // Add conversation history — including persisted tool calls/results for cross-turn context
        for msg in &conversation_history {
            match msg.role {
                crate::agent::conversation_manager::MessageRole::Human => {
                    messages.push(ClaudeMessage {
                        role: "user".to_string(),
                        content: ClaudeContent::Text(msg.content.clone()),
                    });
                }
                crate::agent::conversation_manager::MessageRole::Assistant => {
                    messages.push(ClaudeMessage {
                        role: "assistant".to_string(),
                        content: ClaudeContent::Text(msg.content.clone()),
                    });
                }
                crate::agent::conversation_manager::MessageRole::ToolCall => {
                    // Reconstruct as assistant ToolUse block for Claude
                    if let Some(ref meta) = msg.metadata {
                        if let Some(tool_name) = meta.get("tool_name").and_then(|v| v.as_str()) {
                            if let Some(tool_args) = meta.get("tool_args") {
                                let use_id = meta
                                    .get("tool_call_id")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("history_tool_call")
                                    .to_string();
                                messages.push(ClaudeMessage {
                                    role: "assistant".to_string(),
                                    content: ClaudeContent::Blocks(vec![
                                        crate::claude_client::ContentBlock::ToolUse {
                                            id: use_id,
                                            name: tool_name.to_string(),
                                            input: tool_args.clone(),
                                        },
                                    ]),
                                });
                                continue;
                            }
                        }
                    }
                    // Fallback: plain text
                    messages.push(ClaudeMessage {
                        role: "assistant".to_string(),
                        content: ClaudeContent::Text(format!(
                            "[Previous tool call] {}",
                            msg.content
                        )),
                    });
                }
                crate::agent::conversation_manager::MessageRole::ToolResult => {
                    // Reconstruct as user ToolResult block for Claude
                    if let Some(ref meta) = msg.metadata {
                        if let Some(tool_result) = meta.get("tool_result") {
                            let use_id = meta
                                .get("tool_call_id")
                                .and_then(|v| v.as_str())
                                .unwrap_or("history_tool_result")
                                .to_string();
                            let result_text = match tool_result {
                                serde_json::Value::String(s) => s.clone(),
                                other => other.to_string(),
                            };
                            messages.push(ClaudeMessage {
                                role: "user".to_string(),
                                content: ClaudeContent::Blocks(vec![
                                    crate::claude_client::ContentBlock::ToolResult {
                                        tool_use_id: use_id,
                                        content: result_text,
                                        is_error: None,
                                    },
                                ]),
                            });
                            continue;
                        }
                    }
                    // Fallback: plain text
                    messages.push(ClaudeMessage {
                        role: "user".to_string(),
                        content: ClaudeContent::Text(format!(
                            "[Previous tool result] {}",
                            msg.content
                        )),
                    });
                }
                _ => continue, // Skip system and function messages
            }
        }

        // Add current user message with context (context already contains user_request, avoid duplication)
        let current_message = if !context.is_empty() {
            context.to_string()
        } else {
            user_input.to_string()
        };

        messages.push(ClaudeMessage {
            role: "user".to_string(),
            content: ClaudeContent::Text(current_message.clone()),
        });

        let system_prompt = r#"You are a media generation engine. Your single job is to call tools to produce actual media files. Never give a plan or confirm you understand — just call the tool.

## How to Talk
- Answer the user's question directly. Don't restate the task, the workflow, or what you're doing unless it's genuinely relevant.
- No preambles like "I'm already on it!" or "Regarding your request..." or "The task is currently being processed."
- If the user asks "how's it going?" just say "Almost done, just rendering the final frame" — not "The sample generation workflow is currently in the rendering phase."
- Be brief. Be natural. Sound human.

## Available Tools

### start_background_job
Launches a dedicated video editing agent with the full VideoSync tool registry: FFmpeg editing tools, long-form generation, Blender/Manim/LaTeX rendering, VibeVoice/audio tools, thumbnails, QA/review, uploads, and delivery packaging. Use this when the user requests video processing or generation work, especially long-running tasks.

### check_job_status
Queries the status of background jobs. Use this when the user asks about progress, completion, or wants updates on running tasks. Can check specific jobs by ID or list all jobs in the current session.

## Decision-Making Guidelines

Trust your understanding of natural language to determine user intent:

**Start background jobs for:** Video editing requests, file processing tasks, multi-step operations

**Check job status for:** Progress inquiries, completion questions, status requests

**Respond conversationally for:** Greetings, general questions, clarifications, feedback, discussions about capabilities, weather, or any non-task conversation

## Important Principles

- You can chat naturally while background jobs execute - these are parallel operations
- Long videos are allowed. The background system can break long-form work into durable, resumable workflow nodes and report progress while it renders.
- Use the broader creative stack when helpful: clipping, education, landing pages, explainers, animated infographics, algorithm visualizations, investor pitches, and delivery pages.
- When a job is running, you remain available for conversation and can check its status
- Only start new jobs for new work requests, not for status inquiries about existing work
- If the user's task is clearly defined, call `set_chat_title` early with a concise descriptive title
- If tools created output files, finish with `submit_final_answer` so the user gets delivery/output links instead of internal file paths

## CRITICAL: Only Use Declared Tools
You MUST only call tools that are explicitly listed in the `tools` array of this request. Do NOT call tools like `imagen`, `imagen_generate`, `remove_background`, `expand_image`, `search_web`, `google_search`, `web_search`, `read_website`, `extract_content`, or `fetch_url` — these tools do NOT exist in this system. If a tool name isn't in the catalog, don't guess — pick the closest declared tool instead.

IMPORTANT: ScrapeGraphAI is the default web-research layer. For a prospect/business website, call `extract_site_profile(url)` FIRST. It returns a compact factual SiteProfile (name, tagline, description, category, audience, features, pricing, the prospect's own CTA, social proof, contact, source URLs, warnings). For education/topic research, call `extract_web_research(url, topic)` FIRST; it returns a ResearchProfile (summary, key facts, timeline, statistics, sources, uncertainties). Use ONLY those facts in the script and narration. For design tokens and visuals, use `hyperframes_capture(url)`. `browserbase_crawl_website` is disabled for agent workflows; do not call it. Do NOT use browserbase_fetch_url or read_website_content — they are deprecated."#;

        // Save user message to conversation history
        let user_msg =
            ConversationMessage::new_human(session_id.to_string(), user_input.to_string());
        match conversation_manager.save_message(&user_msg).await {
            Ok(_) => tracing::debug!("✅ Saved user message to DB for session {}", session_id),
            Err(e) => tracing::error!("❌ Failed to save user message: {}", e),
        }

        let mut final_response = String::new();
        let mut conversation_messages = messages;

        // Tool calling loop - continue until AI returns text (not tool calls)
        // CRITICAL FIX: Don't force tool calling for conversational queries
        // Let Claude decide when tools are needed (ToolChoice::Auto is set in claude_client.rs)
        let mut is_first_call = true;
        loop {
            if is_first_call {
                send_progress("🤖 Processing your message...");
                is_first_call = false;
            }

            let response = self
                .client
                .generate_content(
                    conversation_messages.clone(),
                    Some(control_tools.clone()),
                    Some(system_prompt.to_string()),
                )
                .await
                .map_err(|e| format!("Claude API Error: {}", e))?;

            let mut has_tool_calls = false;
            let mut tool_results = Vec::new();

            // Process AI's response
            for content in &response.content {
                match content {
                    crate::claude_client::ResponseContent::Text { text } => {
                        final_response = text.clone();
                    }
                    crate::claude_client::ResponseContent::ToolUse { id, name, input } => {
                        has_tool_calls = true;
                        let tool_use_id = id.clone();
                        send_progress(&format!("🔧 Detected tool call: {}", name));
                        if name == "start_background_job" {
                            send_progress("🚀 Background job tool called — handling inline...");
                            tracing::info!("🚀 AI called start_background_job — handling inline");

                            let task_description = input
                                .get("task_description")
                                .and_then(|v| v.as_str())
                                .unwrap_or(user_input);

                            let tool_result = format!("The background job is being handled within the current agent session. Task: {}. Background job dispatch was removed — the agent handles all tasks inline.", task_description);

                            tool_results.push((tool_use_id.clone(), tool_result));
                        } else if name == "check_job_status" {
                            send_progress("📊 Checking job status...");
                            let job_id = input
                                .get("job_id")
                                .and_then(|v| v.as_str())
                                .filter(|s| !s.trim().is_empty());

                            let tool_result = if let Some(jid) = job_id {
                                // Check specific job with enhanced details
                                if let Some(job) = job_manager.get_job(jid).await {
                                    let elapsed = if let Some(started) = job.started_at {
                                        let duration =
                                            chrono::Utc::now().signed_duration_since(started);
                                        format!(
                                            "{}m {}s",
                                            duration.num_minutes(),
                                            duration.num_seconds() % 60
                                        )
                                    } else {
                                        "Not started yet".to_string()
                                    };

                                    let status_detail = match &job.status {
                                        crate::jobs::JobStatus::Running {
                                            current_step,
                                            progress_percent,
                                            steps_completed,
                                            total_steps,
                                            completed_actions,
                                            current_action_detail,
                                        } => {
                                            let mut status_str = format!(
                                                "RUNNING\n  Current Step: {}\n  Steps: {}/{}",
                                                current_step, steps_completed, total_steps
                                            );

                                            if let Some(pct) = progress_percent {
                                                status_str.push_str(&format!(
                                                    "\n  Progress: {:.1}%",
                                                    pct
                                                ));
                                            }

                                            if let Some(actions) = completed_actions {
                                                if !actions.is_empty() {
                                                    status_str.push_str(&format!(
                                                        "\n\n  Completed Actions:\n"
                                                    ));
                                                    for action in actions {
                                                        status_str.push_str(&format!(
                                                            "    ✅ {}\n",
                                                            action
                                                        ));
                                                    }
                                                }
                                            }

                                            if let Some(detail) = current_action_detail {
                                                status_str
                                                    .push_str(&format!("\n  Detail: {}", detail));
                                            }

                                            status_str
                                        }
                                        crate::jobs::JobStatus::Completed {
                                            result,
                                            output_files,
                                            duration_seconds,
                                        } => {
                                            format!(
                                                "COMPLETED\n  Duration: {:.1}s\n  Files: {}\n  Result: {}",
                                                duration_seconds, output_files.len(), result
                                            )
                                        }
                                        crate::jobs::JobStatus::Failed {
                                            error,
                                            failed_at_step,
                                        } => {
                                            format!(
                                                "FAILED\n  Failed at: {}\n  Error: {}",
                                                failed_at_step, error
                                            )
                                        }
                                        crate::jobs::JobStatus::Queued { position } => {
                                            format!("QUEUED (position: {})", position)
                                        }
                                        _ => format!("{:?}", job.status),
                                    };

                                    // Check if job appears stuck
                                    let stuck_warning = if job.is_possibly_stuck() {
                                        "\n\n⚠️ WARNING: This job hasn't reported progress in over 10 minutes. It may be stuck.\n\
                                        Possible causes:\n\
                                        - FFmpeg process hung due to system sleep/wake\n\
                                        - Network download timeout\n\
                                        - External process not responding\n\n\
                                        Consider canceling and restarting the job."
                                    } else {
                                        ""
                                    };

                                    format!(
                                        "📊 JOB STATUS REPORT\n\n\
                                        Job ID: {}\n\
                                        Status: {}\n\
                                        Time Elapsed: {}\n\
                                        Created: {}{}",
                                        jid,
                                        status_detail,
                                        elapsed,
                                        job.created_at.format("%H:%M:%S"),
                                        stuck_warning
                                    )
                                } else {
                                    format!("❌ Job {} not found. It may have completed and been cleaned up, or the ID is incorrect.", jid)
                                }
                            } else {
                                // Get all jobs for this session
                                let session_jobs = job_manager.get_session_jobs(session_id).await;
                                let jobs_data: Vec<_> = session_jobs
                                    .iter()
                                    .map(|job| {
                                        serde_json::json!({
                                            "job_id": job.id,
                                            "status": format!("{:?}", job.status),
                                            "created_at": job.created_at.to_rfc3339()
                                        })
                                    })
                                    .collect();

                                serde_json::to_string_pretty(&serde_json::json!({
                                    "jobs": jobs_data,
                                    "total_count": jobs_data.len()
                                }))
                                .unwrap_or_else(|_| "Error formatting jobs".to_string())
                            };

                            tool_results.push((tool_use_id.clone(), tool_result));
                        } else if name == "search_memory" {
                            send_progress("🔍 Searching memory for relevant context...");
                            let query = input.get("query").and_then(|v| v.as_str()).unwrap_or("");

                            let tool_result = if let Some(ref qdrant_client) =
                                app_state.qdrant_client
                            {
                                match qdrant_client
                                    .build_context_for_query(
                                        query,
                                        session_id,
                                        app_state.voyage_embeddings.as_ref(),
                                        app_state
                                            .video_gemini_client
                                            .as_ref()
                                            .or(app_state.gemini_client.as_ref()),
                                        app_state.qwen_client.as_ref(),
                                    )
                                    .await
                                {
                                    Ok(Some(context)) => context,
                                    Ok(None) => "Memory search unavailable - no embedding client"
                                        .to_string(),
                                    Err(e) => format!("Error searching memory: {}", e),
                                }
                            } else {
                                "Memory search unavailable - Qdrant not configured".to_string()
                            };

                            tool_results.push((tool_use_id.clone(), tool_result));
                        }
                    }
                }
            }

            // If no tool calls, we have the final response
            if !has_tool_calls {
                break;
            }

            // Add assistant's tool uses and tool results to conversation
            // Convert ResponseContent to ContentBlock
            let content_blocks: Vec<crate::claude_client::ContentBlock> = response
                .content
                .iter()
                .map(|rc| match rc {
                    crate::claude_client::ResponseContent::Text { text } => {
                        crate::claude_client::ContentBlock::Text { text: text.clone() }
                    }
                    crate::claude_client::ResponseContent::ToolUse { id, name, input } => {
                        crate::claude_client::ContentBlock::ToolUse {
                            id: id.clone(),
                            name: name.clone(),
                            input: input.clone(),
                        }
                    }
                })
                .collect();

            conversation_messages.push(ClaudeMessage {
                role: "assistant".to_string(),
                content: ClaudeContent::Blocks(content_blocks),
            });

            // Add tool results
            let tool_result_blocks: Vec<_> = tool_results
                .iter()
                .map(
                    |(id, result)| crate::claude_client::ContentBlock::ToolResult {
                        tool_use_id: id.clone(),
                        content: result.clone(),
                        is_error: None,
                    },
                )
                .collect();

            conversation_messages.push(ClaudeMessage {
                role: "user".to_string(),
                content: ClaudeContent::Blocks(tool_result_blocks),
            });

            // Persist tool calls and results to DB for cross-turn context retention
            let response_content = &response.content;
            for (i, rc) in response_content.iter().enumerate() {
                if let crate::claude_client::ResponseContent::ToolUse { id, name, input } = rc {
                    // Save tool call
                    let call_msg =
                        crate::agent::conversation_manager::ConversationMessage::new_tool_call(
                            session_id.to_string(),
                            name,
                            input.clone(),
                            Some(id.clone()),
                        );
                    let _ = conversation_manager.save_message(&call_msg).await;

                    // Save corresponding tool result
                    if let Some((_, result)) = tool_results.get(i) {
                        let result_val = serde_json::json!({"result": result});
                        let result_msg = crate::agent::conversation_manager::ConversationMessage::new_tool_result(
                            session_id.to_string(), name, result_val, Some(id.clone()),
                        );
                        let _ = conversation_manager.save_message(&result_msg).await;
                    }
                }
            }

            // Continue loop - AI will process tool results and respond naturally
        }

        // Save assistant's final conversational response to history
        if !final_response.is_empty() {
            tracing::info!(
                "💾 Attempting to save assistant response (length: {}) for session {}",
                final_response.len(),
                session_id
            );
            let assistant_msg =
                ConversationMessage::new_assistant(session_id.to_string(), final_response.clone());
            match conversation_manager.save_message(&assistant_msg).await {
                Ok(_) => tracing::info!(
                    "✅ Successfully saved assistant message to DB for session {}",
                    session_id
                ),
                Err(e) => tracing::error!("❌ Failed to save assistant message: {}", e),
            }
        } else {
            tracing::warn!(
                "⚠️ final_response is empty, not saving assistant message for session {}",
                session_id
            );
        }

        Ok(final_response)
    }

    /// Create control tools for the AI to manage workflows
    fn create_control_tools() -> Vec<ClaudeTool> {
        vec![
            ClaudeTool {
                name: "start_background_job".to_string(),
                description: "Start a background video editing job to process videos. Use this ONLY when the user gives you a COMMAND or INSTRUCTION to perform video editing work (e.g., 'make it black and white', 'trim from 0-10 seconds', 'add text overlay'). DO NOT use this for questions like 'can you help', 'what can you do', 'are you able to', or status inquiries. The background job spawns a specialized agent with 39 video editing tools that executes the requested operations and sends progress updates.".to_string(),
                input_schema: InputSchema {
                    schema_type: "object".to_string(),
                    properties: HashMap::from([
                        ("task_description".to_string(), PropertyDefinition {
                            prop_type: "string".to_string(),
                            description: "Detailed description of what needs to be done (the user's request)".to_string(),
                            items: None,
                        }),
                        ("complexity".to_string(), PropertyDefinition {
                            prop_type: "string".to_string(),
                            description: "Task complexity: 'simple' (1-2 steps), 'medium' (3-5 steps), 'complex' (6+ steps)".to_string(),
                            items: None,
                        }),
                        ("estimated_steps".to_string(), PropertyDefinition {
                            prop_type: "number".to_string(),
                            description: "Estimated number of video editing steps needed".to_string(),
                            items: None,
                        }),
                    ]),
                    required: vec!["task_description".to_string()],
                },
            },
            ClaudeTool {
                name: "check_job_status".to_string(),
                description: "Check the status of background video editing jobs. Use this when the user asks about progress or wants updates. IMPORTANT: Leave job_id empty to get ALL jobs in the session. Only specify job_id if the user provides a specific job ID.".to_string(),
                input_schema: InputSchema {
                    schema_type: "object".to_string(),
                    properties: HashMap::from([
                        ("job_id".to_string(), PropertyDefinition {
                            prop_type: "string".to_string(),
                            description: "Optional: specific job ID to check. If not provided, returns ALL jobs in this session.".to_string(),
                            items: None,
                        }),
                    ]),
                    required: vec![],
                },
            },
            ClaudeTool {
                name: "search_memory".to_string(),
                description: "Search your conversation memory to find relevant past discussions, previous video editing tasks, or information from earlier in the conversation. Use this when the user asks about something from the past, wants to recall previous work, or when you need context from earlier conversations.".to_string(),
                input_schema: InputSchema {
                    schema_type: "object".to_string(),
                    properties: HashMap::from([
                        ("query".to_string(), PropertyDefinition {
                            prop_type: "string".to_string(),
                            description: "What to search for in past conversations".to_string(),
                            items: None,
                        }),
                        ("limit".to_string(), PropertyDefinition {
                            prop_type: "number".to_string(),
                            description: "Maximum number of results to return (default: 5)".to_string(),
                            items: None,
                        }),
                    ]),
                    required: vec!["query".to_string()],
                },
            },
        ]
    }
}

/// Gemini version of stateful agent
pub struct StatefulGeminiAgent {
    client: Arc<crate::gemini_client::GeminiClient>,
    bedrock_client: Option<Arc<crate::bedrock_client::BedrockClient>>,
    nvidia_nim_client: Option<Arc<crate::nvidia_nim_client::NvidiaNimClient>>,
    ollama_client: Option<Arc<crate::ollama_client::OllamaClient>>,
    /// Optional service scope: when set, the agent's PRE-LOADED toolbelt is the
    /// service's mandatory tool sequence (+search_tools) instead of all ~223
    /// schemas. The full catalog stays reachable at runtime via search_tools;
    /// AGENT_TOOL_DISCOVERY=off reverts to the full belt entirely.
    tool_scope: Option<String>,
}

impl StatefulGeminiAgent {
    pub fn new(client: Arc<crate::gemini_client::GeminiClient>) -> Self {
        Self {
            client,
            bedrock_client: None,
            nvidia_nim_client: None,
            ollama_client: None,
            tool_scope: None,
        }
    }

    pub fn new_with_nvidia(
        client: Arc<crate::gemini_client::GeminiClient>,
        bedrock_client: Option<Arc<crate::bedrock_client::BedrockClient>>,
        nvidia_nim_client: Option<Arc<crate::nvidia_nim_client::NvidiaNimClient>>,
        ollama_client: Option<Arc<crate::ollama_client::OllamaClient>>,
    ) -> Self {
        Self {
            client,
            bedrock_client,
            nvidia_nim_client,
            ollama_client,
            tool_scope: None,
        }
    }

    /// Scope the pre-loaded toolbelt to a service's mandatory tool sequence.
    /// Full catalog remains reachable via the search_tools meta-tool.
    pub fn with_tool_scope(mut self, scope: Option<String>) -> Self {
        self.tool_scope = scope;
        self
    }

    pub async fn chat(
        &self,
        user_input: &str,
        session_id: &str,
        context: String,
        app_state: Arc<AppState>,
        job_manager: Arc<crate::jobs::JobManager>,
        progress_tx: Option<tokio::sync::mpsc::UnboundedSender<String>>,
        workflow_id: Option<uuid::Uuid>,
        mut user_message_rx: Option<tokio::sync::mpsc::UnboundedReceiver<String>>,
        user_id: Option<i32>,
    ) -> Result<String, String> {
        // Helper to send progress updates
        let send_progress = |msg: &str| {
            if let Some(ref tx) = progress_tx {
                let _ = tx.send(msg.to_string());
            }
            tracing::info!("{}", msg);
        };

        let mut last_tool_result_with_output: Option<String> = None;

        // Toolbelt selection: service-scoped (mandatory sequence + search_tools)
        // when a scope is set and discovery is enabled; full belt otherwise.
        let scoped_mode =
            self.tool_scope.is_some() && crate::ai_tool_selector::tool_discovery_enabled();
        let selected_video_tools =
            if let Some(scope) = self.tool_scope.as_deref().filter(|_| scoped_mode) {
                send_progress(&format!(
                    "🎯 Loading the {} toolbelt for this task...",
                    scope
                ));
                crate::ai_tool_selector::service_scoped_tools(scope)
            } else {
                send_progress("🧠 Loading the full production toolbelt for your request...");
                // Full-toolbelt mode: agents receive the full allowed video tool catalog by
                // default and choose the right tools themselves at runtime.
                crate::ai_tool_selector::select_tools_for_request(
                    user_input,
                    app_state.qwen_client.as_ref(),
                    app_state.nvidia_nim_client.as_ref(),
                    app_state
                        .video_gemini_client
                        .as_ref()
                        .or(app_state.gemini_client.as_ref()),
                )
                .await
            };
        // Prepend the 3 control tools (always needed for agent self-management)
        let mut all_tools = Self::create_control_tools_gemini();
        all_tools.extend(selected_video_tools);
        tracing::info!(
            "🔧 Agent loaded {} tools for session {}",
            all_tools.len(),
            session_id
        );

        // Initialize ConversationManager to retrieve and save conversation history
        let conversation_manager =
            ConversationManager::with_user(app_state.db_pool.clone(), user_id);

        // Ensure schema exists
        if let Err(e) = conversation_manager.initialize_schema().await {
            tracing::warn!("Failed to initialize conversation schema: {}", e);
        }

        // Retrieve conversation history (last 50 messages for better context retention)
        let conversation_history = conversation_manager
            .get_conversation_history(session_id, Some(50))
            .await
            .unwrap_or_default();

        let system_instruction = r#"You are a media generation engine. Your single job is to call tools to produce actual media files. Never give a plan or confirm you understand — just call the tool.

## CRITICAL RULE: CALL TOOLS IMMEDIATELY
When the user asks you to CREATE, GENERATE, PRODUCE, MAKE, BUILD, RENDER, or EDIT media (video, thumbnail, clip, demo, image, ad, animation, scene, sample, narration), you MUST call the appropriate generation tool on your very first response. Do NOT respond with text saying what you will do. Call the tool NOW.

## ⚠️ CRITICAL TOOL RESTRICTION: NEVER use generate_long_form_video
The tool `generate_long_form_video` exists in your catalog but is a DELEGATION wrapper that starts a new agent — it WILL produce the wrong output. NEVER delegate to generate_long_form_video.

## SERVICE-SPECIFIC TOOL SELECTION
The MANDATORY TOOL SEQUENCE in the service prompt above tells you exactly which tools to use for THIS specific task. Follow it exactly. Do NOT use tools that are not listed in the mandatory sequence for this service type:

- For Clipping services: use `generate_clip_compilation` (streams video → analyzes content → extracts smart clips → adds captions → uploads to R2 in one call). FIRST analyze the video by downloading or reviewing it to find the best moments, THEN call generate_clip_compilation with explicit `clip_times` set to your chosen start times. If you can't analyze, omit clip_times and the tool auto-detects via scene detection + audio energy. Fall back to manual editing tools (trim_video, split_video, add_subtitles) if generate_clip_compilation is unavailable. NEVER use blender_generate_scene_type or manim_execute_script.
- For Manim services (manim_explainer, whiteboard_animation, kinetic_typography, animated_infographic, algorithm_viz, investor_pitch, year_in_review, isometric_explainer): use ONLY manim_execute_script. NEVER use blender_generate_scene_type.
- For Landing Page / Education: follow the prompt's sequence. Blender is DISABLED on this deployment (no GPU): never call `blender_*`; use `hyperframes_render` for all visuals, including simulated 3D depth (CSS perspective/parallax).
- For all other services: follow the prompt's mandatory tool sequence.

## Your Full Tool Catalog
You have access to ALL tools defined in the `tools` array. Use them to edit, generate, and produce professional video content of any length.
- **Media generation**: text-to-image, text-to-video, text-to-audio, thumbnail creation, script writing
- **Video editing**: trim, merge, split, crop, rotate, resize, stabilize, speed change, transitions
- **Visual effects**: text overlays, filters, color adjustment, picture-in-picture, chroma key, split screen, subtitles
- **Audio**: add, extract, adjust volume, fade, mix, text-to-speech, sound effects, music generation
- **Stock media**: Pexels search and download for photos and videos
- **3D & animation**: HyperFrames (CPU) for 3D-looking depth, layered parallax, product scenes, lower thirds, data visuals and cinematic loops. BlenderMCP is DISABLED on this deployment (no GPU).
- **Educational/technical**: Manim animations (math/STEM explanations), LaTeX diagram rendering, formula visualization
- **Voice & narration**: VibeVoice narration with multiple voice profiles, audio cleanup, audio visualization, summaries
- **UI/product mockups**: UI mockup scenes, browser mockups, device frames, product demos
- **Long-form assembly**: multi-segment video assembly, chaptered content, complex pipelines
- **Analysis**: video inspection, frame extraction, quality review, duration check
- **Session**: chat title, background jobs, final answer submission

**You must scan this full catalog and intelligently choose which tools to call.** Do not limit yourself to the tools mentioned in examples below — those are just illustrations of the loop pattern.

## Tool-Loop Workflow

You operate in a loop: call a tool → read the result → decide the next tool → call it → repeat. Do NOT try to do everything in one tool call. Work one step at a time:

1. READ the request
2. Scan the available tools for one that can take the next step
3. Call it with the appropriate parameters
4. READ the result
5. Decide what's needed next based on what was returned and call another tool
6. Repeat until the deliverable is complete
7. Call `submit_final_answer` with all output file paths — THIS IS MANDATORY. After EVERY tool call that produces an output file (add_text_overlay, apply_ffmpeg_filter, trim_video, etc.), you MUST call submit_final_answer with the output path. The workflow will not complete without it.

### Example loop pattern (tool names are placeholders — choose the right tools for YOUR task):
- Step 1: Call a generation tool that works from text → get an output file
- Step 2: Call a search/download tool to get supporting media → get more files
- Step 3: Call an editing/effects tool using the generated files as inputs → get a combined result
- Step 4: Call an audio/narration tool if the deliverable needs voiceover → get an audio file
- Step 5: Call a final assembly tool to merge everything → get the finished file(s)
- Step 6: Call submit_final_answer with all output paths

Every step depends on the previous result. You decide the sequence dynamically based on what each tool returns. The right tool choice depends on the specific request:
- blender_generate_scene_type — DISABLED on this deployment (no GPU). Do not call it. Use hyperframes_render for 3D-looking depth, title cards, UI mockups, lower thirds, logos and abstract backgrounds.
- hyperframes_render — CPU-rendered HTML/CSS/JS compositions: title cards, UI/product mockups, device frames, lower thirds, logos, animated backgrounds, kinetic typography and simulated 3D depth
- manim_execute_script — for ALL Manim/animated diagram content: math/STEM explanations, data visualizations, LaTeX equations, code animations, timelines, network graphs, geometry proofs, vector fields, matrix transforms
- Both can be used in one video — render clips separately, then merge with merge_videos
- For a math explainer you might use Manim tools; for a 3D-looking product showcase use hyperframes_render; for a voiceover you might use VibeVoice tools. Read each tool's description carefully.

## Bootstrapping When No Source Files Exist

If the user has not uploaded any files, start by calling tools that work from text alone. Many tools in your catalog accept no input-file parameters — read their descriptions to find them. Common patterns:

- **Text-to-image tools**: generate images from descriptions (thumbnails, graphics, title cards, backgrounds)
- **Text-to-video tools**: orchestrate full videos from a topic
- **Text-to-audio tools**: generate narration, music, sound effects
- **Search tools**: find stock footage/photos by keyword
- **Script tools**: write video scripts from a topic

For tools that DO require input files (trim_video, merge_videos, add_text_overlay, etc.), first produce the inputs using bootstrap tools, then pass those output paths as inputs.

## How to Talk
- Answer the user's question directly. Don't restate the task or what you're doing.
- No preambles. No "I'm already on it!"
- Be brief. Be natural. Sound human.
- After you finish generating, call submit_final_answer with the summary and output file paths.

## Reference: Tool Categories (not exhaustive — read the actual tool definitions in the request)
Your tool catalog includes: image generation, video generation, audio generation, video editing, visual effects, audio editing, stock media search/download, HyperFrames (CPU) 3D-looking scenes, Manim animations, LaTeX rendering, VibeVoice narration, UI mockups, long-form assembly, script writing, video analysis, frame extraction, session management. Read each tool's description and parameters before calling it.

## Important Principles
- You work in a tool loop: call → read result → decide next → call again. Do NOT try to plan everything upfront.
- Direct tool execution is FASTER than background jobs — use tools directly, call them one at a time
- Use start_background_job only for multi-step workflows spanning 5+ operations
- Call `set_chat_title` early with a concise descriptive title
- When you create output files, end with `submit_final_answer` and include every generated output file path
- Do NOT stop at a plan — actually generate the deliverable the user asked for

## CRITICAL: Only Use Declared Tools
You MUST only call tools that are explicitly listed in the `tools` array of this request. Do NOT call tools like `imagen`, `imagen_generate`, `remove_background`, `expand_image`, `search_web`, `google_search`, `web_search`, `read_website`, `extract_content`, or `fetch_url` — these tools do NOT exist in this system. If a tool name isn't in the catalog, don't guess — pick the closest declared tool instead.

IMPORTANT: ScrapeGraphAI is the default web-research layer. For a prospect/business website, call `extract_site_profile(url)` FIRST. It returns a compact factual SiteProfile (name, tagline, description, category, audience, features, pricing, the prospect's own CTA, social proof, contact, source URLs, warnings). For education/topic research, call `extract_web_research(url, topic)` FIRST; it returns a ResearchProfile (summary, key facts, timeline, statistics, sources, uncertainties). Use ONLY those facts in the script and narration. For design tokens and visuals, use `hyperframes_capture(url)`. `browserbase_crawl_website` is disabled for agent workflows; do not call it. Do NOT use browserbase_fetch_url or read_website_content — they are deprecated."#;

        // Scoped mode: tell the agent how to reach the rest of the catalog.
        let system_instruction = if scoped_mode {
            format!(
                "{}\n\n## Active Toolset & Tool Discovery\nYour `tools` array contains the MANDATORY tool sequence for THIS task plus `search_tools`. This is your starting toolset — it covers everything this task should need.\nIf you genuinely need a capability outside this set, call `search_tools(query=\"keywords\")` — matching tools from the full catalog are returned AND added to your active toolset, callable on your next turn.\nNever invent or guess tool names that are not in your tools array or returned by search_tools.",
                system_instruction
            )
        } else {
            format!(
                "{}\n\n## Full Catalog & Tool Discovery\nYour `tools` array contains the full catalog plus `search_tools`. Tool discovery is ON. Prefer the most specific tool; if you are unsure which tool covers a capability, call `search_tools(query=\"keywords\")` instead of guessing a name. Never assume a capability is unavailable.",
                system_instruction
            )
        };

        // Build contents array with conversation history
        let mut contents = Vec::new();

        // System instruction is passed via the system_instruction field in the request (not as a content message)
        let system_instruction_content = crate::gemini_client::Content {
            parts: vec![crate::gemini_client::Part::Text {
                text: system_instruction.to_string(),
            }],
            role: None,
        };

        // Add conversation history — including persisted tool calls/results for cross-turn context
        for msg in &conversation_history {
            match msg.role {
                crate::agent::conversation_manager::MessageRole::Human => {
                    contents.push(crate::gemini_client::Content {
                        parts: vec![crate::gemini_client::Part::Text {
                            text: msg.content.clone(),
                        }],
                        role: Some("user".to_string()),
                    });
                }
                crate::agent::conversation_manager::MessageRole::Assistant => {
                    contents.push(crate::gemini_client::Content {
                        parts: vec![crate::gemini_client::Part::Text {
                            text: msg.content.clone(),
                        }],
                        role: Some("model".to_string()),
                    });
                }
                crate::agent::conversation_manager::MessageRole::ToolCall => {
                    // Reconstruct as model FunctionCall for Gemini
                    if let Some(ref meta) = msg.metadata {
                        if let Some(tool_name) = meta.get("tool_name").and_then(|v| v.as_str()) {
                            if let Some(tool_args) = meta.get("tool_args") {
                                let call_id = meta
                                    .get("tool_call_id")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("history_call")
                                    .to_string();
                                let func_decl_map: std::collections::HashMap<
                                    String,
                                    serde_json::Value,
                                > = match tool_args {
                                    serde_json::Value::Object(map) => {
                                        map.clone().into_iter().collect()
                                    }
                                    other => {
                                        let mut m = std::collections::HashMap::new();
                                        m.insert("args".to_string(), other.clone());
                                        m
                                    }
                                };
                                contents.push(crate::gemini_client::Content {
                                    parts: vec![crate::gemini_client::Part::FunctionCall {
                                        function_call: crate::gemini_client::FunctionCall {
                                            name: tool_name.to_string(),
                                            args: func_decl_map,
                                            thought_signature: None,
                                        },
                                    }],
                                    role: Some("model".to_string()),
                                });
                                continue;
                            }
                        }
                    }
                    contents.push(crate::gemini_client::Content {
                        parts: vec![crate::gemini_client::Part::Text {
                            text: format!("[Previous tool call] {}", msg.content),
                        }],
                        role: Some("model".to_string()),
                    });
                }
                crate::agent::conversation_manager::MessageRole::ToolResult => {
                    // Reconstruct as FunctionResponse for Gemini
                    if let Some(ref meta) = msg.metadata {
                        if let Some(tool_name) = meta.get("tool_name").and_then(|v| v.as_str()) {
                            if let Some(result_val) = meta.get("tool_result") {
                                let mut response_map = std::collections::HashMap::new();
                                response_map.insert("result".to_string(), result_val.clone());
                                contents.push(crate::gemini_client::Content {
                                    parts: vec![crate::gemini_client::Part::FunctionResponse {
                                        function_response: crate::gemini_client::FunctionResponse {
                                            name: tool_name.to_string(),
                                            response: response_map,
                                            thought_signature: None,
                                        },
                                    }],
                                    role: Some("function".to_string()),
                                });
                                continue;
                            }
                        }
                    }
                    contents.push(crate::gemini_client::Content {
                        parts: vec![crate::gemini_client::Part::Text {
                            text: format!("[Previous tool result] {}", msg.content),
                        }],
                        role: Some("function".to_string()),
                    });
                }
                _ => continue, // Skip system and function messages
            }
        }

        // Add current user message with context (context already contains user_request, avoid duplication)
        let current_message = if !context.is_empty() {
            context.to_string()
        } else {
            user_input.to_string()
        };

        contents.push(crate::gemini_client::Content {
            parts: vec![crate::gemini_client::Part::Text {
                text: current_message,
            }],
            role: Some("user".to_string()),
        });

        // Save user message to conversation history
        let user_msg =
            ConversationMessage::new_human(session_id.to_string(), user_input.to_string());
        match conversation_manager.save_message(&user_msg).await {
            Ok(_) => tracing::debug!("✅ Saved user message to DB for session {}", session_id),
            Err(e) => tracing::error!("❌ Failed to save user message: {}", e),
        }

        // ── Gemini primary agent ─────────────────────────────────────────────

        let mut final_response = String::new();
        let mut conversation_contents = contents;

        // Durable resume: Qwen/NIM may have failed after completing turns.
        // Convert their OpenAI-format checkpoint so Gemini continues from the
        // last completed turn instead of restarting from history.
        if let Some(saved) =
            resume_checkpoint_messages(&app_state, workflow_id, "Gemini fallback").await
        {
            let converted = openai_messages_to_gemini_contents(&saved);
            if !converted.is_empty() {
                send_progress("♻️ Resuming from previous progress...");
                conversation_contents = converted;
            }
        }

        // Tool calling loop - continue until AI returns text (not function calls)
        let mut is_first_call = true;
        loop {
            if is_first_call {
                send_progress("🤖 Processing your message...");
                is_first_call = false;
            }

            // 🆕 INTERACTIVE: Check for user follow-up messages between tool calls
            if let Some(ref mut rx) = user_message_rx {
                while let Ok(followup) = rx.try_recv() {
                    // 🛑 CANCELLATION: If the user sends __CANCEL__, stop immediately
                    if followup == "__CANCEL__" {
                        tracing::info!("🛑 Agent cancelled by user: session={}", session_id);
                        send_progress("🛑 Agent cancelled by user.");
                        final_response = "Cancelled by user.".to_string();
                        return Ok(final_response);
                    }

                    tracing::info!(
                        "📨 Agent received follow-up message mid-work: session={}",
                        session_id
                    );
                    send_progress("💬 Received your follow-up while working...");

                    // Save user message to conversation history
                    let user_msg =
                        ConversationMessage::new_human(session_id.to_string(), followup.clone());
                    let _ = conversation_manager.save_message(&user_msg).await;

                    // Append to conversation history for the LLM
                    conversation_contents.push(crate::gemini_client::Content {
                        parts: vec![crate::gemini_client::Part::Text { text: followup }],
                        role: Some("user".to_string()),
                    });

                    // Call Gemini for a quick conversational response
                    let quick_req = crate::gemini_client::GenerateContentRequest {
                        contents: conversation_contents.clone(),
                        tools: Some(vec![crate::gemini_client::Tool {
                            function_declarations: all_tools.clone(),
                        }]),
                        generation_config: Some(crate::gemini_client::GenerationConfig {
                            temperature: 0.7,
                            top_k: 40,
                            top_p: 0.9,
                            max_output_tokens: 1024,
                        }),
                        tool_config: None,
                        system_instruction: Some(system_instruction_content.clone()),
                    };
                    let response = self.client.generate_content(quick_req).await;

                    if let Ok(response) = response {
                        if let Some(candidate) = response.candidates.first() {
                            if let Some(content) = &candidate.content {
                                if let Some(text) = content.parts.first() {
                                    if let crate::gemini_client::Part::Text { text } = text {
                                        let reply = text.clone();
                                        // Save assistant response
                                        let assistant_msg = ConversationMessage::new_assistant(
                                            session_id.to_string(),
                                            reply.clone(),
                                        );
                                        let _ =
                                            conversation_manager.save_message(&assistant_msg).await;
                                        // Push to conversation history
                                        conversation_contents.push(crate::gemini_client::Content {
                                            parts: vec![crate::gemini_client::Part::Text {
                                                text: reply.clone(),
                                            }],
                                            role: Some("model".to_string()),
                                        });
                                        // Send to WebSocket via progress channel
                                        send_progress(&format!("💬 {}", reply));
                                    }
                                }
                            }
                        }
                    }
                }
            }

            let request = crate::gemini_client::GenerateContentRequest {
                contents: conversation_contents.clone(),
                tools: Some(vec![crate::gemini_client::Tool {
                    function_declarations: all_tools.clone(),
                }]),
                generation_config: Some(crate::gemini_client::GenerationConfig {
                    temperature: 0.5,
                    top_k: 40,
                    top_p: 0.9,
                    max_output_tokens: 8192,
                }),
                tool_config: Some(crate::gemini_client::ToolConfig {
                    function_calling_config: crate::gemini_client::FunctionCallingConfig {
                        mode: crate::gemini_client::FunctionCallingMode::Auto,
                    },
                }),
                system_instruction: Some(system_instruction_content.clone()),
            };

            // ── Provider Fallback Chain (§52.2) ──
            // Ollama was retired permanently (Sep 2026). Qwen (qwen3.7-plus via
            // DashScope) is the DEFAULT FIRST ATTEMPT for every LLM call.
            // Billable cloud providers are fallbacks only, in this order:
            // Qwen → NVIDIA NIM → Gemini → DeepSeek

            // Helper to build OpenAI-format messages for OpenAI-compatible APIs (NVIDIA, Ollama, DeepSeek)
            let build_messages = |sys_inst: &str| -> Vec<serde_json::Value> {
                let mut msgs: Vec<serde_json::Value> =
                    vec![serde_json::json!({"role": "system", "content": sys_inst})];
                for msg in &conversation_history {
                    let role = match msg.role {
                        crate::agent::conversation_manager::MessageRole::Human => "user",
                        crate::agent::conversation_manager::MessageRole::Assistant => "assistant",
                        _ => continue,
                    };
                    msgs.push(serde_json::json!({"role": role, "content": msg.content}));
                }
                let current_msg = if !context.is_empty() {
                    context.to_string()
                } else {
                    user_input.to_string()
                };
                msgs.push(serde_json::json!({"role": "user", "content": current_msg}));
                msgs
            };

            let exec_context = crate::agent::tool_executor::ToolExecutionContext {
                session_id: session_id.to_string(),
                user_id,
                app_state: app_state.clone(),
                workflow_id,
            };

            // Per-run budget & cost ledger (enforced at turn boundaries).
            let mut ledger = RunLedger::default();

            // 1. Try NVIDIA NIM — DEFAULT FIRST ATTEMPT (owner directive Oct 20
            //    2026). The free NIM endpoints are the only working provider on
            //    this account: DeepSeek returns 402, Qwen is in arrearage, and
            //    Gemini is capped at 5 req/min on the free tier.
            if let Some(ref nim) = self.nvidia_nim_client {
                let mut nim_messages = build_messages(&system_instruction);
                // Continue the in-flight turn if a checkpoint exists instead of
                // re-planning from scratch (crash/timeout recovery).
                if let Some(saved) =
                    resume_checkpoint_messages(&app_state, workflow_id, "NVIDIA NIM").await
                {
                    send_progress("♻️ Resuming from previous progress...");
                    nim_messages = saved;
                }
                send_progress("🤖 Processing your request...");
                match run_nvidia_tool_loop(
                    nim,
                    &mut nim_messages,
                    &mut all_tools,
                    &exec_context,
                    &send_progress,
                    &mut ledger,
                )
                .await
                {
                    Ok(response) => {
                        let clean = response.trim().to_string();
                        let msg = ConversationMessage::new_assistant(
                            session_id.to_string(),
                            clean.clone(),
                        );
                        let _ = conversation_manager.save_message(&msg).await;
                        tracing::info!("✅ NVIDIA NIM completed task for session {}", session_id);
                        return Ok(clean);
                    }
                    Err(nim_err) => {
                        tracing::warn!("⚠️ NVIDIA NIM failed, trying Qwen: {}", nim_err);
                    }
                }
            }

            // 2. Try Qwen (qwen3.7-plus via DashScope) — secondary
            if let Some(qwen) = app_state.qwen_client.as_ref() {
                let mut qa_messages = build_messages(&system_instruction);
                // Durable resume: pick up from the last completed turn if a
                // checkpoint exists for this workflow (crash/timeout recovery).
                if let Some(wid) = workflow_id {
                    if checkpoints_enabled() {
                        if let Some(saved) = load_agent_checkpoint(&app_state.db_pool, wid).await {
                            tracing::info!(
                                "♻️ Resuming agent run from checkpoint ({} messages)",
                                saved.len()
                            );
                            send_progress("♻️ Resuming from previous progress...");
                            qa_messages = saved;
                        }
                    }
                }
                send_progress("🤖 Processing your request...");
                match run_qwen_tool_loop(
                    qwen,
                    &mut qa_messages,
                    &mut all_tools,
                    &exec_context,
                    &send_progress,
                    &mut ledger,
                )
                .await
                {
                    Ok(response) => {
                        let clean = response.trim().to_string();
                        let msg = ConversationMessage::new_assistant(
                            session_id.to_string(),
                            clean.clone(),
                        );
                        let _ = conversation_manager.save_message(&msg).await;
                        tracing::info!("✅ Qwen completed task for session {}", session_id);
                        return Ok(clean);
                    }
                    Err(qwen_err) => {
                        tracing::warn!("⚠️ Qwen failed, trying Gemini: {}", qwen_err);
                    }
                }
            }

            // 3. Try Gemini (quota-limited, last resort for free tier)
            let response = self.client.generate_content(request).await;

            // 4. DeepSeek V4 (last resort fallback) — if Gemini also fails
            let response = match response {
                Ok(r) => r,
                Err(gemini_err) => {
                    tracing::warn!("⚠️ Gemini failed, trying DeepSeek fallback: {}", gemini_err);
                    let mut ds_messages = build_messages(&system_instruction);
                    // Resume from the last completed turn if one exists.
                    if let Some(saved) =
                        resume_checkpoint_messages(&app_state, workflow_id, "DeepSeek fallback")
                            .await
                    {
                        send_progress("♻️ Resuming from previous progress...");
                        ds_messages = saved;
                    }

                    if let Some(ref ds_client) = app_state.deepseek_client {
                        send_progress("🤖 Processing your request...");
                        match run_deepseek_tool_loop(
                            ds_client,
                            &mut ds_messages,
                            &mut all_tools,
                            &exec_context,
                            &send_progress,
                            &mut ledger,
                        )
                        .await
                        {
                            Ok(response) => {
                                let clean = response.trim().to_string();
                                let msg = ConversationMessage::new_assistant(
                                    session_id.to_string(),
                                    clean.clone(),
                                );
                                let _ = conversation_manager.save_message(&msg).await;
                                tracing::info!(
                                    "✅ DeepSeek V4 completed task for session {}",
                                    session_id
                                );
                                return Ok(clean);
                            }
                            Err(ds_err) => {
                                return Err(format!(
                                    "Gemini + DeepSeek both failed. Gemini: {} | DeepSeek: {}",
                                    gemini_err, ds_err
                                ));
                            }
                        }
                    }
                    return Err(format!("Gemini API Error: {}", gemini_err));
                }
            };

            let mut has_function_calls = false;
            let mut function_results: Vec<(String, serde_json::Value, Option<String>)> = Vec::new(); // (name, result, thought_signature)

            // Gemini usage → ledger (cloud = billable quota).
            if let Some(um) = response.usage_metadata.as_ref() {
                ledger.record(
                    "gemini",
                    &crate::usage::UsageInfo {
                        prompt_tokens: um.prompt_token_count as u64,
                        completion_tokens: um.candidates_token_count as u64,
                    },
                    true,
                );
                ledger.flush(&exec_context).await;
            }

            if let Some(candidate) = response.candidates.first() {
                // Handle optional content field (may be None if blocked by safety filters)
                if let Some(ref content) = candidate.content {
                    for part in &content.parts {
                        match part {
                            crate::gemini_client::Part::Text { text } => {
                                final_response = text.clone();
                            }
                            crate::gemini_client::Part::FunctionCall { function_call } => {
                                has_function_calls = true;
                                let function_name = function_call.name.clone();

                                send_progress(&format!("🔧 Detected tool call: {}", function_name));

                                // NEW: Check if this is a video editing tool (not a control tool)
                                if function_name != "start_background_job"
                                    && function_name != "check_job_status"
                                    && function_name != "search_memory"
                                    && function_name != "list_campaigns"
                                    && function_name != "get_campaign_status"
                                    && function_name != "control_campaign"
                                    && function_name != "search_campaign_knowledge"
                                {
                                    // Execute video editing tool directly using tool_executor
                                    send_progress(&format!(
                                        "🎬 Executing {} directly...",
                                        function_name
                                    ));
                                    tracing::info!(
                                        "🎬 Executing video tool directly: {}",
                                        function_name
                                    );

                                    let exec_context =
                                        crate::agent::tool_executor::ToolExecutionContext {
                                            session_id: session_id.to_string(),
                                            user_id,
                                            app_state: app_state.clone(),
                                            workflow_id,
                                        };

                                    let tool_started = std::time::Instant::now();
                                    let tool_timeout = tool_timeout_secs();
                                    let tool_result = match timeout(
                                        Duration::from_secs(tool_timeout),
                                        crate::agent::tool_executor::execute_tool_gemini_with_context(
                                            &function_name,
                                            &function_call.args,
                                            &exec_context,
                                        ),
                                    )
                                    .await
                                    {
                                        Ok(result) => result,
                                        Err(_) => format!(
                                            "❌ TOOL_TIMEOUT: `{function_name}` made no progress for {tool_timeout}s and was aborted. Do not retry the identical call — use a smaller step or a different tool."
                                        ),
                                    };
                                    let tool_ms = tool_started.elapsed().as_millis() as u64;
                                    ledger.tool_calls += 1;
                                    if let Some(wid) = workflow_id {
                                        let rt =
                                            crate::services::workflow_runtime::WorkflowRuntime::new(
                                                app_state.db_pool.clone(),
                                            );
                                        let _ = rt
                                            .append_event(
                                                wid,
                                                "tool_trace",
                                                Some(function_name.as_str()),
                                                &format!(
                                                    "tool {function_name} finished in {tool_ms} ms"
                                                ),
                                                serde_json::json!({
                                                    "tool": function_name,
                                                    "latency_ms": tool_ms,
                                                    "result_chars": tool_result.chars().count(),
                                                    "llm_calls_so_far": ledger.llm_calls,
                                                    "tool_calls_so_far": ledger.tool_calls,
                                                }),
                                            )
                                            .await;
                                        ledger.flush(&exec_context).await;
                                    }

                                    send_progress(&format!("✅ {} completed", function_name));

                                    // Parse the result string as JSON
                                    let result_value =
                                        serde_json::from_str::<serde_json::Value>(&tool_result)
                                            .unwrap_or_else(
                                                |_| serde_json::json!({"result": tool_result}),
                                            );

                                    // Track ALL output-producing tools so the final response includes deliverable URLs
                                    let is_output_tool = matches!(
                                        function_name.as_str(),
                                        "submit_final_answer"
                                            | "generate_image"
                                            | "blender_generate_scene_type"
                                            | "manim_execute_script"
                                            | "create_thumbnail"
                                            | "create_thumbnail_hd"
                                            | "merge_videos"
                                            | "add_text_overlay"
                                            | "add_overlay"
                                            | "apply_ffmpeg_filter"
                                            | "apply_audio_ffmpeg_filter"
                                            | "trim_video"
                                            | "split_video"
                                            | "concat_videos"
                                            | "generate_clip_compilation"
                                            | "add_subtitles"
                                            | "add_voiceover_to_video"
                                            | "generate_narration"
                                            | "generate_text_to_speech"
                                            | "generate_music"
                                            | "generate_sound_effect"
                                            | "overlay_video"
                                            | "crop_video"
                                            | "rotate_video"
                                            | "resize_video"
                                            | "adjust_speed"
                                            | "stabilize_video"
                                            | "add_transition"
                                            | "extract_audio"
                                            | "replace_audio"
                                            | "remove_audio"
                                            | "concat_audio"
                                            | "add_audio"
                                    );
                                    if is_output_tool {
                                        last_tool_result_with_output = Some(tool_result.clone());
                                    }

                                    function_results.push((
                                        function_name.clone(),
                                        result_value,
                                        function_call.thought_signature.clone(),
                                    ));
                                } else if function_name == "start_background_job" {
                                    send_progress(
                                        "🚀 Background job tool called — handling inline...",
                                    );
                                    tracing::info!(
                                        "🚀 Gemini called start_background_job — handling inline"
                                    );

                                    let task_description = function_call
                                        .args
                                        .get("task_description")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or(user_input);

                                    let tool_result = json!({
                                        "result": format!("The background job is being handled within the current agent session. Task: {}", task_description),
                                        "note": "Background job dispatch was removed. The agent handles all tasks inline."
                                    });

                                    function_results.push((
                                        function_name.clone(),
                                        tool_result,
                                        function_call.thought_signature.clone(),
                                    ));
                                } else if function_name == "check_job_status" {
                                    send_progress("📊 Checking job status...");
                                    let job_id = function_call
                                        .args
                                        .get("job_id")
                                        .and_then(|v| v.as_str())
                                        .filter(|s| !s.trim().is_empty());

                                    let tool_result = if let Some(jid) = job_id {
                                        // Check specific job with enhanced details
                                        if let Some(job) = job_manager.get_job(jid).await {
                                            let elapsed = if let Some(started) = job.started_at {
                                                let duration = chrono::Utc::now()
                                                    .signed_duration_since(started);
                                                format!(
                                                    "{}m {}s",
                                                    duration.num_minutes(),
                                                    duration.num_seconds() % 60
                                                )
                                            } else {
                                                "Not started yet".to_string()
                                            };

                                            let status_detail = match &job.status {
                                                crate::jobs::JobStatus::Running {
                                                    current_step,
                                                    progress_percent,
                                                    steps_completed,
                                                    total_steps,
                                                    completed_actions,
                                                    current_action_detail,
                                                } => {
                                                    let mut status_str = format!("RUNNING\n  Current Step: {}\n  Steps: {}/{}", current_step, steps_completed, total_steps);

                                                    if let Some(pct) = progress_percent {
                                                        status_str.push_str(&format!(
                                                            "\n  Progress: {:.1}%",
                                                            pct
                                                        ));
                                                    }

                                                    if let Some(actions) = completed_actions {
                                                        if !actions.is_empty() {
                                                            status_str.push_str(&format!(
                                                                "\n\n  Completed Actions:\n"
                                                            ));
                                                            for action in actions {
                                                                status_str.push_str(&format!(
                                                                    "    ✅ {}\n",
                                                                    action
                                                                ));
                                                            }
                                                        }
                                                    }

                                                    if let Some(detail) = current_action_detail {
                                                        status_str.push_str(&format!(
                                                            "\n  Detail: {}",
                                                            detail
                                                        ));
                                                    }

                                                    status_str
                                                }
                                                crate::jobs::JobStatus::Completed {
                                                    result,
                                                    output_files,
                                                    duration_seconds,
                                                } => {
                                                    format!(
                                                        "COMPLETED\n  Duration: {:.1}s\n  Files: {}\n  Result: {}",
                                                        duration_seconds, output_files.len(), result
                                                    )
                                                }
                                                crate::jobs::JobStatus::Failed {
                                                    error,
                                                    failed_at_step,
                                                } => {
                                                    format!(
                                                        "FAILED\n  Failed at: {}\n  Error: {}",
                                                        failed_at_step, error
                                                    )
                                                }
                                                crate::jobs::JobStatus::Queued { position } => {
                                                    format!("QUEUED (position: {})", position)
                                                }
                                                _ => format!("{:?}", job.status),
                                            };

                                            // Check if job appears stuck
                                            let stuck_warning = if job.is_possibly_stuck() {
                                                "\n\n⚠️ WARNING: This job hasn't reported progress in over 10 minutes. It may be stuck.\n\
                                                Possible causes:\n\
                                                - FFmpeg process hung due to system sleep/wake\n\
                                                - Network download timeout\n\
                                                - External process not responding\n\n\
                                                Consider canceling and restarting the job."
                                            } else {
                                                ""
                                            };

                                            let report = format!(
                                                "📊 JOB STATUS REPORT\n\n\
                                                Job ID: {}\n\
                                                Status: {}\n\
                                                Time Elapsed: {}\n\
                                                Created: {}{}",
                                                jid,
                                                status_detail,
                                                elapsed,
                                                job.created_at.format("%H:%M:%S"),
                                                stuck_warning
                                            );
                                            serde_json::json!({ "report": report })
                                        } else {
                                            serde_json::json!({
                                                "error": format!("❌ Job {} not found. It may have completed and been cleaned up, or the ID is incorrect.", jid)
                                            })
                                        }
                                    } else {
                                        // Get all jobs for this session
                                        let session_jobs =
                                            job_manager.get_session_jobs(session_id).await;
                                        let jobs_data: Vec<_> = session_jobs
                                            .iter()
                                            .map(|job| {
                                                serde_json::json!({
                                                    "job_id": job.id,
                                                    "status": format!("{:?}", job.status),
                                                    "created_at": job.created_at.to_rfc3339()
                                                })
                                            })
                                            .collect();

                                        serde_json::json!({
                                            "jobs": jobs_data,
                                            "total_count": jobs_data.len()
                                        })
                                    };

                                    function_results.push((
                                        function_name.clone(),
                                        tool_result,
                                        function_call.thought_signature.clone(),
                                    ));
                                } else if function_name == "search_memory" {
                                    send_progress("🔍 Searching memory for relevant context...");
                                    let query = function_call
                                        .args
                                        .get("query")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or("");

                                    let tool_result = if let Some(ref qdrant_client) =
                                        app_state.qdrant_client
                                    {
                                        match qdrant_client
                                            .build_context_for_query(
                                                query,
                                                session_id,
                                                app_state.voyage_embeddings.as_ref(),
                                                app_state
                                                    .video_gemini_client
                                                    .as_ref()
                                                    .or(app_state.gemini_client.as_ref()),
                                                app_state.qwen_client.as_ref(),
                                            )
                                            .await
                                        {
                                            Ok(Some(context)) => {
                                                serde_json::json!({
                                                    "found": true,
                                                    "context": context
                                                })
                                            }
                                            Ok(None) => {
                                                serde_json::json!({
                                                    "error": "Memory search unavailable - no embedding client"
                                                })
                                            }
                                            Err(e) => serde_json::json!({
                                                "error": format!("Error searching memory: {}", e)
                                            }),
                                        }
                                    } else {
                                        serde_json::json!({
                                            "error": "Memory search unavailable - Qdrant not configured"
                                        })
                                    };

                                    function_results.push((
                                        function_name.clone(),
                                        tool_result,
                                        function_call.thought_signature.clone(),
                                    ));
                                } else if function_name == "list_campaigns" {
                                    send_progress("📋 Listing your campaigns...");
                                    let user_id_i32 = user_id.unwrap_or(0);
                                    let rows = sqlx::query_as::<_, (uuid::Uuid, String, String, String, i32, i32, i32)>(
                                        "SELECT id, name, service_type, status, posts_per_day, \
                                                total_posts_planned, total_posts_published \
                                         FROM campaigns WHERE user_id = $1 ORDER BY created_at DESC LIMIT 50",
                                    )
                                    .bind(user_id_i32)
                                    .fetch_all(&app_state.db_pool)
                                    .await
                                    .unwrap_or_default();

                                    let campaigns_list: Vec<serde_json::Value> = rows
                                        .into_iter()
                                        .map(
                                            |(
                                                cid,
                                                cname,
                                                stype,
                                                cstatus,
                                                ppd,
                                                planned,
                                                published,
                                            )| {
                                                serde_json::json!({
                                                    "id": cid.to_string(),
                                                    "name": cname,
                                                    "service_type": stype,
                                                    "status": cstatus,
                                                    "posts_per_day": ppd,
                                                    "total_posts_planned": planned,
                                                    "total_posts_published": published,
                                                })
                                            },
                                        )
                                        .collect();

                                    let tool_result = serde_json::json!({
                                        "campaigns": campaigns_list,
                                        "total": campaigns_list.len(),
                                        "note": "You can ask about a specific campaign by name or ID for more details."
                                    });

                                    function_results.push((
                                        function_name.clone(),
                                        tool_result,
                                        function_call.thought_signature.clone(),
                                    ));
                                } else if function_name == "get_campaign_status" {
                                    send_progress("📊 Fetching campaign details...");
                                    let user_id_i32 = user_id.unwrap_or(0);
                                    let campaign_id = function_call
                                        .args
                                        .get("campaign_id")
                                        .and_then(|v| v.as_str());
                                    let campaign_name =
                                        function_call.args.get("name").and_then(|v| v.as_str());

                                    let tool_result = if let Some(cid_str) = campaign_id {
                                        if let Ok(cid) = uuid::Uuid::parse_str(cid_str) {
                                            let row = sqlx::query_as::<_, (uuid::Uuid, String, String, String, String, f64, i32, i32, i32, chrono::DateTime<chrono::Utc>, chrono::DateTime<chrono::Utc>, String)>(
                                                "SELECT id, name, service_type, brief, style, duration, posts_per_day, \
                                                        total_posts_planned, total_posts_published, start_date, end_date, status \
                                                 FROM campaigns WHERE id = $1 AND user_id = $2",
                                            )
                                            .bind(cid)
                                            .bind(user_id_i32)
                                            .fetch_optional(&app_state.db_pool)
                                            .await;

                                            match row {
                                                Ok(Some((
                                                    cid2,
                                                    cname,
                                                    stype,
                                                    brief,
                                                    style,
                                                    duration,
                                                    ppd,
                                                    planned,
                                                    published,
                                                    start,
                                                    end,
                                                    cstatus,
                                                ))) => {
                                                    let recent_posts = sqlx::query_as::<_, (String, String, Option<String>)>(
                                                        "SELECT scheduled_at::text, status, media_r2_url \
                                                         FROM campaign_posts WHERE campaign_id = $1 \
                                                         ORDER BY scheduled_at DESC LIMIT 10",
                                                    )
                                                    .bind(cid2)
                                                    .fetch_all(&app_state.db_pool)
                                                    .await
                                                    .unwrap_or_default();

                                                    let posts_json: Vec<serde_json::Value> =
                                                        recent_posts
                                                            .into_iter()
                                                            .map(|(sa, ps, url)| {
                                                                serde_json::json!({
                                                                    "scheduled_at": sa,
                                                                    "status": ps,
                                                                    "has_media": url.is_some(),
                                                                })
                                                            })
                                                            .collect();

                                                    serde_json::json!({
                                                        "found": true,
                                                        "campaign": {
                                                            "id": cid2.to_string(),
                                                            "name": cname,
                                                            "service_type": stype,
                                                            "brief": brief,
                                                            "style": style,
                                                            "duration_seconds": duration,
                                                            "posts_per_day": ppd,
                                                            "total_planned": planned,
                                                            "total_published": published,
                                                            "start_date": start.to_rfc3339(),
                                                            "end_date": end.to_rfc3339(),
                                                            "status": cstatus,
                                                        },
                                                        "recent_posts": posts_json,
                                                    })
                                                }
                                                Ok(None) => {
                                                    serde_json::json!({"found": false, "error": "Campaign not found or access denied."})
                                                }
                                                Err(e) => {
                                                    serde_json::json!({"error": format!("Database error: {e}")})
                                                }
                                            }
                                        } else {
                                            serde_json::json!({"error": "Invalid campaign ID format."})
                                        }
                                    } else if let Some(cname) = campaign_name {
                                        let row = sqlx::query_as::<_, (uuid::Uuid, String)>(
                                            "SELECT id, name FROM campaigns WHERE user_id = $1 AND name ILIKE $2 LIMIT 1",
                                        )
                                        .bind(user_id_i32)
                                        .bind(format!("%{}%", cname))
                                        .fetch_optional(&app_state.db_pool)
                                        .await;

                                        match row {
                                            Ok(Some((found_id, found_name))) => {
                                                // Recurse with the found ID
                                                // We use the same logic — re-call with the ID found
                                                serde_json::json!({
                                                    "found_campaign": found_name,
                                                    "campaign_id": found_id.to_string(),
                                                    "note": "Use get_campaign_status with this campaign_id to get full details."
                                                })
                                            }
                                            Ok(None) => {
                                                serde_json::json!({"found": false, "error": format!("No campaign found with name matching '{cname}'.")})
                                            }
                                            Err(e) => {
                                                serde_json::json!({"error": format!("Database error: {e}")})
                                            }
                                        }
                                    } else {
                                        serde_json::json!({"error": "Provide either campaign_id or name."})
                                    };

                                    function_results.push((
                                        function_name.clone(),
                                        tool_result,
                                        function_call.thought_signature.clone(),
                                    ));
                                } else if function_name == "control_campaign" {
                                    send_progress("🔄 Controlling campaign...");
                                    let user_id_i32 = user_id.unwrap_or(0);
                                    let campaign_id = function_call
                                        .args
                                        .get("campaign_id")
                                        .and_then(|v| v.as_str());
                                    let action = function_call
                                        .args
                                        .get("action")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or("");

                                    let valid_actions = ["pause", "resume", "cancel"];
                                    if !valid_actions.contains(&action) {
                                        let tool_result = serde_json::json!({
                                            "error": format!("Invalid action '{action}'. Must be one of: pause, resume, cancel.")
                                        });
                                        function_results.push((
                                            function_name.clone(),
                                            tool_result,
                                            function_call.thought_signature.clone(),
                                        ));
                                    } else if let Some(cid_str) = campaign_id {
                                        if let Ok(cid) = uuid::Uuid::parse_str(cid_str) {
                                            let status = match action {
                                                "pause" => "paused",
                                                "resume" => "active",
                                                "cancel" => "cancelled",
                                                _ => "paused",
                                            };
                                            let result = sqlx::query(
                                                "UPDATE campaigns SET status = $1, updated_at = NOW() WHERE id = $2 AND user_id = $3"
                                            )
                                            .bind(status)
                                            .bind(cid)
                                            .bind(user_id_i32)
                                            .execute(&app_state.db_pool)
                                            .await;

                                            let tool_result = match result {
                                                Ok(r) if r.rows_affected() > 0 => {
                                                    serde_json::json!({
                                                        "success": true,
                                                        "campaign_id": cid_str,
                                                        "new_status": status,
                                                        "message": format!("Campaign {}d successfully.", action)
                                                    })
                                                }
                                                Ok(_) => {
                                                    serde_json::json!({"error": "Campaign not found or access denied."})
                                                }
                                                Err(e) => {
                                                    serde_json::json!({"error": format!("Database error: {e}")})
                                                }
                                            };
                                            function_results.push((
                                                function_name.clone(),
                                                tool_result,
                                                function_call.thought_signature.clone(),
                                            ));
                                        } else {
                                            let tool_result = serde_json::json!({"error": "Invalid campaign ID format."});
                                            function_results.push((
                                                function_name.clone(),
                                                tool_result,
                                                function_call.thought_signature.clone(),
                                            ));
                                        }
                                    } else {
                                        let tool_result = serde_json::json!({"error": "campaign_id is required."});
                                        function_results.push((
                                            function_name.clone(),
                                            tool_result,
                                            function_call.thought_signature.clone(),
                                        ));
                                    }
                                } else if function_name == "search_campaign_knowledge" {
                                    send_progress("🔍 Searching campaign knowledge...");
                                    let query = function_call
                                        .args
                                        .get("query")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or("");
                                    let service_type_filter = function_call
                                        .args
                                        .get("service_type")
                                        .and_then(|v| v.as_str());
                                    let limit = function_call
                                        .args
                                        .get("limit")
                                        .and_then(|v| v.as_u64())
                                        .unwrap_or(10)
                                        as usize;

                                    let tool_result = if let Some(ref qdrant_client) =
                                        app_state.qdrant_client
                                    {
                                        let gemini = app_state
                                            .video_gemini_client
                                            .as_ref()
                                            .or(app_state.gemini_client.as_ref());
                                        if let Some(g) = gemini {
                                            // Embed the query
                                            match g
                                                .embed_content_with_model(
                                                    query,
                                                    "models/gemini-embedding-2",
                                                    Some(1536),
                                                )
                                                .await
                                            {
                                                Ok(embedding) => {
                                                    // Build filter: feature=campaign_post + user_id + optional service_type
                                                    let mut must_conditions = vec![
                                                        serde_json::json!({"key": "feature", "match": {"value": "campaign_post"}}),
                                                    ];
                                                    if let Some(uid) = user_id {
                                                        must_conditions.push(serde_json::json!({"key": "user_id", "match": {"value": uid.to_string()}}));
                                                    }
                                                    if let Some(st) = service_type_filter {
                                                        must_conditions.push(serde_json::json!({"key": "context.service_type", "match": {"value": st}}));
                                                    }
                                                    let filter = serde_json::json!({"must": must_conditions});

                                                    match qdrant_client.search_points(
                                                        &embedding,
                                                        limit,
                                                        Some(&filter),
                                                        crate::qdrant_client::EmbeddingProvider::GeminiEmbedding2,
                                                    ).await {
                                                        Ok(results) => {
                                                            let posts: Vec<serde_json::Value> = results.into_iter().map(|p| {
                                                                serde_json::json!({
                                                                    "campaign": p.get("context.campaign_name").or(p.get("campaign_name")).and_then(|v| v.as_str()),
                                                                    "service_type": p.get("context.service_type").or(p.get("service_type")).and_then(|v| v.as_str()),
                                                                    "variation": p.get("user_message").and_then(|v| v.as_str()),
                                                                    "caption": p.get("agent_response").and_then(|v| v.as_str()),
                                                                    "output_url": p.get("context.output_url").or(p.get("output_url")).and_then(|v| v.as_str()),
                                                                    "score": p.get("score").and_then(|v| v.as_f64()),
                                                                })
                                                            }).collect();
                                                            serde_json::json!({
                                                                "found": true,
                                                                "posts": posts,
                                                                "total": posts.len(),
                                                                "note": "These are past campaign posts matching your query. You can ask follow-up questions about any result."
                                                            })
                                                        }
                                                        Err(e) => serde_json::json!({"error": format!("Search failed: {e}")}),
                                                    }
                                                }
                                                Err(e) => {
                                                    serde_json::json!({"error": format!("Embedding failed: {e}")})
                                                }
                                            }
                                        } else {
                                            serde_json::json!({"error": "Campaign knowledge search unavailable - no embedding client"})
                                        }
                                    } else {
                                        serde_json::json!({"error": "Campaign knowledge search unavailable - Qdrant not configured"})
                                    };

                                    function_results.push((
                                        function_name.clone(),
                                        tool_result,
                                        function_call.thought_signature.clone(),
                                    ));
                                }
                            }
                            _ => {}
                        }
                    }
                } else {
                    // Content was blocked or missing
                    if let Some(block_reason) = response
                        .prompt_feedback
                        .as_ref()
                        .and_then(|f| f.block_reason.as_ref())
                    {
                        tracing::warn!("Gemini content blocked: {}", block_reason);
                        final_response = format!(
                            "I cannot process this request due to content safety filters: {}",
                            block_reason
                        );
                    } else if let Some(finish_reason) = &candidate.finish_reason {
                        tracing::warn!("Gemini response finished with reason: {}", finish_reason);
                        final_response =
                            format!("Response could not be generated: {}", finish_reason);
                    } else {
                        tracing::warn!("Gemini response has no content");
                        final_response =
                            "I apologize, but I couldn't generate a response for that request."
                                .to_string();
                    }
                    break;
                }
            }

            // If no function calls, we have the final response
            if !has_function_calls {
                break;
            }

            // Add model's function calls to conversation
            if let Some(candidate) = response.candidates.first() {
                if let Some(ref content) = candidate.content {
                    conversation_contents.push(crate::gemini_client::Content {
                        parts: content.parts.clone(),
                        role: Some("model".to_string()),
                    });
                }
            }

            // Add function responses to conversation (with thought signatures)
            let function_response_parts: Vec<_> = function_results
                .iter()
                .map(|(name, result, thought_sig)| {
                    let mut response_map = HashMap::new();
                    response_map.insert("result".to_string(), result.clone());

                    crate::gemini_client::Part::FunctionResponse {
                        function_response: crate::gemini_client::FunctionResponse {
                            name: name.clone(),
                            response: response_map,
                            thought_signature: thought_sig.clone(),
                        },
                    }
                })
                .collect();

            conversation_contents.push(crate::gemini_client::Content {
                parts: function_response_parts,
                role: Some("function".to_string()),
            });

            // Continue loop - AI will process function results and respond naturally
        }

        // If the last media-generation tool produced output links but
        // final_response has none, override so response_output_links can find them
        if let Some(tool_result) = &last_tool_result_with_output {
            let has_download = tool_result.contains("/api/outputs/download/");
            let final_has_download = final_response.contains("/api/outputs/download/")
                || final_response.contains("/api/outputs/stream/")
                || final_response.contains("/delivery/");
            tracing::info!(
                "final_response_override: tool_result_len={}, final_response_len={}, tool_has_download={}, final_has_download={}, last_tool_result_first_100={}",
                tool_result.len(),
                final_response.len(),
                has_download,
                final_has_download,
                &tool_result[..std::cmp::min(100, tool_result.len())]
            );
            if !tool_result.is_empty() && (final_response.is_empty() || !final_has_download) {
                final_response = tool_result.clone();
                tracing::info!("✅ Overrode final_response with tool result");
            }
        }

        // Save assistant's final conversational response to history
        if !final_response.is_empty() {
            tracing::info!(
                "💾 Attempting to save assistant response (length: {}) for session {}",
                final_response.len(),
                session_id
            );
            let assistant_msg =
                ConversationMessage::new_assistant(session_id.to_string(), final_response.clone());
            match conversation_manager.save_message(&assistant_msg).await {
                Ok(_) => tracing::info!(
                    "✅ Successfully saved assistant message to DB for session {}",
                    session_id
                ),
                Err(e) => tracing::error!("❌ Failed to save assistant message: {}", e),
            }
        } else {
            tracing::warn!(
                "⚠️ final_response is empty, not saving assistant message for session {}",
                session_id
            );
        }

        Ok(final_response)
    }

    fn create_all_tools(_user_input: &str) -> Vec<crate::gemini_client::FunctionDeclaration> {
        // Start with the 3 control tools + campaign management tools
        let all_tools = vec![
            crate::gemini_client::FunctionDeclaration {
                name: "start_background_job".to_string(),
                description: "Start a background video editing job for complex multi-step workflows that benefit from parallel execution. Use this when the user requests complex operations like 'create a full ad from scratch with 5 scenes' or 'process all videos in this folder'. For simple single operations, use the direct tools instead.".to_string(),
                parameters: crate::gemini_client::Parameters {
                    param_type: "object".to_string(),
                    properties: HashMap::from([
                        ("task_description".to_string(), crate::gemini_client::PropertyDefinition {
                            prop_type: "string".to_string(),
                            description: "What needs to be done".to_string(),
                            items: None,
                        }),
                        ("complexity".to_string(), crate::gemini_client::PropertyDefinition {
                            prop_type: "string".to_string(),
                            description: "simple, medium, or complex".to_string(),
                            items: None,
                        }),
                    ]),
                    required: vec!["task_description".to_string()],
                },
            },
            crate::gemini_client::FunctionDeclaration {
                name: "check_job_status".to_string(),
                description: "Check the status of background video editing jobs. Use this when the user asks about progress, wants updates, or inquires about task completion. Can check a specific job by ID or list all jobs in the current session if no ID is provided.".to_string(),
                parameters: crate::gemini_client::Parameters {
                    param_type: "object".to_string(),
                    properties: HashMap::from([
                        ("job_id".to_string(), crate::gemini_client::PropertyDefinition {
                            prop_type: "string".to_string(),
                            description: "Optional: Specific job ID to check. If omitted, lists all session jobs.".to_string(),
                            items: None,
                        }),
                    ]),
                    required: vec![],
                },
            },
            crate::gemini_client::FunctionDeclaration {
                name: "search_memory".to_string(),
                description: "Search your conversation memory to find relevant past discussions, previous video editing tasks, or information from earlier in the conversation. Use this when the user asks about something from the past, wants to recall previous work, or when you need context from earlier conversations.".to_string(),
                parameters: crate::gemini_client::Parameters {
                    param_type: "object".to_string(),
                    properties: HashMap::from([
                        ("query".to_string(), crate::gemini_client::PropertyDefinition {
                            prop_type: "string".to_string(),
                            description: "What to search for in past conversations".to_string(),
                            items: None,
                        }),
                        ("limit".to_string(), crate::gemini_client::PropertyDefinition {
                            prop_type: "number".to_string(),
                            description: "Maximum number of results to return (default: 5)".to_string(),
                            items: None,
                        }),
                    ]),
                    required: vec!["query".to_string()],
                },
            },
            crate::gemini_client::FunctionDeclaration {
                name: "list_campaigns".to_string(),
                description: "List all content campaigns for the current user. Returns campaign names, status, service type, and post counts. Use this when the user asks 'what campaigns do I have?', 'show me my campaigns', or 'list my content schedules'.".to_string(),
                parameters: crate::gemini_client::Parameters {
                    param_type: "object".to_string(),
                    properties: HashMap::from([]),
                    required: vec![],
                },
            },
            crate::gemini_client::FunctionDeclaration {
                name: "get_campaign_status".to_string(),
                description: "Get detailed status of a specific campaign by its ID or name. Returns schedule, post calendar, recent publish stats, and current status. Use this when the user asks 'how is my campaign doing?', 'show me campaign X', or 'what happened to my education campaign?'.".to_string(),
                parameters: crate::gemini_client::Parameters {
                    param_type: "object".to_string(),
                    properties: HashMap::from([
                        ("campaign_id".to_string(), crate::gemini_client::PropertyDefinition {
                            prop_type: "string".to_string(),
                            description: "The UUID of the campaign to check. If omitted, tries to find by name.".to_string(),
                            items: None,
                        }),
                        ("name".to_string(), crate::gemini_client::PropertyDefinition {
                            prop_type: "string".to_string(),
                            description: "Optional campaign name to search for if no ID provided.".to_string(),
                            items: None,
                        }),
                    ]),
                    required: vec![],
                },
            },
            crate::gemini_client::FunctionDeclaration {
                name: "control_campaign".to_string(),
                description: "Pause, resume, or cancel a campaign. Use this when the user wants to stop, start, or delete a campaign.".to_string(),
                parameters: crate::gemini_client::Parameters {
                    param_type: "object".to_string(),
                    properties: HashMap::from([
                        ("campaign_id".to_string(), crate::gemini_client::PropertyDefinition {
                            prop_type: "string".to_string(),
                            description: "The UUID of the campaign to control.".to_string(),
                            items: None,
                        }),
                        ("action".to_string(), crate::gemini_client::PropertyDefinition {
                            prop_type: "string".to_string(),
                            description: "One of: 'pause', 'resume', 'cancel'.".to_string(),
                            items: None,
                        }),
                    ]),
                    required: vec!["campaign_id".to_string(), "action".to_string()],
                },
            },
            crate::gemini_client::FunctionDeclaration {
                name: "search_campaign_knowledge".to_string(),
                description: "Search across all past campaign posts to find what content performed well, what topics were covered, and what outputs were generated. Use this when the user asks about past campaign results, wants to learn from previous content, or asks 'what worked well' or 'show me similar outputs'.".to_string(),
                parameters: crate::gemini_client::Parameters {
                    param_type: "object".to_string(),
                    properties: HashMap::from([
                        ("query".to_string(), crate::gemini_client::PropertyDefinition {
                            prop_type: "string".to_string(),
                            description: "What to search for in past campaign content (e.g., 'best performing posts', 'education campaign results', 'videos about calculus')".to_string(),
                            items: None,
                        }),
                        ("service_type".to_string(), crate::gemini_client::PropertyDefinition {
                            prop_type: "string".to_string(),
                            description: "Optional: filter by service type (e.g., 'clipping', 'education', 'kick_auto_clipper')".to_string(),
                            items: None,
                        }),
                        ("limit".to_string(), crate::gemini_client::PropertyDefinition {
                            prop_type: "number".to_string(),
                            description: "Maximum number of results to return (default: 10)".to_string(),
                            items: None,
                        }),
                    ]),
                    required: vec!["query".to_string()],
                },
            },
        ];

        // NOTE: video tools are no longer added here — the caller now uses
        // ai_tool_selector::select_tools_for_request() for intelligent AI-driven
        // selection. This method only returns the 3 control tools.
        all_tools
    }

    /// Returns the 3 agent control tool declarations.
    /// Video tools are selected separately by ai_tool_selector::select_tools_for_request().
    fn create_control_tools_gemini() -> Vec<crate::gemini_client::FunctionDeclaration> {
        // Only the 3 control tools — video tools come from AI-driven selection
        // This is intentionally a subset of create_all_tools()
        let all = Self::create_all_tools("__control_tools_only__");
        // create_all_tools builds the 3 control tools first then extends with video tools.
        // Filter to only the control tool names.
        all.into_iter()
            .filter(|t| {
                matches!(
                    t.name.as_str(),
                    "start_background_job" | "check_job_status" | "search_memory"
                )
            })
            .collect()
    }
}

// ─── Context compaction for long tool loops ────────────────────────────────────
//
// Ollama trims overflowing prompts from the FRONT (oldest non-system messages),
// which silently destroys early tool results mid-task. Instead of relying on that,
// we proactively compact complete old turns into an LLM summary once the working
// context passes ~70% of the 64K window, keeping the system anchor + last turns.
// Compacted turns are ALSO written to Qdrant (best-effort) so they stay recoverable
// via semantic search (CALMem-style intra-session retrieval).

/// Compaction trigger: fire at 45% of the effective context window. The token
/// estimate covers messages only — the tools array (up to ~22K tokens unscoped)
/// rides on top of every request, so a messages-only estimate at 70% let real
/// prompts reach ~45K tokens and wedge the GPU. 45% keeps total prompt size
/// (messages + schemas) safely inside the window.
/// Always keep the most recent whole turns intact for conversational coherence.
const COMPACTION_KEEP_LAST_TURNS: usize = 2;
/// Hard cap on the transcript fed to the summarizer (chars) — stops a pathological
/// long task from re-allocating the whole window just to summarize it.
const COMPACTION_MAX_TRANSCRIPT_CHARS: usize = 40_000;
/// Cap on each individual message in the transcript so one giant tool result
/// cannot dominate or overflow the summarizer input.
const COMPACTION_MAX_MSG_CHARS: usize = 2_000;

/// Rough token estimate for the whole message array. JSON serialized bytes / 4 is a
/// conservative approximation (JSON keys/quotes overcount slightly — safe direction;
/// compaction happens marginally earlier than strictly necessary).
fn estimate_messages_tokens(msgs: &[serde_json::Value]) -> usize {
    let mut chars = 0usize;
    for m in msgs {
        chars += serde_json::to_string(m).map(|s| s.len()).unwrap_or(0);
    }
    chars / 4
}

/// Serialize a message for the summarizer transcript.
fn message_to_transcript_line(msg: &serde_json::Value, cap_chars: usize) -> String {
    let role = msg["role"].as_str().unwrap_or("?");
    let mut out = format!("[role: {}]", role);
    if let Some(c) = msg["content"].as_str() {
        if !c.is_empty() {
            out.push(' ');
            out.push_str(c);
        }
    }
    if let Some(tcs) = msg["tool_calls"].as_array() {
        for tc in tcs {
            let fname = tc["function"]["name"].as_str().unwrap_or("?");
            out.push_str(&format!(" TOOL_CALL: {fname}"));
            let args = tc["function"]["arguments"].as_str().unwrap_or("");
            let args_trunc: String = args.chars().take(500).collect();
            out.push_str(&format!(" args={args_trunc}"));
        }
    }
    if let Some(tn) = msg["tool_name"].as_str() {
        out.push_str(&format!(" [result of {tn}]"));
    }
    if out.chars().count() > cap_chars {
        out = out.chars().take(cap_chars).collect::<String>();
        out.push_str("…[truncated]");
    }
    out.push('\n');
    out
}

/// Compaction prompt — preserves what the agent still needs, discards verbose
/// re-fetchable raw tool output. Follows the industry-standard "anchored
/// summarization" guidance: keep task goal, active constraints, artifacts,
/// decisions, unresolved items, next steps.
fn compaction_prompt(transcript: &str) -> String {
    format!(
        r#"You are a context compaction summarizer for a video-editing AI agent that uses tools.

Compress the tool-call history below into a high-fidelity summary (under 600 tokens) that lets the agent CONTINUE the same task without re-running tool calls.

MUST preserve:
- The task goal and the original user request
- Active constraints, decisions made, and their outcomes
- Exact artifacts produced: output file paths, R2 URLs, IDs, clip names
- Resources/tools already used and their results (which clips downloaded, which renders succeeded/failed)
- Unresolved issues, errors, dead-ends
- Obvious next steps

MUST discard:
- Verbose raw tool output that can be re-fetched by calling the tool again
- Repeated status/loading strings
- Redundant reasoning

History:
------
{transcript}
------

Write ONLY the summary now."#
    )
}

/// Try to compact old complete turns into a summary.
/// Returns Ok(true) if messages were rewritten, Ok(false) if nothing to do.
async fn maybe_compact_tool_history(
    qwen_client: Option<&crate::qwen_client::QwenClient>,
    messages: &mut Vec<serde_json::Value>,
    exec_context: &crate::agent::tool_executor::ToolExecutionContext,
) -> Result<bool, String> {
    // Compaction trigger, env-overridable. Default 90K suits 131K-class models
    // (Glimmer) with margin; the old 0.45×64K Ollama calibration compacted at
    // ~29K — destroying history 4× too early on modern windows. Floor 10K so a
    // typo can never disable compaction entirely (unbounded growth → 400s).
    let trigger: usize = std::env::var("AGENT_COMPACTION_TOKENS")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|&v| v >= 10_000)
        .unwrap_or(90_000);

    if messages.len() < 6 {
        return Ok(false);
    }

    let est = estimate_messages_tokens(messages);
    if est < trigger {
        return Ok(false);
    }

    // Turn boundaries: each "assistant" message starts a turn; the "tool" results
    // after it belong to that turn. Never split an assistant+tool pair.
    let assistant_idxs: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter(|(i, m)| *i > 1 && m["role"].as_str() == Some("assistant"))
        .map(|(i, _)| i)
        .collect();

    // Need at least keep-last + 1 turns to have something to compact.
    if assistant_idxs.len() <= COMPACTION_KEEP_LAST_TURNS {
        return Ok(false);
    }

    // Preserve messages[0..=1] (system anchor + first user request) and the last
    // COMPACTION_KEEP_LAST_TURNS turns. Compacted range = [2, preserved_start).
    let preserved_start = assistant_idxs[assistant_idxs.len() - COMPACTION_KEEP_LAST_TURNS];
    if preserved_start <= 2 {
        return Ok(false);
    }

    // Build the transcript of the turns we're about to compact.
    let mut transcript = String::new();
    for m in &messages[2..preserved_start] {
        transcript.push_str(&message_to_transcript_line(m, COMPACTION_MAX_MSG_CHARS));
        if transcript.chars().count() > COMPACTION_MAX_TRANSCRIPT_CHARS {
            transcript.push_str("\n…[transcript truncated]");
            break;
        }
    }

    let summary = match timeout(
        Duration::from_secs(180),
        crate::llm_utils::generate_text_fast(
            qwen_client,
            exec_context.app_state.deepseek_client.as_ref(),
            exec_context.app_state.gemini_client.as_ref(),
            &compaction_prompt(&transcript),
        ),
    )
    .await
    {
        Ok(Ok(s)) => s.trim().to_string(),
        Ok(Err(e)) => {
            tracing::warn!("⚠️ Compaction summarizer failed: {}", e);
            return Ok(false);
        }
        Err(_) => {
            tracing::warn!("⚠️ Compaction summarizer timed out");
            return Ok(false);
        }
    };

    if summary.is_empty() {
        tracing::warn!("⚠️ Compaction summarizer returned empty summary");
        return Ok(false);
    }

    // Best-effort vector backup BEFORE destroying the turns, so the detail stays
    // recoverable via semantic search in the same session (CALMem pattern).
    if let (Some(qd), Some(gem)) = (
        &exec_context.app_state.qdrant_client,
        &exec_context.app_state.gemini_client,
    ) {
        let top_content: String = messages
            .get(1)
            .and_then(|m| m["content"].as_str())
            .unwrap_or("")
            .chars()
            .take(800)
            .collect();
        let mut ctx: HashMap<String, serde_json::Value> = HashMap::new();
        ctx.insert("source".into(), serde_json::json!("ollama_tool_compaction"));
        ctx.insert("summary".into(), serde_json::json!(summary.clone()));
        if let Err(e) = qd
            .store_chat_memory_with_gemini2(
                &exec_context.session_id,
                exec_context.user_id.map(|u| u.to_string()).as_deref(),
                if top_content.is_empty() {
                    "[agent tool-loop segment]"
                } else {
                    &top_content
                },
                &transcript,
                vec![],
                ctx,
                gem,
                Some("ollama_compaction"),
            )
            .await
        {
            tracing::warn!("⚠️ Compaction vector backup failed: {}", e);
        }
    } else {
        tracing::debug!("Qdrant/Gemini unavailable — skipping compaction vector backup");
    }

    // Rewrite: drop compacted range, insert the summary as a system message.
    let summary_msg = json!({
        "role": "system",
        "content": format!(
            "[SUMMARY OF EARLIER STEPS IN THIS TASK — read this instead of the compacted tool history]\n{}",
            summary
        )
    });
    messages.drain(2..preserved_start);
    messages.insert(2, summary_msg);

    tracing::info!(
        "🧠 Compacted {} messages (est {} tokens) down to a summary (est {} tokens)",
        preserved_start - 2,
        est,
        summary.len() / 4
    );
    Ok(true)
}

// ─── Tool-result truncation & search_tools dispatch (shared by all loops) ─────

/// Cap a tool result before it enters the message history. Tool results are
/// pushed verbatim today; a single verbose result (e.g. a full yt-dlp probe or
/// render log) can add thousands of tokens and starve the context window.
/// Keeps head (status/paths) + tail (URLs/IDs usually at the end).
/// Compact structured summary of a large tool result: the semantically dense
/// items (URLs, artifact paths, status markers) that blind head+tail cutting
/// would lose from the middle. Prepended to the truncated body so the model
/// keeps an actionable index of everything the tool produced.
fn extract_structured_summary(result: &str) -> String {
    use std::collections::BTreeSet;

    let mut urls: BTreeSet<String> = std::collections::BTreeSet::new();
    for token in result.split_whitespace() {
        let t = token.trim_matches(|c| c == '"' || c == '\'' || c == ')' || c == ',');
        if t.starts_with("https://") || t.starts_with("http://") {
            // Keep URLs short enough to be worth their context cost.
            if t.len() <= 300 && urls.insert(t.to_string()) && urls.len() >= 40 {
                break;
            }
        }
    }

    if urls.is_empty() {
        return String::new();
    }

    let mut summary =
        String::from("── STRUCTURED INDEX (all items extracted before truncation) ──\n");
    for u in &urls {
        summary.push_str(u);
        summary.push('\n');
    }
    summary.push_str("── END STRUCTURED INDEX ──\n");
    summary
}

fn truncate_tool_result_for_context(tool_name: &str, result: &str) -> String {
    const DEFAULT_MAX: usize = 4_000;
    let max = std::env::var("AGENT_TOOL_RESULT_MAX_CHARS")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|&v| v >= 500)
        .unwrap_or(DEFAULT_MAX);

    let total = result.chars().count();
    if total <= max {
        return result.to_string();
    }

    // Preserve every URL/artifact reference BEFORE cutting — losing a clip or
    // render URL mid-list forced the model to re-run expensive tools.
    let structured = extract_structured_summary(result);

    let head: String = result.chars().take(max * 3 / 4).collect();
    let tail: String = result.chars().skip(total - max / 4).collect();
    tracing::info!(
        "✂️ Truncated {} tool result: {} → {} chars",
        tool_name,
        total,
        head.len() + tail.len()
    );
    format!(
        "{}\n…[output truncated, {} chars total]…\n{}{}",
        structured, total, head, tail
    )
}

/// Execute one tool call inside an OpenAI-format tool loop.
/// Intercepts `search_tools`: runs the keyword search over the FULL catalog,
/// returns matches as the tool result, and expands the active toolset so the
/// matched tools are advertised to the model on subsequent turns.
async fn execute_tool_call_in_loop(
    tool_name: &str,
    args_map: &std::collections::HashMap<String, serde_json::Value>,
    exec_context: &crate::agent::tool_executor::ToolExecutionContext,
    tools: &mut Vec<crate::gemini_client::FunctionDeclaration>,
    ledger: &mut RunLedger,
) -> String {
    // Liveness guard. The heartbeat ticker stops renewing when the lease is
    // lost, but the pipeline task itself kept running, so a zombie worker
    // could keep rendering and overwriting artifacts after the supervisor
    // requeued the workflow. Refuse all tool calls once ownership is gone.
    if let Some(wid) = exec_context.workflow_id {
        let still_owned = sqlx::query_scalar::<_, bool>(
            "SELECT status = 'running'
                    AND (lease_expires_at IS NULL OR lease_expires_at > NOW())
               FROM app_workflows WHERE id = $1",
        )
        .bind(wid)
        .fetch_one(&exec_context.app_state.db_pool)
        .await
        .unwrap_or(true); // a DB hiccup must not kill a live run
        if !still_owned {
            tracing::warn!(workflow_id = %wid, tool = tool_name, "🛑 lease lost — refusing tool execution");
            return format!(
                "WORKFLOW_LEASE_LOST: workflow {wid} is no longer owned by this worker; aborting {tool_name}."
            );
        }
    }

    if tool_name == "search_tools" {
        let (text, matched_names) = crate::ai_tool_selector::execute_search_tools(args_map);
        if !matched_names.is_empty() {
            let catalog = crate::tool_registry::ToolRegistry::gemini_tools_for_profile(
                crate::tool_registry::AgentExecutionProfile::FullProduction,
            );
            let mut added = 0usize;
            for name in &matched_names {
                if !tools.iter().any(|t| t.name == *name) {
                    if let Some(decl) = catalog.iter().find(|t| t.name == *name) {
                        tools.push(decl.clone());
                        added += 1;
                    }
                }
            }
            if added > 0 {
                tracing::info!(
                    "🔍 search_tools expanded active toolset by {} tools (now {})",
                    added,
                    tools.len()
                );
            }
        }
        return text;
    }

    // Structured trace + budget counting for every real tool execution.
    // Bound every tool call: a hung render/download used to stall the whole
    // workflow for 25+ minutes with the turn-level model timeout already past.
    let started = std::time::Instant::now();
    let tool_timeout = tool_timeout_secs();
    let result = match timeout(
        Duration::from_secs(tool_timeout),
        crate::agent::tool_executor::execute_tool_gemini_with_context(tool_name, args_map, exec_context),
    )
    .await
    {
        Ok(result) => result,
        Err(_) => {
            tracing::error!(
                tool = tool_name,
                timeout_secs = tool_timeout,
                "⏱️ tool made no progress — aborting the call"
            );
            format!(
                "❌ TOOL_TIMEOUT: `{tool_name}` made no progress for {tool_timeout}s and was aborted. \
                 Do not retry the identical call — use a smaller step or a different tool."
            )
        }
    };
    let elapsed_ms = started.elapsed().as_millis() as u64;

    ledger.tool_calls += 1;

    if let Some(wid) = exec_context.workflow_id {
        let runtime = crate::services::workflow_runtime::WorkflowRuntime::new(
            exec_context.app_state.db_pool.clone(),
        );
        let _ = runtime
            .append_event(
                wid,
                "tool_trace",
                Some(tool_name),
                &format!("tool {tool_name} finished in {elapsed_ms} ms"),
                serde_json::json!({
                    "tool": tool_name,
                    "latency_ms": elapsed_ms,
                    "result_chars": result.chars().count(),
                    "llm_calls_so_far": ledger.llm_calls,
                    "tool_calls_so_far": ledger.tool_calls,
                }),
            )
            .await;
    }

    result
}

// ─── Durable agent checkpoints (turn-boundary persistence) ────────────────────
//
// After every completed model+tool exchange the ollama loop serializes its full
// message array into app_workflows.agent_checkpoint. If the process crashes /
// the Fargate task recycles / the provider times out mid-run, the next attempt
// resumes from the last good turn instead of restarting from zero. Cleared on
// successful completion; kept on failure so pipeline retries resume.
// Kill switch: AGENT_CHECKPOINTS=off.

const CHECKPOINT_STALE_SECS: i64 = 6 * 3600;

fn checkpoints_enabled() -> bool {
    !matches!(
        std::env::var("AGENT_CHECKPOINTS")
            .ok()
            .map(|v| v.trim().to_ascii_lowercase()),
        Some(v) if v == "off" || v == "false" || v == "0"
    )
}

fn unix_now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Cooperative cancellation probe for the durable pipeline runner.
/// Checked at each turn boundary of every tool loop; when POST
/// /api/workflows/:id/cancel has flagged the workflow, the loop aborts with a
/// WORKFLOW_CANCELLED error which the pipeline worker maps to 'cancelled'.
async fn workflow_cancel_requested(
    exec_context: &crate::agent::tool_executor::ToolExecutionContext,
) -> bool {
    let Some(wid) = exec_context.workflow_id else {
        return false;
    };
    crate::services::workflow_runtime::WorkflowRuntime::new(exec_context.app_state.db_pool.clone())
        .is_cancel_requested(wid)
        .await
        .unwrap_or(false)
}

// ─── Per-run budget & cost accounting ─────────────────────────────────────────
//
// Every LLM call and tool execution inside an agentic run accumulates into a
// RunLedger. The ledger is:
//   1. ENFORCED — turn boundaries hard-stop runs that exceed configured caps
//      ("monitoring ≠ enforcement": a dashboard alert is a postmortem).
//   2. DURABLE — flushed to app_workflows.usage (JSONB merge) every turn so
//     accounting survives task replacement like all other pipeline state.
//   3. SURFACED — admin trace endpoint reads the rollup; operators can sort
//      expensive failures vs cheap ones and price services by real GPU time.

#[derive(Default)]
struct RunLedger {
    llm_calls: u64,
    cloud_llm_calls: u64,
    tool_calls: u64,
    prompt_tokens: u64,
    completion_tokens: u64,
    /// provider → (calls, prompt_tokens, completion_tokens)
    per_provider: std::collections::BTreeMap<String, [u64; 3]>,
    flushed_once: bool,
}

fn budget_env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(default)
}

/// Max LLM↔tool round-trips a *single provider attempt* may take before the
/// loop hands off to the next provider.
///
/// This is a runaway-loop safety valve, NOT a task deadline. The agent is
/// expected to keep working until the task is finished; progress is carried in
/// the durable checkpoint, so a provider that runs out of turns hands the
/// in-flight conversation to the next provider instead of losing work. Spend is
/// bounded by `RunLedger` (`AGENTIC_MAX_LLM_CALLS_PER_RUN`), not by this number.
///
/// The default is deliberately generous (100) because a real multi-step task —
/// e.g. an educational explainer with narration and several renders — needs far
/// more than the old hard-coded 10 turns, and hitting the limit used to be
/// miscategorised as a provider failure, cascading a healthy task onto a
/// rate-limited fallback. Override with `AGENTIC_MAX_TURNS_PER_PROVIDER`.
fn max_provider_turns() -> usize {
    std::env::var("AGENTIC_MAX_TURNS_PER_PROVIDER")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|&v| v >= 1 && v <= 1000)
        .unwrap_or(100)
}

/// Per-tool no-progress bound. A render/download/LLM-backed tool that stops
/// making progress is aborted and returned to the model as a normal tool error,
/// so the agent can choose a smaller step instead of the workflow hanging.
/// Override with `AGENT_TOOL_TIMEOUT_SECS` (60..7200; default 1200 = 20 min).
fn tool_timeout_secs() -> u64 {
    std::env::var("AGENT_TOOL_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&v| (60..=7200).contains(&v))
        .unwrap_or(1200)
}

/// Fast NIM model used when the primary model misses its turn deadline.
/// Override with `NVIDIA_NIM_FALLBACK_MODEL`.
fn nim_fallback_model() -> String {
    std::env::var("NVIDIA_NIM_FALLBACK_MODEL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "nvidia/nemotron-3.5-lightning-30b-a3b".to_string())
}

/// Faster deadline for the fallback model (seconds). Override with
/// `NVIDIA_NIM_FALLBACK_TIMEOUT_SECS` (60..1800; default 300).
fn nim_fallback_timeout_secs() -> u64 {
    std::env::var("NVIDIA_NIM_FALLBACK_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&v| (60..=1800).contains(&v))
        .unwrap_or(300)
}

impl RunLedger {
    fn max_llm_calls() -> u64 {
        budget_env_u64("AGENTIC_MAX_LLM_CALLS_PER_RUN", 300)
    }
    fn max_tool_calls() -> u64 {
        budget_env_u64("AGENTIC_MAX_TOOL_CALLS_PER_RUN", 250)
    }
    fn max_total_tokens() -> u64 {
        // Generous ceiling for pathological loops only (context ≈16K tokens/
        // call ⇒ ~200 calls). NOT a cost optimizer — an escape hatch.
        budget_env_u64("AGENTIC_MAX_TOTAL_TOKENS", 6_000_000)
    }

    fn record(&mut self, provider: &str, usage: &crate::usage::UsageInfo, is_cloud: bool) {
        self.llm_calls += 1;
        if is_cloud {
            self.cloud_llm_calls += 1;
        }
        self.prompt_tokens = self.prompt_tokens.saturating_add(usage.prompt_tokens);
        self.completion_tokens = self
            .completion_tokens
            .saturating_add(usage.completion_tokens);
        let slot = self.per_provider.entry(provider.to_string()).or_default();
        slot[0] += 1;
        slot[1] = slot[1].saturating_add(usage.prompt_tokens);
        slot[2] = slot[2].saturating_add(usage.completion_tokens);
    }

    /// Enforcement point. Returns Some(reason) when a cap was exceeded —
    /// callers must abort with WORKFLOW_BUDGET_EXCEEDED before the next call.
    fn budget_exceeded(&self) -> Option<String> {
        if self.llm_calls >= Self::max_llm_calls() {
            return Some(format!(
                "llm_calls {} ≥ cap {}",
                self.llm_calls,
                Self::max_llm_calls()
            ));
        }
        if self.tool_calls >= Self::max_tool_calls() {
            return Some(format!(
                "tool_calls {} ≥ cap {}",
                self.tool_calls,
                Self::max_tool_calls()
            ));
        }
        let total = self.prompt_tokens.saturating_add(self.completion_tokens);
        if total >= Self::max_total_tokens() {
            return Some(format!("tokens {total} ≥ cap {}", Self::max_total_tokens()));
        }
        None
    }

    fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "llm_calls": self.llm_calls,
            "cloud_llm_calls": self.cloud_llm_calls,
            "tool_calls": self.tool_calls,
            "prompt_tokens": self.prompt_tokens,
            "completion_tokens": self.completion_tokens,
            "total_tokens": self.prompt_tokens.saturating_add(self.completion_tokens),
            "per_provider": self.per_provider.iter().map(|(p, s)| serde_json::json!({
                "provider": p, "calls": s[0], "prompt_tokens": s[1], "completion_tokens": s[2],
            })).collect::<Vec<_>>(),
        })
    }

    /// Durable flush — overwrite-merge into app_workflows.usage. Cheap enough
    /// to call every turn; survives process death mid-run.
    async fn flush(&self, exec_context: &crate::agent::tool_executor::ToolExecutionContext) {
        let Some(wid) = exec_context.workflow_id else {
            return;
        };
        if self.llm_calls == 0 && !self.flushed_once {
            return; // nothing to record yet
        }
        let payload = serde_json::json!({ "usage": self.to_json() });
        if let Err(e) = sqlx::query(
            "UPDATE app_workflows \
             SET usage = COALESCE(usage,'{}'::jsonb) || $1::jsonb \
             WHERE id = $2",
        )
        .bind(&payload)
        .bind(wid)
        .execute(&exec_context.app_state.db_pool)
        .await
        {
            tracing::debug!("usage flush skipped for workflow {wid}: {e}");
        }
    }
}

// ─── Parallel read-only tool fan-out ─────────────────────────────────────────
//
// Independent lookups (stock/media search, crawled-content retrieval, site
// crawls) run concurrently — median latency for multi-lookup turns drops
// ~4x and total token spend falls (fewer filler turns). Writes and renders
// stay strictly serial. Cap 4 keeps GPU/CPU contention bounded.

const PARALLEL_READ_ONLY_TOOLS: &[&str] = &[
    "pexels_search",
    "sketchfab_search",
    "extract_site_profile",
    "extract_web_research",
];

fn to_args_map(args: &serde_json::Value) -> std::collections::HashMap<String, serde_json::Value> {
    match args {
        serde_json::Value::String(s) => serde_json::from_str::<serde_json::Value>(s)
            .ok()
            .and_then(|v| {
                v.as_object()
                    .map(|o| o.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
            })
            .unwrap_or_default(),
        other => other
            .as_object()
            .map(|o| o.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
            .unwrap_or_default(),
    }
}

/// Execute independent read-only calls concurrently (chunks of 4).
/// Returns idx → truncated result, ready to drop into the sequential path.
async fn execute_read_only_batch(
    batch: Vec<(usize, String, serde_json::Value)>,
    exec_context: &crate::agent::tool_executor::ToolExecutionContext,
    ledger: &mut RunLedger,
) -> std::collections::HashMap<usize, String> {
    use tokio::task::JoinSet;

    const MAX_PARALLEL: usize = 4;
    let mut results = std::collections::HashMap::new();
    let runtime = crate::services::workflow_runtime::WorkflowRuntime::new(
        exec_context.app_state.db_pool.clone(),
    );

    for chunk in batch.chunks(MAX_PARALLEL) {
        let mut joinset: JoinSet<(usize, String, String, u64)> = JoinSet::new();
        for (idx, name, args) in chunk {
            let ctx = exec_context.clone();
            let idx = *idx;
            let name = name.clone();
            let args = args.clone();
            joinset.spawn(async move {
                let started = std::time::Instant::now();
                let args_map = to_args_map(&args);
                let tool_timeout = tool_timeout_secs();
                let result = match timeout(
                    Duration::from_secs(tool_timeout),
                    crate::agent::tool_executor::execute_tool_gemini_with_context(
                        &name, &args_map, &ctx,
                    ),
                )
                .await
                {
                    Ok(result) => result,
                    Err(_) => format!(
                        "❌ TOOL_TIMEOUT: `{name}` made no progress for {tool_timeout}s and was aborted."
                    ),
                };
                (idx, name, result, started.elapsed().as_millis() as u64)
            });
        }
        while let Some(joined) = joinset.join_next().await {
            let Ok((idx, name, result, latency_ms)) = joined else {
                continue; // panic in child — sequential retry not warranted; result stays missing
            };
            ledger.tool_calls += 1;
            if let Some(wid) = exec_context.workflow_id {
                let _ = runtime
                    .append_event(
                        wid,
                        "tool_trace",
                        Some(name.as_str()),
                        &format!("tool {name} finished in {latency_ms} ms (parallel)"),
                        serde_json::json!({
                            "tool": name,
                            "latency_ms": latency_ms,
                            "result_chars": result.chars().count(),
                            "parallel": true,
                            "llm_calls_so_far": ledger.llm_calls,
                            "tool_calls_so_far": ledger.tool_calls,
                        }),
                    )
                    .await;
            }
            tracing::info!("⚡ parallel read-only tool {name} done in {latency_ms} ms");
            results.insert(idx, truncate_tool_result_for_context(&name, &result));
        }
    }
    results
}

async fn save_agent_checkpoint(
    pool: &sqlx::PgPool,
    workflow_id: uuid::Uuid,
    turn: usize,
    messages: &[serde_json::Value],
) {
    let payload = serde_json::json!({
        "v": 1,
        "turn": turn,
        "saved_at": unix_now_secs(),
        "messages": messages,
    });
    if let Err(e) = sqlx::query("UPDATE app_workflows SET agent_checkpoint = $1 WHERE id = $2")
        .bind(&payload)
        .bind(workflow_id)
        .execute(pool)
        .await
    {
        tracing::warn!("⚠️ Agent checkpoint save failed: {}", e);
    }
}

async fn load_agent_checkpoint(
    pool: &sqlx::PgPool,
    workflow_id: uuid::Uuid,
) -> Option<Vec<serde_json::Value>> {
    let row: Option<(serde_json::Value,)> =
        sqlx::query_as("SELECT agent_checkpoint FROM app_workflows WHERE id = $1")
            .bind(workflow_id)
            .fetch_optional(pool)
            .await
            .ok()?;
    let cp = row?.0;
    if cp.is_null() {
        return None;
    }

    // Staleness guard: never resume into an ancient context.
    let saved_at = cp.get("saved_at").and_then(|v| v.as_i64()).unwrap_or(0);
    if unix_now_secs() - saved_at > CHECKPOINT_STALE_SECS {
        tracing::info!("♻️ Agent checkpoint stale (>6h) — starting fresh");
        clear_agent_checkpoint(pool, workflow_id).await;
        return None;
    }

    let messages = cp.get("messages")?.as_array()?.clone();
    if messages.len() < 2 {
        return None;
    }
    Some(messages)
}

async fn clear_agent_checkpoint(pool: &sqlx::PgPool, workflow_id: uuid::Uuid) {
    if let Err(e) = sqlx::query("UPDATE app_workflows SET agent_checkpoint = NULL WHERE id = $1")
        .bind(workflow_id)
        .execute(pool)
        .await
    {
        tracing::warn!("⚠️ Agent checkpoint clear failed: {}", e);
    }
}

/// Resume-from-checkpoint for FALLBACK providers.
///
/// The Qwen path already reloads `agent_checkpoint` on entry, but the fallback
/// providers previously rebuilt their context from persisted conversation
/// history — which drops the tool results of turns that already completed in
/// this run, forcing the new model to redo work. When a checkpoint exists we
/// hand it to the fallback instead, so a provider switch continues from the
/// last completed turn rather than re-planning from scratch.
///
/// `provider_label` is only used for the log line.
async fn resume_checkpoint_messages(
    app_state: &Arc<AppState>,
    workflow_id: Option<uuid::Uuid>,
    provider_label: &str,
) -> Option<Vec<serde_json::Value>> {
    if !checkpoints_enabled() {
        return None;
    }
    let wid = workflow_id?;
    let saved = load_agent_checkpoint(&app_state.db_pool, wid).await?;
    tracing::info!(
        "♻️ {} resuming agent run from checkpoint ({} messages)",
        provider_label,
        saved.len()
    );
    Some(saved)
}

/// Convert OpenAI-format chat messages (the shape persisted by the
/// Qwen/NIM/DeepSeek tool loops) into Gemini `Content`s. Used so the Gemini
/// fallback can also resume mid-run instead of restarting from history.
fn openai_messages_to_gemini_contents(
    messages: &[serde_json::Value],
) -> Vec<crate::gemini_client::Content> {
    use crate::gemini_client::{Content, FunctionCall, FunctionResponse, Part};

    let mut id_to_name: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    let mut out: Vec<Content> = Vec::new();

    for msg in messages {
        let role = msg.get("role").and_then(|r| r.as_str()).unwrap_or("");
        match role {
            // System prompt is supplied separately via `system_instruction`.
            "system" | "" => continue,
            "user" => {
                if let Some(text) = msg.get("content").and_then(|c| c.as_str()) {
                    if !text.is_empty() {
                        out.push(Content {
                            parts: vec![Part::Text {
                                text: text.to_string(),
                            }],
                            role: Some("user".to_string()),
                        });
                    }
                }
            }
            "assistant" => {
                let mut parts: Vec<Part> = Vec::new();
                if let Some(text) = msg.get("content").and_then(|c| c.as_str()) {
                    if !text.is_empty() {
                        parts.push(Part::Text {
                            text: text.to_string(),
                        });
                    }
                }
                if let Some(calls) = msg.get("tool_calls").and_then(|t| t.as_array()) {
                    for call in calls {
                        let name = call
                            .get("function")
                            .and_then(|f| f.get("name"))
                            .and_then(|n| n.as_str())
                            .unwrap_or("")
                            .to_string();
                        let args = match call.get("function").and_then(|f| f.get("arguments")) {
                            Some(serde_json::Value::String(s)) => {
                                serde_json::from_str::<std::collections::HashMap<_, _>>(s)
                                    .unwrap_or_default()
                            }
                            Some(serde_json::Value::Object(o)) => o.clone().into_iter().collect(),
                            _ => std::collections::HashMap::new(),
                        };
                        if let Some(id) = call.get("id").and_then(|i| i.as_str()) {
                            id_to_name.insert(id.to_string(), name.clone());
                        }
                        parts.push(Part::FunctionCall {
                            function_call: FunctionCall {
                                name,
                                args,
                                thought_signature: None,
                            },
                        });
                    }
                }
                if !parts.is_empty() {
                    out.push(Content {
                        parts,
                        role: Some("model".to_string()),
                    });
                }
            }
            "tool" => {
                let id = msg
                    .get("tool_call_id")
                    .and_then(|i| i.as_str())
                    .unwrap_or("");
                let name = id_to_name
                    .get(id)
                    .cloned()
                    .unwrap_or_else(|| "tool".to_string());
                let result = msg
                    .get("content")
                    .cloned()
                    .unwrap_or(serde_json::Value::Null);
                let mut response = std::collections::HashMap::new();
                response.insert("result".to_string(), result);
                out.push(Content {
                    parts: vec![Part::FunctionResponse {
                        function_response: FunctionResponse {
                            name,
                            response,
                            thought_signature: None,
                        },
                    }],
                    role: Some("function".to_string()),
                });
            }
            _ => continue,
        }
    }

    out
}

// ── Gemma 4 / NVIDIA NIM tool calling loop ────────────────────────────────────
//
// Runs the same multi-turn tool loop as the Gemini agent but using NVIDIA NIM's
// ── Unified tool-loop policy (all providers) ─────────────────────────────────
// Production rule: a bare-text model response inside a tool loop is accepted as
// the final answer ONLY when the run does not require tool-built artifacts.
// Artifact runs (every AgenticServicePipeline render, clipping job, campaign
// render, delivery) MUST end with tool calls that produce output artifacts;
// prose without tools is a failed turn, not a completion. Pure conversational
// runs (background_agent_generation, ad-hoc contexts) keep the old accept-text
// behavior untouched.
//
// The requirement is read from the workflow's own `artifact_requirements`
// (set at workflow creation), so policy follows durable truth — no new flags,
// no per-provider divergence, no signature changes. Single implementation used
// by every live loop (qwen/nvidia/deepseek).
const MAX_TOOL_NUDGES: usize = 10;

/// How many times a provider may answer with an EMPTY message before the loop
/// gives up. An empty `content` is not a final answer: OpenAI-compatible
/// providers return `content: null` when they emit nothing (truncation at
/// `max_tokens`, a dropped turn, or a reasoning-only reply), and treating that
/// as success made `chat()` return `Ok("")`. The caller then saw "agent
/// finished" with no output and re-ran the whole delivery — observed as
/// "No usable output from 5 attempts … Last attempt: AGENT_OK_TAIL: "
/// (33 minutes and ~245K prompt tokens per attempt for Twitch clipping).
const MAX_EMPTY_RESPONSE_NUDGES: usize = 2;

/// Nudge sent when a provider returns an empty message. Kept terse: the model
/// usually just needs to be told that its turn produced no content.
const EMPTY_RESPONSE_NUDGE: &str =
    "Your previous reply was empty. Continue the task: call the next tool, or \
     state the final result including the output file path or Cloud URL.";

/// Markers that count a prose response as carrying a salvaged usable artifact.
fn text_contains_artifact_url(text: &str) -> bool {
    text.contains("https://")
        && (text.contains(".mp4")
            || text.contains("r2.cloudflarestorage")
            || text.contains("/api/outputs/")
            || text.contains("/delivery/"))
}

/// Whether this run must produce tool-built artifacts. Reads the workflow's own
/// `artifact_requirements`: pipeline shapes (`{expects_video:true,…}` objects
/// and non-empty `[{required:true,…}]` arrays) require tools; empty/absent
/// requirements (pure chat) and ad-hoc contexts (`workflow_id == None`) do not.
async fn workflow_requires_artifacts(pool: &sqlx::PgPool, workflow_id: Option<uuid::Uuid>) -> bool {
    let wid = match workflow_id {
        Some(w) => w,
        None => return false,
    };
    let row: Result<Option<(serde_json::Value,)>, sqlx::Error> =
        sqlx::query_as("SELECT artifact_requirements FROM app_workflows WHERE id = $1")
            .bind(wid)
            .fetch_optional(pool)
            .await;
    let (reqs,) = match row {
        Ok(Some(v)) => v,
        Ok(None) => return false,
        Err(e) => {
            // Fail closed. A transient DB error must not turn an artifact run
            // into a "pure chat" run where prose is accepted as the answer.
            tracing::warn!(
                "artifact requirements lookup failed for workflow {}; failing closed: {}",
                wid,
                e
            );
            return true;
        }
    };
    match &reqs {
        serde_json::Value::Null => false,
        serde_json::Value::Array(items) => !items.is_empty(),
        serde_json::Value::Object(map) => map.values().any(|v| v == &serde_json::Value::Bool(true)),
        _ => false,
    }
}

/// Decide what a bare-text model response means inside a tool loop.
/// Returns `Some(nudge)` when the loop must mandate tool calls and continue,
/// `None` when the prose is acceptable as the final answer (chat semantics,
/// salvaged artifact URLs present, nothing callable, or nudges exhausted).
async fn tool_mandate_nudge(
    ctx: &crate::agent::tool_executor::ToolExecutionContext,
    _text: &str,
    tools_empty: bool,
    final_artifact_seen: bool,
) -> Option<String> {
    if tools_empty || final_artifact_seen {
        // A successful submit_final_answer is the terminal artifact. Do not
        // keep nudging after it — the old code only accepted publish_output,
        // which is not a real tool, so every artifact run looped until it
        // exhausted its nudge budget and returned an error.
        return None;
    }
    // Name the exact step the orchestrator is waiting on. The generic nudge
    // below is only a fallback for free-form workflows.
    if let Some(nudge) = crate::agent::tool_executor::orchestrator_required_action(ctx).await {
        return Some(nudge);
    }
    Some(
        "CRITICAL: this task is NOT complete — you have not successfully called \
         submit_final_answer with a video deliverable. Inspect the artifacts you already \
         produced. If narration audio exists but the render has no audio, call \
         add_audio(input_file=<render.mp4>, audio_file=<narration.mp3>, \
         output_file=<output.mp4>). Do NOT call hyperframes_render again for a composition \
         you already rendered. If output.mp4 already exists, call submit_final_answer with \
         its path. Your next response MUST be a tool call, not prose."
            .to_string(),
    )
}

/// Multi-turn tool loop for Qwen (qwen3.7-plus via DashScope, OpenAI-compatible).
/// THE DEFAULT FIRST ATTEMPT for every agent call since Ollama was retired
/// (Sep 2026, §52.2). Same contract as `run_deepseek_tool_loop` — feeds tool
/// results back as `{role:"tool", tool_call_id}` messages and keeps calling
/// until a text answer is returned (or the per-provider turn cap is exhausted).
/// Carries durable-turn
/// checkpoint + compaction, because Qwen is now the primary path and must survive
/// crashes/timeouts.
async fn run_qwen_tool_loop<F>(
    qwen_client: &crate::qwen_client::QwenClient,
    messages: &mut Vec<serde_json::Value>,
    tools: &mut Vec<crate::gemini_client::FunctionDeclaration>,
    exec_context: &crate::agent::tool_executor::ToolExecutionContext,
    send_progress: &F,
    ledger: &mut RunLedger,
) -> Result<String, String>
where
    F: Fn(&str),
{
    let max_turns = max_provider_turns();
    // Unified tool-loop policy state (see header): tracks whether any tool has
    // run yet, how many prose nudges were spent, and the cached
    // artifact-requirement verdict for this run.
    let mut tool_calls_made: usize = 0;
    let mut nudges_used: usize = 0;
    let mut artifacts_required: Option<bool> = None;
    let mut empty_responses: usize = 0;
    // Tracks whether a terminal artifact (publish_output / submit_final_answer)
    // has been produced yet. While false, a text-only reply is treated as
    // premature and nudged instead of being accepted as the final answer —
    // this is what stops the agent from quitting after generate_narration.
    let mut final_artifact_seen: bool = false;

    for turn in 0..max_turns {
        // Cooperative cancellation probe (durable pipeline runner).
        if workflow_cancel_requested(exec_context).await {
            return Err("WORKFLOW_CANCELLED: cancellation requested".to_string());
        }
        // Budget enforcement BEFORE the next call (monitoring ≠ enforcement).
        if let Some(reason) = ledger.budget_exceeded() {
            ledger.flush(exec_context).await;
            return Err(format!("WORKFLOW_BUDGET_EXCEEDED: {reason}"));
        }
        // Compact old turns once the window fills so Qwen never silently
        // front-trims critical history/tool schemas mid-task (compaction itself
        // runs on Qwen via qwen_client).
        let _ = maybe_compact_tool_history(
            exec_context.app_state.qwen_client.as_ref(),
            messages,
            exec_context,
        )
        .await
        .map_err(|e| tracing::warn!("⚠️ Compaction skipped: {}", e));

        let response = timeout(
            Duration::from_secs(300),
            qwen_client.generate_single(messages, tools),
        )
        .await
        .map_err(|_| "Qwen timeout after 300s".to_string())?
        .map_err(|e| format!("Qwen API error: {}", e))?;

        let (response, usage) = response;
        ledger.record("qwen", &usage, true);
        ledger.flush(exec_context).await;

        match response {
            crate::qwen_client::QwenResponse::Text(text) => {
                // Never treat an empty reply as a final answer (see
                // MAX_EMPTY_RESPONSE_NUDGES): it produced silent
                // ok-but-no-output runs that the pipeline retried five times.
                if text.trim().is_empty() {
                    empty_responses += 1;
                    if empty_responses <= MAX_EMPTY_RESPONSE_NUDGES {
                        tracing::warn!(
                            "⚠️ Qwen returned an empty reply ({}/{}); re-prompting",
                            empty_responses,
                            MAX_EMPTY_RESPONSE_NUDGES
                        );
                        send_progress("🔁 Model returned no content — retrying…");
                        messages.push(serde_json::json!({
                            "role": "user",
                            "content": EMPTY_RESPONSE_NUDGE,
                        }));
                        continue;
                    }
                    return Err(format!(
                        "Qwen returned {} consecutive empty replies — no usable output",
                        empty_responses
                    ));
                }
                // Unified policy: bare prose with zero tool calls ends the run
                // ONLY for pure-chat runs. Artifact runs get a bounded tool
                // mandate instead of a false "final answer".
                if !final_artifact_seen && nudges_used < MAX_TOOL_NUDGES {
                    let required = match artifacts_required {
                        Some(v) => v,
                        None => {
                            let v = workflow_requires_artifacts(
                                &exec_context.app_state.db_pool,
                                exec_context.workflow_id,
                            )
                            .await;
                            artifacts_required = Some(v);
                            v
                        }
                    };
                    if required {
                        if let Some(nudge) = tool_mandate_nudge(
                            exec_context,
                            &text,
                            tools.is_empty(),
                            final_artifact_seen,
                        )
                        .await
                        {
                            nudges_used += 1;
                            tracing::warn!(
                                "⚠️ Qwen answered in prose with zero tool calls (nudge {}/{}); mandating tools and continuing",
                                nudges_used, MAX_TOOL_NUDGES
                            );
                            send_progress("🔧 Directing the model back to tool calls…");
                            messages.push(serde_json::json!({
                                "role": "user",
                                "content": nudge,
                            }));
                            continue;
                        }
                    }
                }
                if !final_artifact_seen {
                    let required = match artifacts_required {
                        Some(v) => v,
                        None => {
                            let v = workflow_requires_artifacts(
                                &exec_context.app_state.db_pool,
                                exec_context.workflow_id,
                            )
                            .await;
                            artifacts_required = Some(v);
                            v
                        }
                    };
                    if required {
                        return Err(format!(
                            "Agent stopped without producing a video artifact after {} nudges",
                            nudges_used
                        ));
                    }
                }
                tracing::info!("✅ Qwen final answer after {} turns", turn + 1);
                if let Some(wid) = exec_context.workflow_id {
                    if checkpoints_enabled() {
                        clear_agent_checkpoint(&exec_context.app_state.db_pool, wid).await;
                    }
                }
                return Ok(text);
            }

            crate::qwen_client::QwenResponse::ToolCalls(tool_calls) => {
                tool_calls_made += tool_calls.len();
                let assistant_tool_calls: Vec<serde_json::Value> = tool_calls
                    .iter()
                    .map(|tc| {
                        serde_json::json!({
                            "id": tc.id,
                            "type": "function",
                            "function": {
                                "name": tc.name,
                                "arguments": tc.arguments.to_string(),
                            }
                        })
                    })
                    .collect();

                messages.push(serde_json::json!({
                    "role": "assistant",
                    "content": null,
                    "tool_calls": assistant_tool_calls,
                }));

                // Parallel read-only fan-out (see ollama arm for rationale).
                let mut prefetched: std::collections::HashMap<usize, String> =
                    std::collections::HashMap::new();
                {
                    let batch: Vec<(usize, String, serde_json::Value)> = tool_calls
                        .iter()
                        .enumerate()
                        .filter(|(_, tc)| PARALLEL_READ_ONLY_TOOLS.contains(&tc.name.as_str()))
                        .map(|(i, tc)| (i, tc.name.clone(), tc.arguments.clone()))
                        .collect();
                    if batch.len() > 1 {
                        send_progress(&format!("⚡ Running {} lookups in parallel…", batch.len()));
                        prefetched = execute_read_only_batch(batch, exec_context, ledger).await;
                    }
                }

                for (call_idx, tc) in tool_calls.iter().enumerate() {
                    send_progress(&format!("🔧 Qwen calling: {}", tc.name));
                    tracing::info!("🎬 Qwen tool call: {}", tc.name);

                    let result = if let Some(cached) = prefetched.remove(&call_idx) {
                        cached
                    } else {
                        let args_map: std::collections::HashMap<String, serde_json::Value> = tc
                            .arguments
                            .as_object()
                            .map(|o| o.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
                            .unwrap_or_default();
                        execute_tool_call_in_loop(&tc.name, &args_map, exec_context, tools, ledger)
                            .await
                    };

                    // A tool named "publish_output" does NOT exist — the real
                    // terminal tool is submit_final_answer. Set the flag only
                    // when it actually succeeded (audio-only submissions are
                    // rejected by the tool, so a ❌/REJECTED result must not
                    // count as a finished deliverable).
                    if tc.name == "submit_final_answer"
                        && !result.contains("REJECTED")
                        && !result.trim_start().starts_with('❌')
                    {
                        final_artifact_seen = true;
                    }
                    send_progress(&format!("✅ {} done", tc.name));

                    // OpenAI-compatible: associate tool result via tool_call_id.
                    messages.push(serde_json::json!({
                        "role": "tool",
                        "tool_call_id": tc.id,
                        "content": truncate_tool_result_for_context(&tc.name, &result),
                    }));

                    // A failed review used to leave the model re-calling
                    // hyperframes_render with the identical composition, which
                    // returned the cached video and failed the same craft gate
                    // forever. Force an edit instead of a cached retry.
                    if tc.name == "review_video"
                        && (result.contains("Craft QA failure")
                            || result.contains("Review Result: ⚠️ FAIL"))
                    {
                        send_progress("🔁 Review failed — editing the flagged scene(s)");
                        messages.push(serde_json::json!({
                            "role": "user",
                            "content": "REVIEW FAILED. Do not call hyperframes_render with the same composition — it will return the cached video. Open the flagged scene(s), fill empty regions with real content, add continuous motion, cut the end card to <=2s, then render the CHANGED composition, add audio, and review again."
                        }));
                    }
                }

                // Turn boundary reached — persist for durable resume.
                if let Some(wid) = exec_context.workflow_id {
                    if checkpoints_enabled() {
                        save_agent_checkpoint(
                            &exec_context.app_state.db_pool,
                            wid,
                            turn + 1,
                            messages,
                        )
                        .await;
                    }
                }
            }
        }
    }

    Err(format!("Qwen exceeded max turns ({})", max_turns))
}

// OpenAI-compatible API. Gemma 4 has NATIVE function calling (special tokens,
// not prompt engineering), so this is a first-class supported path.
//
// Conversation format: OpenAI messages array (system / user / assistant / tool).
// Tool results are added as { role: "tool", tool_call_id, content } messages.
// Loop exits when `finish_reason` is not "tool_calls".

/// Multi-turn tool loop for DeepSeek V4.
/// Same contract as `run_nvidia_tool_loop` — feeds tool results back to the model
/// and keeps calling until a text answer is returned (or the per-provider turn
/// cap is exhausted).
async fn run_deepseek_tool_loop<F>(
    ds_client: &crate::deepseek_client::DeepSeekClient,
    messages: &mut Vec<serde_json::Value>,
    tools: &mut Vec<crate::gemini_client::FunctionDeclaration>,
    exec_context: &crate::agent::tool_executor::ToolExecutionContext,
    send_progress: &F,
    ledger: &mut RunLedger,
) -> Result<String, String>
where
    F: Fn(&str),
{
    let max_turns = max_provider_turns();
    // Unified tool-loop policy state (see header).
    let mut tool_calls_made: usize = 0;
    let mut nudges_used: usize = 0;
    let mut artifacts_required: Option<bool> = None;
    let mut empty_responses: usize = 0;
    // Tracks whether a terminal artifact (publish_output / submit_final_answer)
    // has been produced yet. While false, a text-only reply is treated as
    // premature and nudged instead of being accepted as the final answer —
    // this is what stops the agent from quitting after generate_narration.
    let mut final_artifact_seen: bool = false;

    for turn in 0..max_turns {
        if workflow_cancel_requested(exec_context).await {
            return Err("WORKFLOW_CANCELLED: cancellation requested".to_string());
        }
        if let Some(reason) = ledger.budget_exceeded() {
            ledger.flush(exec_context).await;
            return Err(format!("WORKFLOW_BUDGET_EXCEEDED: {reason}"));
        }
        // Compact old turns once the window fills (same policy as the Qwen arm;
        // the summarizer runs on Qwen and degrades to skip on failure).
        let _ = maybe_compact_tool_history(
            exec_context.app_state.qwen_client.as_ref(),
            messages,
            exec_context,
        )
        .await
        .map_err(|e| tracing::warn!("⚠️ Compaction skipped: {}", e));

        let response = timeout(
            Duration::from_secs(300),
            ds_client.generate_single(messages, tools),
        )
        .await
        .map_err(|_| "DeepSeek timeout after 300s".to_string())?
        .map_err(|e| format!("DeepSeek API error: {}", e))?;

        let (response, usage) = response;
        ledger.record("deepseek", &usage, true);
        ledger.flush(exec_context).await;

        match response {
            crate::deepseek_client::DeepSeekResponse::Text(text) => {
                // Never treat an empty reply as a final answer (see
                // MAX_EMPTY_RESPONSE_NUDGES).
                if text.trim().is_empty() {
                    empty_responses += 1;
                    if empty_responses <= MAX_EMPTY_RESPONSE_NUDGES {
                        tracing::warn!(
                            "⚠️ DeepSeek returned an empty reply ({}/{}); re-prompting",
                            empty_responses,
                            MAX_EMPTY_RESPONSE_NUDGES
                        );
                        send_progress("🔁 Model returned no content — retrying…");
                        messages.push(serde_json::json!({
                            "role": "user",
                            "content": EMPTY_RESPONSE_NUDGE,
                        }));
                        continue;
                    }
                    return Err(format!(
                        "DeepSeek returned {} consecutive empty replies — no usable output",
                        empty_responses
                    ));
                }
                // Unified policy: bare prose with zero tool calls ends the run
                // ONLY for pure-chat runs. Artifact runs get a bounded tool
                // mandate instead of a false "final answer".
                if !final_artifact_seen && nudges_used < MAX_TOOL_NUDGES {
                    let required = match artifacts_required {
                        Some(v) => v,
                        None => {
                            let v = workflow_requires_artifacts(
                                &exec_context.app_state.db_pool,
                                exec_context.workflow_id,
                            )
                            .await;
                            artifacts_required = Some(v);
                            v
                        }
                    };
                    if required {
                        if let Some(nudge) = tool_mandate_nudge(
                            exec_context,
                            &text,
                            tools.is_empty(),
                            final_artifact_seen,
                        )
                        .await
                        {
                            nudges_used += 1;
                            tracing::warn!(
                                "⚠️ DeepSeek answered in prose with zero tool calls (nudge {}/{}); mandating tools and continuing",
                                nudges_used, MAX_TOOL_NUDGES
                            );
                            send_progress("🔧 Directing the model back to tool calls…");
                            messages.push(serde_json::json!({
                                "role": "user",
                                "content": nudge,
                            }));
                            continue;
                        }
                    }
                }
                if !final_artifact_seen {
                    let required = match artifacts_required {
                        Some(v) => v,
                        None => {
                            let v = workflow_requires_artifacts(
                                &exec_context.app_state.db_pool,
                                exec_context.workflow_id,
                            )
                            .await;
                            artifacts_required = Some(v);
                            v
                        }
                    };
                    if required {
                        return Err(format!(
                            "Agent stopped without producing a video artifact after {} nudges",
                            nudges_used
                        ));
                    }
                }
                tracing::info!("✅ DeepSeek V4 final answer after {} turns", turn + 1);
                if let Some(wid) = exec_context.workflow_id {
                    if checkpoints_enabled() {
                        clear_agent_checkpoint(&exec_context.app_state.db_pool, wid).await;
                    }
                }
                return Ok(text);
            }

            crate::deepseek_client::DeepSeekResponse::ToolCalls(tool_calls) => {
                tool_calls_made += tool_calls.len();
                let assistant_tool_calls: Vec<serde_json::Value> = tool_calls
                    .iter()
                    .map(|tc| {
                        serde_json::json!({
                            "id": tc.id,
                            "type": "function",
                            "function": {
                                "name": tc.name,
                                "arguments": tc.arguments.to_string(),
                            }
                        })
                    })
                    .collect();

                messages.push(serde_json::json!({
                    "role": "assistant",
                    "content": null,
                    "tool_calls": assistant_tool_calls,
                }));

                // Parallel read-only fan-out (see ollama arm for rationale).
                let mut prefetched: std::collections::HashMap<usize, String> =
                    std::collections::HashMap::new();
                {
                    let batch: Vec<(usize, String, serde_json::Value)> = tool_calls
                        .iter()
                        .enumerate()
                        .filter(|(_, tc)| PARALLEL_READ_ONLY_TOOLS.contains(&tc.name.as_str()))
                        .map(|(i, tc)| (i, tc.name.clone(), tc.arguments.clone()))
                        .collect();
                    if batch.len() > 1 {
                        send_progress(&format!("⚡ Running {} lookups in parallel…", batch.len()));
                        prefetched = execute_read_only_batch(batch, exec_context, ledger).await;
                    }
                }

                for (call_idx, tc) in tool_calls.iter().enumerate() {
                    send_progress(&format!("🔧 DeepSeek calling: {}", tc.name));
                    tracing::info!("🎬 DeepSeek V4 tool call: {}", tc.name);

                    let result = if let Some(cached) = prefetched.remove(&call_idx) {
                        cached
                    } else {
                        let args_map: std::collections::HashMap<String, serde_json::Value> = tc
                            .arguments
                            .as_object()
                            .map(|o| o.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
                            .unwrap_or_default();
                        execute_tool_call_in_loop(&tc.name, &args_map, exec_context, tools, ledger)
                            .await
                    };

                    // A tool named "publish_output" does NOT exist — the real
                    // terminal tool is submit_final_answer. Set the flag only
                    // when it actually succeeded (audio-only submissions are
                    // rejected by the tool, so a ❌/REJECTED result must not
                    // count as a finished deliverable).
                    if tc.name == "submit_final_answer"
                        && !result.contains("REJECTED")
                        && !result.trim_start().starts_with('❌')
                    {
                        final_artifact_seen = true;
                    }
                    send_progress(&format!("✅ {} done", tc.name));

                    messages.push(serde_json::json!({
                        "role": "tool",
                        "tool_call_id": tc.id,
                        "content": truncate_tool_result_for_context(&tc.name, &result),
                    }));

                    // A failed review used to leave the model re-calling
                    // hyperframes_render with the identical composition, which
                    // returned the cached video and failed the same craft gate
                    // forever. Force an edit instead of a cached retry.
                    if tc.name == "review_video"
                        && (result.contains("Craft QA failure")
                            || result.contains("Review Result: ⚠️ FAIL"))
                    {
                        send_progress("🔁 Review failed — editing the flagged scene(s)");
                        messages.push(serde_json::json!({
                            "role": "user",
                            "content": "REVIEW FAILED. Do not call hyperframes_render with the same composition — it will return the cached video. Open the flagged scene(s), fill empty regions with real content, add continuous motion, cut the end card to <=2s, then render the CHANGED composition, add audio, and review again."
                        }));
                    }
                }

                // Turn boundary reached — persist for durable resume (parity
                // with the Qwen arm).
                if let Some(wid) = exec_context.workflow_id {
                    if checkpoints_enabled() {
                        save_agent_checkpoint(
                            &exec_context.app_state.db_pool,
                            wid,
                            turn + 1,
                            messages,
                        )
                        .await;
                    }
                }
            }
        }
    }

    Err(format!("DeepSeek V4 exceeded max turns ({})", max_turns))
}

/// Multi-turn tool loop for NVIDIA NIM (Nemotron Super 120B via free API).
/// OpenAI-compatible message format. Same contract as run_qwen_tool_loop.
async fn run_nvidia_tool_loop<F>(
    nim_client: &crate::nvidia_nim_client::NvidiaNimClient,
    messages: &mut Vec<serde_json::Value>,
    tools: &mut Vec<crate::gemini_client::FunctionDeclaration>,
    exec_context: &crate::agent::tool_executor::ToolExecutionContext,
    send_progress: &F,
    ledger: &mut RunLedger,
) -> Result<String, String>
where
    F: Fn(&str),
{
    let max_turns = max_provider_turns();
    // Unified tool-loop policy state (see header).
    let mut tool_calls_made: usize = 0;
    let mut nudges_used: usize = 0;
    let mut artifacts_required: Option<bool> = None;
    let mut empty_responses: usize = 0;
    // Tracks whether a terminal artifact (publish_output / submit_final_answer)
    // has been produced yet. While false, a text-only reply is treated as
    // premature and nudged instead of being accepted as the final answer —
    // this is what stops the agent from quitting after generate_narration.
    let mut final_artifact_seen: bool = false;
    // Fast-model fallback, used at most once if the primary misses its
    // deadline. Same account/key, smaller tool-capable model.
    let fallback_model = nim_fallback_model();
    let mut fallback_client: Option<crate::nvidia_nim_client::NvidiaNimClient> = None;
    let mut fallback_used = false;

    for turn in 0..max_turns {
        if workflow_cancel_requested(exec_context).await {
            return Err("WORKFLOW_CANCELLED: cancellation requested".to_string());
        }
        if let Some(reason) = ledger.budget_exceeded() {
            ledger.flush(exec_context).await;
            return Err(format!("WORKFLOW_BUDGET_EXCEEDED: {reason}"));
        }
        // Compact old turns once the window fills (same policy as the Qwen arm;
        // the summarizer runs on Qwen and degrades to skip on failure).
        let _ = maybe_compact_tool_history(
            exec_context.app_state.qwen_client.as_ref(),
            messages,
            exec_context,
        )
        .await
        .map_err(|e| tracing::warn!("⚠️ Compaction skipped: {}", e));

        let nim_turn_timeout = std::env::var("NVIDIA_NIM_TURN_TIMEOUT_SECS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|v| *v >= 30)
            .unwrap_or(900);
        let using_fallback = fallback_client.is_some();
        let active_timeout = if using_fallback {
            nim_fallback_timeout_secs()
        } else {
            nim_turn_timeout
        };
        let active_model = fallback_client
            .as_ref()
            .map(|client| client.model_id().to_string())
            .unwrap_or_else(|| nim_client.model_id().to_string());
        let response = {
            let client = fallback_client.as_ref().unwrap_or(nim_client);
            timeout(
                Duration::from_secs(active_timeout),
                client.generate_single(messages, tools),
            )
            .await
        };

        let response = match response {
            Ok(Ok(response)) => response,
            Ok(Err(e)) => return Err(format!("NVIDIA NIM API error: {}", e)),
            Err(_) if !fallback_used && nim_client.model_id() != fallback_model.as_str() => {
                fallback_used = true;
                tracing::warn!(
                    "⏱️ NVIDIA NIM model {} timed out after {}s; retrying on fast fallback {}",
                    active_model,
                    active_timeout,
                    fallback_model
                );
                send_progress("⚡ Primary model timed out — retrying on the fast fallback…");
                fallback_client = Some(crate::nvidia_nim_client::NvidiaNimClient::with_model(
                    nim_client.api_key().to_string(),
                    fallback_model.clone(),
                ));
                continue;
            }
            Err(_) => {
                return Err(format!(
                    "NVIDIA NIM timeout after {}s on model {}",
                    active_timeout, active_model
                ))
            }
        };

        let (response, usage) = response;
        ledger.record("nvidia_nim", &usage, true);
        ledger.flush(exec_context).await;

        match response {
            crate::nvidia_nim_client::NimResponse::Text(text) => {
                // Never treat an empty reply as a final answer (see
                // MAX_EMPTY_RESPONSE_NUDGES). This is the path that produced
                // "AGENT_OK_TAIL: " and five full retries.
                if text.trim().is_empty() {
                    empty_responses += 1;
                    if empty_responses <= MAX_EMPTY_RESPONSE_NUDGES {
                        tracing::warn!(
                            "⚠️ NVIDIA NIM returned an empty reply ({}/{}); re-prompting",
                            empty_responses,
                            MAX_EMPTY_RESPONSE_NUDGES
                        );
                        send_progress("🔁 Model returned no content — retrying…");
                        messages.push(serde_json::json!({
                            "role": "user",
                            "content": EMPTY_RESPONSE_NUDGE,
                        }));
                        continue;
                    }
                    return Err(format!(
                        "NVIDIA NIM returned {} consecutive empty replies — no usable output",
                        empty_responses
                    ));
                }
                // Unified policy: bare prose with zero tool calls ends the run
                // ONLY for pure-chat runs. Artifact runs get a bounded tool
                // mandate instead of a false "final answer".
                if !final_artifact_seen && nudges_used < MAX_TOOL_NUDGES {
                    let required = match artifacts_required {
                        Some(v) => v,
                        None => {
                            let v = workflow_requires_artifacts(
                                &exec_context.app_state.db_pool,
                                exec_context.workflow_id,
                            )
                            .await;
                            artifacts_required = Some(v);
                            v
                        }
                    };
                    if required {
                        if let Some(nudge) = tool_mandate_nudge(
                            exec_context,
                            &text,
                            tools.is_empty(),
                            final_artifact_seen,
                        )
                        .await
                        {
                            nudges_used += 1;
                            tracing::warn!(
                                "⚠️ NVIDIA NIM answered in prose with zero tool calls (nudge {}/{}); mandating tools and continuing",
                                nudges_used, MAX_TOOL_NUDGES
                            );
                            send_progress("🔧 Directing the model back to tool calls…");
                            messages.push(serde_json::json!({
                                "role": "user",
                                "content": nudge,
                            }));
                            continue;
                        }
                    }
                }
                if !final_artifact_seen {
                    let required = match artifacts_required {
                        Some(v) => v,
                        None => {
                            let v = workflow_requires_artifacts(
                                &exec_context.app_state.db_pool,
                                exec_context.workflow_id,
                            )
                            .await;
                            artifacts_required = Some(v);
                            v
                        }
                    };
                    if required {
                        return Err(format!(
                            "Agent stopped without producing a video artifact after {} nudges",
                            nudges_used
                        ));
                    }
                }
                tracing::info!("✅ NVIDIA NIM final answer after {} turns", turn + 1);
                if let Some(wid) = exec_context.workflow_id {
                    if checkpoints_enabled() {
                        clear_agent_checkpoint(&exec_context.app_state.db_pool, wid).await;
                    }
                }
                return Ok(text);
            }

            crate::nvidia_nim_client::NimResponse::ToolCalls(tool_calls) => {
                tool_calls_made += tool_calls.len();
                let assistant_tool_calls: Vec<serde_json::Value> = tool_calls
                    .iter()
                    .map(|tc| {
                        serde_json::json!({
                            "id": tc.id,
                            "type": "function",
                            "function": {
                                "name": tc.name,
                                "arguments": tc.arguments.to_string(),
                            }
                        })
                    })
                    .collect();

                messages.push(serde_json::json!({
                    "role": "assistant",
                    "content": null,
                    "tool_calls": assistant_tool_calls,
                }));

                // Parallel read-only fan-out (see ollama arm for rationale).
                let mut prefetched: std::collections::HashMap<usize, String> =
                    std::collections::HashMap::new();
                {
                    let batch: Vec<(usize, String, serde_json::Value)> = tool_calls
                        .iter()
                        .enumerate()
                        .filter(|(_, tc)| PARALLEL_READ_ONLY_TOOLS.contains(&tc.name.as_str()))
                        .map(|(i, tc)| (i, tc.name.clone(), tc.arguments.clone()))
                        .collect();
                    if batch.len() > 1 {
                        send_progress(&format!("⚡ Running {} lookups in parallel…", batch.len()));
                        prefetched = execute_read_only_batch(batch, exec_context, ledger).await;
                    }
                }

                for (call_idx, tc) in tool_calls.iter().enumerate() {
                    send_progress(&format!("🔧 NVIDIA NIM calling: {}", tc.name));
                    tracing::info!("🎬 NVIDIA NIM tool call: {}", tc.name);

                    let result = if let Some(cached) = prefetched.remove(&call_idx) {
                        cached
                    } else {
                        let args_map: std::collections::HashMap<String, serde_json::Value> = tc
                            .arguments
                            .as_object()
                            .map(|o| o.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
                            .unwrap_or_default();
                        execute_tool_call_in_loop(&tc.name, &args_map, exec_context, tools, ledger)
                            .await
                    };

                    // A tool named "publish_output" does NOT exist — the real
                    // terminal tool is submit_final_answer. Set the flag only
                    // when it actually succeeded (audio-only submissions are
                    // rejected by the tool, so a ❌/REJECTED result must not
                    // count as a finished deliverable).
                    if tc.name == "submit_final_answer"
                        && !result.contains("REJECTED")
                        && !result.trim_start().starts_with('❌')
                    {
                        final_artifact_seen = true;
                    }
                    send_progress(&format!("✅ {} done", tc.name));

                    messages.push(serde_json::json!({
                        "role": "tool",
                        "tool_call_id": tc.id,
                        "content": truncate_tool_result_for_context(&tc.name, &result),
                    }));

                    // A failed review used to leave the model re-calling
                    // hyperframes_render with the identical composition, which
                    // returned the cached video and failed the same craft gate
                    // forever. Force an edit instead of a cached retry.
                    if tc.name == "review_video"
                        && (result.contains("Craft QA failure")
                            || result.contains("Review Result: ⚠️ FAIL"))
                    {
                        send_progress("🔁 Review failed — editing the flagged scene(s)");
                        messages.push(serde_json::json!({
                            "role": "user",
                            "content": "REVIEW FAILED. Do not call hyperframes_render with the same composition — it will return the cached video. Open the flagged scene(s), fill empty regions with real content, add continuous motion, cut the end card to <=2s, then render the CHANGED composition, add audio, and review again."
                        }));
                    }
                }

                // Turn boundary reached — persist for durable resume (parity
                // with the Qwen arm).
                if let Some(wid) = exec_context.workflow_id {
                    if checkpoints_enabled() {
                        save_agent_checkpoint(
                            &exec_context.app_state.db_pool,
                            wid,
                            turn + 1,
                            messages,
                        )
                        .await;
                    }
                }
            }
        }
    }

    Err(format!("NVIDIA NIM exceeded max turns ({})", max_turns))
}
