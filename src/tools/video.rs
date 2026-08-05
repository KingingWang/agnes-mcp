//! `agnes_generate_video` and `agnes_video_status` tools — asynchronous video
//! generation with `agnes-video-v2.0`.
//!
//! Video generation is **asynchronous only**: `agnes_generate_video` submits a
//! task and returns its task id immediately. The caller is responsible for
//! polling the task with `agnes_video_status` until it completes (or forking
//! that work off the tool's own time budget). Synchronous in-tool polling was
//! intentionally removed because it could exceed MCP client tool-call
//! timeouts.

#![allow(clippy::missing_docs_in_private_items)]

use crate::tools::agnes_client::{
    extract_task_id, extract_task_status, extract_video_url, AgnesClient, TaskStatus,
};
use crate::tools::prompt::{enhance_prompt, PromptTarget};
use crate::tools::Tool;
use crate::utils::validate_num_frames;
use async_trait::async_trait;
use rust_mcp_sdk::macros;
use rust_mcp_sdk::schema::{CallToolError, CallToolResult, Tool as McpTool};
use serde::{Deserialize, Serialize};
use std::fmt::Write;
use std::sync::Arc;

// ============================================================================
// agnes_generate_video
// ============================================================================

/// Parameters for the `agnes_generate_video` tool.
#[macros::mcp_tool(
    name = "agnes_generate_video",
    title = "Agnes Generate Video",
    description = "Generate video via text-to-video, image-to-video (single image), multi-image, and keyframe animation. Generation is asynchronous: this tool submits the task and returns a task id immediately without polling or blocking. Poll the result with the `agnes_video_status` tool (call it periodically until the task is done). Optional `enhance_prompt`: when true, expands the prompt into a rich, detailed prompt before generation (adds latency via one extra chat-model call; leave false if your prompt is already detailed; on failure falls back to the original prompt).",
    destructive_hint = false,
    idempotent_hint = false,
    open_world_hint = true,
    read_only_hint = true
)]
#[derive(Debug, Clone, Deserialize, Serialize, macros::JsonSchema)]
pub struct GenerateVideoToolParams {
    /// Video description: subject, action, scene, camera movement, lighting, style.
    #[serde(rename = "prompt")]
    pub prompt: String,

    /// Input image URL(s): one URL for image-to-video, multiple for multi-image or keyframe animation.
    #[serde(default, rename = "image_urls")]
    pub image_urls: Option<Vec<String>>,

    /// Generation mode: \"ti2vid\" (text/image-to-video), \"keyframes\", or \"multi-image\".
    #[serde(default, rename = "mode")]
    pub mode: Option<String>,

    /// Output width in pixels. Defaults to 1152.
    #[serde(default = "default_width", rename = "width")]
    pub width: u64,

    /// Output height in pixels. Defaults to 768.
    #[serde(default = "default_height", rename = "height")]
    pub height: u64,

    /// Number of frames. Must be <= 441 and satisfy 8n+1 (e.g. 81, 121, 161, 241, 441). Defaults to 121.
    #[serde(default = "default_num_frames", rename = "num_frames")]
    pub num_frames: i64,

    /// Frame rate (1–60). Defaults to 24.
    #[serde(default = "default_frame_rate", rename = "frame_rate")]
    pub frame_rate: f64,

    /// Optional negative prompt (what to avoid).
    #[serde(default, rename = "negative_prompt")]
    pub negative_prompt: Option<String>,

    /// Optional seed for reproducible results.
    #[serde(default, rename = "seed")]
    pub seed: Option<i64>,

    /// Optional number of inference steps.
    #[serde(default, rename = "num_inference_steps")]
    pub num_inference_steps: Option<i64>,

    /// When true, expand `prompt` into a rich, detailed prompt via the Agnes
    /// chat model before creating the video task. INCREASES TOTAL LATENCY by
    /// one extra chat-model round trip (~1-5s). Leave false if your prompt is
    /// already detailed. On enhancement failure, falls back to the original
    /// prompt. Defaults to false.
    #[serde(default, rename = "enhance_prompt")]
    pub enhance_prompt: bool,
}

fn default_width() -> u64 {
    1152
}
fn default_height() -> u64 {
    768
}
fn default_num_frames() -> i64 {
    121
}
fn default_frame_rate() -> f64 {
    24.0
}

/// `agnes_generate_video` tool implementation.
pub struct GenerateVideoTool {
    client: Arc<AgnesClient>,
}

impl GenerateVideoTool {
    /// Create a new video generation tool.
    #[must_use]
    pub fn new(client: Arc<AgnesClient>) -> Self {
        Self { client }
    }

    /// Build the request body from validated parameters.
    ///
    /// Callers must validate `num_frames` via [`crate::utils::validate_num_frames`]
    /// before calling this. The returned body is model-independent; the routing
    /// layer injects the model field.
    fn build_body(params: &GenerateVideoToolParams, prompt: &str) -> serde_json::Value {
        let mut body = serde_json::json!({
            "prompt": prompt,
            "width": params.width,
            "height": params.height,
            "num_frames": params.num_frames,
            "frame_rate": params.frame_rate,
        });

        if let Some(neg) = &params.negative_prompt {
            body["negative_prompt"] = serde_json::Value::String(neg.clone());
        }
        if let Some(seed) = params.seed {
            body["seed"] = serde_json::json!(seed);
        }
        if let Some(steps) = params.num_inference_steps {
            body["num_inference_steps"] = serde_json::json!(steps);
        }

        let image_urls = params.image_urls.clone().unwrap_or_default();
        let mode = params.mode.as_deref();

        if image_urls.len() == 1 && !matches!(mode, Some("keyframes" | "multi-image")) {
            body["image"] = serde_json::Value::String(image_urls[0].clone());
        } else if !image_urls.is_empty() {
            let mut extra = serde_json::Map::new();
            extra.insert(
                "image".to_string(),
                serde_json::Value::Array(
                    image_urls
                        .iter()
                        .map(|u| serde_json::Value::String(u.clone()))
                        .collect(),
                ),
            );
            if mode == Some("keyframes") {
                extra.insert(
                    "mode".to_string(),
                    serde_json::Value::String("keyframes".to_string()),
                );
            }
            body["extra_body"] = serde_json::Value::Object(extra);
        }

        if let Some(m) = mode {
            if !matches!(m, "keyframes" | "multi-image") {
                body["mode"] = serde_json::Value::String(m.to_string());
            }
        }

        body
    }
}

#[async_trait]
impl Tool for GenerateVideoTool {
    fn definition(&self) -> McpTool {
        GenerateVideoToolParams::tool()
    }

    async fn execute(
        &self,
        arguments: serde_json::Value,
    ) -> std::result::Result<CallToolResult, CallToolError> {
        let params: GenerateVideoToolParams = serde_json::from_value(arguments).map_err(|e| {
            CallToolError::invalid_arguments(
                "agnes_generate_video",
                Some(format!("invalid arguments: {e}")),
            )
        })?;

        validate_num_frames(params.num_frames).map_err(|e| {
            CallToolError::invalid_arguments("agnes_generate_video", Some(e.to_string()))
        })?;

        if let Some(mode) = &params.mode {
            if !matches!(mode.as_str(), "ti2vid" | "keyframes" | "multi-image") {
                return Err(CallToolError::invalid_arguments(
                    "agnes_generate_video",
                    Some(format!(
                        "invalid mode '{mode}'. Expected one of: ti2vid, keyframes, multi-image"
                    )),
                ));
            }
        }

        // Enhancement failure is nonfatal: preserve the original prompt and
        // report one warning in the tool result.
        let mut effective_prompt = params.prompt.clone();
        let mut enhanced_note: Option<String> = None;
        let mut warning: Option<String> = None;
        if params.enhance_prompt {
            match enhance_prompt(&self.client, &params.prompt, PromptTarget::Video).await {
                Ok(enhanced) => {
                    enhanced_note = Some(enhanced.clone());
                    effective_prompt = enhanced;
                }
                Err(e) => {
                    warning = Some(format!(
                        "[prompt enhancement failed: {e}], using original prompt"
                    ));
                }
            }
        }

        let body = Self::build_body(&params, &effective_prompt);

        let (response, binding) =
            self.client
                .create_video_task_routed(&body)
                .await
                .map_err(|e| {
                    CallToolError::from_message(format!("Agnes video creation failed: {e}"))
                })?;

        let Some(task_id) = extract_task_id(&response) else {
            let mut msg = format!(
                "Video task submitted, but no task id was found in the response.\n\n{}",
                serde_json::to_string_pretty(&response).unwrap_or_default()
            );
            if let Some(note) = &enhanced_note {
                let _ = write!(msg, "\nEnhanced prompt: {note}");
            }
            if let Some(w) = &warning {
                msg.push('\n');
                msg.push_str(w);
            }
            return Ok(CallToolResult::text_content(vec![msg.into()]));
        };

        self.client.record_task_binding(&task_id, binding);

        let image_count = params.image_urls.as_ref().map_or(0, Vec::len);
        let mode_label = match (params.mode.as_deref(), image_count) {
            (Some(m), _) => m,
            (None, 1) => "image-to-video",
            (None, n) if n > 1 => "multi-image",
            (None, _) => "text-to-video",
        };

        let mut msg = format!(
            "Video task created ({mode_label}).\nTask ID: {task_id}\n\nUse the `agnes_video_status` tool with this task id (call it periodically until the task is done) to retrieve the result.",
        );
        if let Some(note) = &enhanced_note {
            let _ = write!(msg, "\nEnhanced prompt: {note}");
        }
        if let Some(w) = &warning {
            msg.push('\n');
            msg.push_str(w);
        }
        Ok(CallToolResult::text_content(vec![msg.into()]))
    }
}

// ============================================================================
// agnes_video_status
// ============================================================================

/// Parameters for the `agnes_video_status` tool.
#[macros::mcp_tool(
    name = "agnes_video_status",
    title = "Agnes Video Status",
    description = "Retrieve the status (and result, when complete) of a video generation task by its task id. Performs a single status check and returns immediately — it never polls or blocks. Call it periodically until the task reports `completed`. Optional `save_to`: download the video to this local path once the task is complete (ignored if the task has not finished or has no video URL).",
    destructive_hint = false,
    idempotent_hint = true,
    open_world_hint = true,
    read_only_hint = true
)]
#[derive(Debug, Clone, Deserialize, Serialize, macros::JsonSchema)]
pub struct VideoStatusToolParams {
    /// The video task id returned by `agnes_generate_video`.
    #[serde(rename = "task_id")]
    pub task_id: String,

    /// Optional local path to download the video to once the task is complete.
    /// Ignored if the task has not finished or has no video URL. Defaults to
    /// no download.
    #[serde(default, rename = "save_to")]
    pub save_to: Option<String>,
}

/// `agnes_video_status` tool implementation.
pub struct VideoStatusTool {
    client: Arc<AgnesClient>,
}

impl VideoStatusTool {
    /// Create a new video status tool.
    #[must_use]
    pub fn new(client: Arc<AgnesClient>) -> Self {
        Self { client }
    }
}

#[async_trait]
impl Tool for VideoStatusTool {
    fn definition(&self) -> McpTool {
        VideoStatusToolParams::tool()
    }

    async fn execute(
        &self,
        arguments: serde_json::Value,
    ) -> std::result::Result<CallToolResult, CallToolError> {
        let params: VideoStatusToolParams = serde_json::from_value(arguments).map_err(|e| {
            CallToolError::invalid_arguments(
                "agnes_video_status",
                Some(format!("invalid arguments: {e}")),
            )
        })?;

        let response = self
            .client
            .get_video_task(&params.task_id)
            .await
            .map_err(|e| {
                CallToolError::from_message(format!(
                    "retrieving task {} failed: {}",
                    params.task_id, e
                ))
            })?;

        let status = extract_task_status(&response);
        let video_url = extract_video_url(&response);
        let mut content =
            render_task_result(&response, &params.task_id, status, video_url.as_deref());

        if let (Some(save_to), Some(url)) = (&params.save_to, video_url.as_deref()) {
            if status == TaskStatus::Done {
                let channel_idx = self
                    .client
                    .task_binding_for_task(&params.task_id)
                    .map_or(0, |binding| binding.channel_idx);
                let report = save_video(&self.client, url, save_to, channel_idx).await;
                let _ = writeln!(content, "{report}");
            }
        }

        Ok(CallToolResult::text_content(vec![content.into()]))
    }
}

// ============================================================================
// Shared helpers
// ============================================================================

/// Render a human-readable summary of a video task response.
#[allow(clippy::too_many_lines)]
fn render_task_result(
    response: &serde_json::Value,
    task_id: &str,
    status: TaskStatus,
    video_url: Option<&str>,
) -> String {
    let status_label = match status {
        TaskStatus::Running => "running",
        TaskStatus::Done => "completed",
        TaskStatus::Failed => "failed",
        TaskStatus::Unknown => "unknown",
    };

    let mut out = format!("Task {task_id}: {status_label}\n");
    if let Some(url) = video_url {
        let _ = writeln!(out, "Video URL: {url}");
    }
    if let Some(progress) = response
        .get("progress")
        .or_else(|| response.get("data").and_then(|d| d.get("progress")))
        .and_then(serde_json::Value::as_f64)
    {
        let _ = writeln!(out, "Progress: {progress}");
    }
    if let Some(seconds) = response
        .get("seconds")
        .or_else(|| response.get("data").and_then(|d| d.get("seconds")))
        .and_then(serde_json::Value::as_f64)
    {
        let _ = writeln!(out, "Duration: {seconds}s");
    }
    out
}

/// Download a video URL to `save_to` (a file path or directory).
async fn save_video(client: &AgnesClient, url: &str, save_to: &str, channel_idx: usize) -> String {
    use crate::utils::derive_filename;
    use std::path::PathBuf;

    let dest = PathBuf::from(save_to);
    let target = if dest.is_dir() {
        let filename = derive_filename(url, 0, None, "video", "mp4");
        dest.join(filename)
    } else {
        dest
    };
    match client.download_url_for(url, &target, channel_idx).await {
        Ok(abs) => format!("Saved to: {}", abs.display()),
        Err(e) => format!("[download failed: {e}]"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_body_text_to_video() {
        let params = GenerateVideoToolParams {
            prompt: "a cat".to_string(),
            image_urls: None,
            mode: None,
            width: 1152,
            height: 768,
            num_frames: 121,
            frame_rate: 24.0,
            negative_prompt: None,
            seed: None,
            num_inference_steps: None,
            enhance_prompt: false,
        };
        let body = GenerateVideoTool::build_body(&params, "a cat");
        assert!(
            body.get("model").is_none(),
            "body should not contain model field"
        );
        assert_eq!(body["prompt"], "a cat");
        assert!(body.get("image").is_none());
        assert!(body.get("extra_body").is_none());
    }

    #[test]
    fn build_body_image_to_video_single() {
        let params = GenerateVideoToolParams {
            prompt: "animate".to_string(),
            image_urls: Some(vec!["https://example.com/i.png".to_string()]),
            mode: None,
            width: 1152,
            height: 768,
            num_frames: 121,
            frame_rate: 24.0,
            negative_prompt: None,
            seed: None,
            num_inference_steps: None,
            enhance_prompt: false,
        };
        let body = GenerateVideoTool::build_body(&params, "animate");
        assert!(
            body.get("model").is_none(),
            "body should not contain model field"
        );
        assert_eq!(body["image"], "https://example.com/i.png");
    }

    #[test]
    fn build_body_keyframes() {
        let params = GenerateVideoToolParams {
            prompt: "transition".to_string(),
            image_urls: Some(vec![
                "https://example.com/k1.png".to_string(),
                "https://example.com/k2.png".to_string(),
            ]),
            mode: Some("keyframes".to_string()),
            width: 1152,
            height: 768,
            num_frames: 121,
            frame_rate: 24.0,
            negative_prompt: None,
            seed: None,
            num_inference_steps: None,
            enhance_prompt: false,
        };
        let body = GenerateVideoTool::build_body(&params, "transition");
        assert!(
            body.get("model").is_none(),
            "body should not contain model field"
        );
        assert_eq!(body["extra_body"]["mode"], "keyframes");
        assert_eq!(body["extra_body"]["image"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn render_completed_task() {
        let resp = serde_json::json!({"status": "completed", "video_url": "https://example.com/v.mp4", "seconds": 5.0});
        let content = render_task_result(
            &resp,
            "task_1",
            TaskStatus::Done,
            Some("https://example.com/v.mp4"),
        );
        assert!(content.contains("completed"));
        assert!(content.contains("https://example.com/v.mp4"));
    }

    #[test]
    fn build_body_includes_all_optional_fields() {
        let params = GenerateVideoToolParams {
            prompt: "test".to_string(),
            image_urls: None,
            mode: None,
            width: 1152,
            height: 768,
            num_frames: 121,
            frame_rate: 24.0,
            negative_prompt: Some("blur".to_string()),
            seed: Some(42),
            num_inference_steps: Some(50),
            enhance_prompt: false,
        };
        let body = GenerateVideoTool::build_body(&params, "test");
        assert_eq!(body["negative_prompt"], "blur");
        assert_eq!(body["seed"], 42);
        assert_eq!(body["num_inference_steps"], 50);
    }
}
