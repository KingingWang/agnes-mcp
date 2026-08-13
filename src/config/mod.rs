//! Configuration management.
//!
//! Configuration sources, in priority order:
//! 1. Command-line arguments (highest)
//! 2. Environment variables (`AGNES_API_KEY`, `AGNES_BASE_URL`, `AGNES_MCP_*`)
//! 3. TOML configuration file
//! 4. Built-in defaults (lowest)

use crate::error::{Error, Result};
use serde::ser::SerializeStruct;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::path::Path;

/// Default Agnes API base URL.
pub const DEFAULT_AGNES_BASE_URL: &str = "https://apihub.agnes-ai.com";

/// Agnes chat/text model identifier.
pub const MODEL_TEXT: &str = "agnes-2.5-flash";
/// Default delayed fallback model for image recognition.
pub const IMAGE_RECOGNITION_FALLBACK_MODEL: &str = "agnes-2.0-flash";
/// Default byte threshold that triggers image-recognition compression.
pub const IMAGE_RECOGNITION_COMPRESSION_THRESHOLD_BYTES: u64 = 1024 * 1024;
/// Agnes image generation model identifier.
pub const MODEL_IMAGE: &str = "agnes-image-2.1-flash";
/// Agnes video generation model identifier.
pub const MODEL_VIDEO: &str = "agnes-video-v2.0";

/// Top-level application configuration.
#[derive(Debug, Clone, Default)]
pub struct AppConfig {
    /// Agnes API configuration.
    pub agnes: AgnesConfig,

    /// Explicit channel/model routing. `None` selects legacy `[agnes]` mode.
    pub routing: Option<RoutingConfig>,

    /// Image-recognition-specific latency fallback settings.
    pub image_recognition: ImageRecognitionConfig,

    /// Server / transport configuration.
    pub server: ServerConfig,

    /// Logging configuration.
    pub logging: LoggingConfig,
}

#[derive(Deserialize)]
struct RawAppConfig {
    agnes: Option<AgnesConfig>,
    routing: Option<RoutingConfig>,
    #[serde(default)]
    image_recognition: ImageRecognitionConfig,
    #[serde(default)]
    server: ServerConfig,
    #[serde(default)]
    logging: LoggingConfig,
}

impl<'de> Deserialize<'de> for AppConfig {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = RawAppConfig::deserialize(deserializer)?;
        if raw.agnes.is_some() && raw.routing.is_some() {
            return Err(serde::de::Error::custom(
                "[agnes] and [routing] cannot be configured together; choose legacy or routing mode",
            ));
        }
        Ok(Self {
            agnes: raw.agnes.unwrap_or_default(),
            routing: raw.routing,
            image_recognition: raw.image_recognition,
            server: raw.server,
            logging: raw.logging,
        })
    }
}

impl Serialize for AppConfig {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut state = serializer.serialize_struct("AppConfig", 4)?;
        if let Some(routing) = &self.routing {
            state.serialize_field("routing", routing)?;
        } else {
            state.serialize_field("agnes", &self.agnes)?;
        }
        state.serialize_field("image_recognition", &self.image_recognition)?;
        state.serialize_field("server", &self.server)?;
        state.serialize_field("logging", &self.logging)?;
        state.end()
    }
}

impl AppConfig {
    /// Load configuration from a TOML file.
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be read or parsed.
    pub fn from_file(path: &Path) -> Result<Self> {
        let content = std::fs::read_to_string(path)
            .map_err(|e| Error::config(format!("failed to read {}: {e}", path.display())))?;
        Self::from_toml_str(&content)
    }

    /// Parse application configuration from TOML text.
    ///
    /// # Errors
    ///
    /// Returns an error for invalid TOML or mixed `[agnes]` / `[routing]`
    /// configuration.
    pub fn from_toml_str(content: &str) -> Result<Self> {
        toml::from_str(content).map_err(Error::from)
    }

    /// Apply environment-variable overrides in place.
    ///
    /// Recognized variables:
    /// - `AGNES_API_KEYS`               → `agnes.api_keys` (comma-separated multi-key pool)
    /// - `AGNES_API_KEY` / `AGNES_TOKEN` → `agnes.api_key`
    /// - `AGNES_BASE_URL`               → `agnes.base_url`
    /// - `AGNES_MCP_HOST`               → `server.host`
    /// - `AGNES_MCP_PORT`               → `server.port`
    /// - `AGNES_MCP_TRANSPORT`          → `server.transport_mode`
    /// - `AGNES_KEY_COOLDOWN_SECS`      → `agnes.key_cooldown_secs`
    /// - `AGNES_KEY_RATE_LIMIT_COOLDOWN_SECS` → `agnes.key_rate_limit_cooldown_secs`
    /// - `AGNES_MCP_LOG_LEVEL`          → `logging.level`
    /// - `AGNES_MODEL_TEXT`             → `agnes.model_text`
    /// - `AGNES_MODEL_IMAGE`            → `agnes.model_image`
    /// - `AGNES_MODEL_VIDEO`            → `agnes.model_video`
    /// - `AGNES_IMAGE_RECOGNITION_FALLBACK_ENABLED` → `image_recognition.fallback_enabled`
    /// - `AGNES_IMAGE_RECOGNITION_FALLBACK_AFTER_SECS` → `image_recognition.fallback_after_secs`
    /// - `AGNES_IMAGE_RECOGNITION_FALLBACK_MODEL` → `image_recognition.fallback_model`
    /// - `AGNES_IMAGE_RECOGNITION_COMPRESSION_ENABLED` → `image_recognition.compression_enabled`
    /// - `AGNES_IMAGE_RECOGNITION_COMPRESSION_THRESHOLD_BYTES` → `image_recognition.compression_threshold_bytes`
    /// - `AGNES_IMAGE_RECOGNITION_COMPRESSION_MAX_LONG_EDGE` → `image_recognition.compression_max_long_edge`
    /// - `AGNES_IMAGE_RECOGNITION_COMPRESSION_JPEG_QUALITY` → `image_recognition.compression_jpeg_quality`
    /// - `AGNES_DISABLED_TOOLS`         → `agnes.disabled_tools` (comma-separated)
    pub fn apply_env(&mut self) {
        if self.routing.is_none() {
            // Multi-key support: AGNES_API_KEYS (comma-separated) takes
            // precedence for the multi-key pool. AGNES_API_KEY still works for
            // single-key setups.
            if let Ok(keys_str) = std::env::var("AGNES_API_KEYS") {
                if !keys_str.is_empty() {
                    self.agnes.api_keys = Some(split_keys(&keys_str));
                }
            }
            if let Ok(key) =
                std::env::var("AGNES_API_KEY").or_else(|_| std::env::var("AGNES_TOKEN"))
            {
                if !key.is_empty() {
                    self.agnes.api_key = Some(key);
                }
            }
            if let Ok(base) = std::env::var("AGNES_BASE_URL") {
                if !base.is_empty() {
                    self.agnes.base_url = base.trim_end_matches('/').to_string();
                }
            }
            if let Ok(secs) = std::env::var("AGNES_KEY_COOLDOWN_SECS") {
                if let Ok(parsed) = secs.trim().parse::<u64>() {
                    self.agnes.key_cooldown_secs = parsed;
                }
            }
            if let Ok(secs) = std::env::var("AGNES_KEY_RATE_LIMIT_COOLDOWN_SECS") {
                if let Ok(parsed) = secs.trim().parse::<u64>() {
                    self.agnes.key_rate_limit_cooldown_secs = parsed;
                }
            }
            if let Ok(model) = std::env::var("AGNES_MODEL_TEXT") {
                if !model.is_empty() {
                    self.agnes.model_text = model;
                }
            }
            if let Ok(model) = std::env::var("AGNES_MODEL_IMAGE") {
                if !model.is_empty() {
                    self.agnes.model_image = model;
                }
            }
            if let Ok(model) = std::env::var("AGNES_MODEL_VIDEO") {
                if !model.is_empty() {
                    self.agnes.model_video = model;
                }
            }
        }
        if let Ok(host) = std::env::var("AGNES_MCP_HOST") {
            if !host.is_empty() {
                self.server.host = host;
            }
        }
        if let Ok(port) = std::env::var("AGNES_MCP_PORT") {
            if let Ok(port) = port.trim().parse::<u16>() {
                self.server.port = port;
            }
        }
        if let Ok(mode) = std::env::var("AGNES_MCP_TRANSPORT") {
            if !mode.is_empty() {
                self.server.transport_mode = mode;
            }
        }
        if let Ok(level) = std::env::var("AGNES_MCP_LOG_LEVEL") {
            if !level.is_empty() {
                self.logging.level = level;
            }
        }
        if let Ok(list) = std::env::var("AGNES_DISABLED_TOOLS") {
            if !list.is_empty() {
                self.agnes.disabled_tools = list
                    .split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
            }
        }
        self.apply_image_recognition_env();
    }

    fn apply_image_recognition_env(&mut self) {
        if let Ok(enabled) = std::env::var("AGNES_IMAGE_RECOGNITION_FALLBACK_ENABLED") {
            if let Ok(parsed) = enabled.trim().parse::<bool>() {
                self.image_recognition.fallback_enabled = parsed;
            }
        }
        if let Ok(secs) = std::env::var("AGNES_IMAGE_RECOGNITION_FALLBACK_AFTER_SECS") {
            if let Ok(parsed) = secs.trim().parse::<u64>() {
                self.image_recognition.fallback_after_secs = parsed;
            }
        }
        if let Ok(model) = std::env::var("AGNES_IMAGE_RECOGNITION_FALLBACK_MODEL") {
            if !model.trim().is_empty() {
                self.image_recognition.fallback_model = model.trim().to_string();
            }
        }
        if let Ok(enabled) = std::env::var("AGNES_IMAGE_RECOGNITION_COMPRESSION_ENABLED") {
            if let Ok(parsed) = enabled.trim().parse::<bool>() {
                self.image_recognition.compression_enabled = parsed;
            }
        }
        if let Ok(bytes) = std::env::var("AGNES_IMAGE_RECOGNITION_COMPRESSION_THRESHOLD_BYTES") {
            if let Ok(parsed) = bytes.trim().parse::<u64>() {
                self.image_recognition.compression_threshold_bytes = parsed;
            }
        }
        if let Ok(pixels) = std::env::var("AGNES_IMAGE_RECOGNITION_COMPRESSION_MAX_LONG_EDGE") {
            if let Ok(parsed) = pixels.trim().parse::<u32>() {
                self.image_recognition.compression_max_long_edge = parsed;
            }
        }
        if let Ok(quality) = std::env::var("AGNES_IMAGE_RECOGNITION_COMPRESSION_JPEG_QUALITY") {
            if let Ok(parsed) = quality.trim().parse::<u8>() {
                self.image_recognition.compression_jpeg_quality = parsed;
            }
        }
    }

    /// Validate the configuration, returning an error if a required field is
    /// missing or invalid.
    ///
    /// # Errors
    ///
    /// Returns an error if the API key is missing or the base URL is invalid.
    pub fn validate(&self) -> Result<()> {
        self.image_recognition.validate()?;
        if let Some(routing) = &self.routing {
            return routing.validate();
        }
        if self.agnes.effective_api_keys().is_empty() {
            return Err(Error::config(
                "agnes.api_key / agnes.api_keys is required; set it in config.toml, \
                 AGNES_API_KEY / AGNES_API_KEYS, or --api-key",
            ));
        }
        if !is_http_base_url(&self.agnes.base_url) {
            return Err(Error::config(format!(
                "agnes.base_url must start with http:// or https://, got: {}",
                self.agnes.base_url
            )));
        }
        Ok(())
    }
}

/// Latency-triggered fallback behavior for image recognition.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ImageRecognitionConfig {
    /// Whether to launch a second image-recognition request when the primary
    /// request has not completed within [`Self::fallback_after_secs`].
    #[serde(default = "default_image_recognition_fallback_enabled")]
    pub fallback_enabled: bool,
    /// Delay before launching the fallback request.
    #[serde(default = "default_image_recognition_fallback_after_secs")]
    pub fallback_after_secs: u64,
    /// Model injected into the delayed fallback request.
    #[serde(default = "default_image_recognition_fallback_model")]
    pub fallback_model: String,
    /// Whether inline images larger than
    /// [`Self::compression_threshold_bytes`] may be recompressed before an
    /// image-recognition request. HTTP(S) URLs are never downloaded locally.
    #[serde(default = "default_image_recognition_compression_enabled")]
    pub compression_enabled: bool,
    /// Original decoded byte length above which compression is attempted.
    #[serde(default = "default_image_recognition_compression_threshold_bytes")]
    pub compression_threshold_bytes: u64,
    /// Maximum output width or height. Aspect ratio is preserved.
    #[serde(default = "default_image_recognition_compression_max_long_edge")]
    pub compression_max_long_edge: u32,
    /// JPEG quality used for compressed output.
    #[serde(default = "default_image_recognition_compression_jpeg_quality")]
    pub compression_jpeg_quality: u8,
}

impl ImageRecognitionConfig {
    /// Validate the latency fallback settings.
    fn validate(&self) -> Result<()> {
        if self.fallback_enabled && self.fallback_after_secs == 0 {
            return Err(Error::config(
                "image_recognition.fallback_after_secs must be greater than zero when fallback is enabled",
            ));
        }
        if self.fallback_enabled && self.fallback_model.trim().is_empty() {
            return Err(Error::config(
                "image_recognition.fallback_model must not be empty when fallback is enabled",
            ));
        }
        if self.compression_enabled && self.compression_threshold_bytes == 0 {
            return Err(Error::config(
                "image_recognition.compression_threshold_bytes must be greater than zero when compression is enabled",
            ));
        }
        if self.compression_enabled && self.compression_max_long_edge == 0 {
            return Err(Error::config(
                "image_recognition.compression_max_long_edge must be greater than zero when compression is enabled",
            ));
        }
        if self.compression_enabled && !(1..=100).contains(&self.compression_jpeg_quality) {
            return Err(Error::config(
                "image_recognition.compression_jpeg_quality must be between 1 and 100",
            ));
        }
        Ok(())
    }
}

impl Default for ImageRecognitionConfig {
    fn default() -> Self {
        Self {
            fallback_enabled: default_image_recognition_fallback_enabled(),
            fallback_after_secs: default_image_recognition_fallback_after_secs(),
            fallback_model: default_image_recognition_fallback_model(),
            compression_enabled: default_image_recognition_compression_enabled(),
            compression_threshold_bytes: default_image_recognition_compression_threshold_bytes(),
            compression_max_long_edge: default_image_recognition_compression_max_long_edge(),
            compression_jpeg_quality: default_image_recognition_compression_jpeg_quality(),
        }
    }
}

/// Failure class eligible for cross-target fallback.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FallbackClass {
    /// HTTP 401/403 authentication or authorization failure.
    Auth,
    /// HTTP 429 rate limit.
    RateLimit,
    /// Connection could not be established.
    Connect,
    /// Explicit HTTP 5xx response.
    ServerError,
    /// Request deadline elapsed.
    Timeout,
    /// Transport failed after request delivery may have occurred.
    AmbiguousTransport,
}

/// Capability declared by a channel-local model alias.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelCapability {
    /// Text/chat completion.
    Chat,
    /// Multimodal image understanding.
    Vision,
    /// Image generation.
    ImageGeneration,
    /// Video generation.
    VideoGeneration,
}

/// Global cross-target fallback defaults.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct FallbackPolicyConfig {
    /// Failure classes that may advance to the next target.
    #[serde(default = "default_fallback_on")]
    pub on: Vec<FallbackClass>,
    /// Required second gate for possibly delivered requests.
    #[serde(default)]
    pub allow_ambiguous_transport: bool,
}

impl Default for FallbackPolicyConfig {
    fn default() -> Self {
        Self {
            on: default_fallback_on(),
            allow_ambiguous_transport: false,
        }
    }
}

/// One channel-local upstream model.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct ModelConfig {
    /// Upstream model identifier written into request bodies.
    #[serde(default)]
    pub name: String,
    /// Operations this model supports.
    #[serde(default)]
    pub capabilities: Vec<ModelCapability>,
}

/// Connectivity, credentials, and models for one upstream provider.
#[derive(Clone, Default, Deserialize, Serialize)]
pub struct ChannelConfig {
    /// Provider base URL.
    #[serde(default)]
    pub base_url: String,
    /// Inline single API key.
    #[serde(default)]
    pub api_key: Option<String>,
    /// Inline API key pool.
    #[serde(default)]
    pub api_keys: Option<Vec<String>>,
    /// Name of an environment variable containing one API key.
    #[serde(default)]
    pub api_key_env: Option<String>,
    /// Name of an environment variable containing comma-separated API keys.
    #[serde(default)]
    pub api_keys_env: Option<String>,
    /// Per-request timeout in seconds.
    #[serde(default = "default_request_timeout")]
    pub request_timeout_secs: u64,
    /// Maximum real key attempts for one target.
    #[serde(default = "default_max_key_attempts")]
    pub max_key_attempts: usize,
    /// Cooldown after HTTP 401/403.
    #[serde(default = "default_key_cooldown")]
    pub auth_cooldown_secs: u64,
    /// Cooldown after HTTP 429.
    #[serde(default = "default_key_rate_limit_cooldown")]
    pub rate_limit_cooldown_secs: u64,
    /// Channel-local model aliases.
    #[serde(default)]
    pub models: BTreeMap<String, ModelConfig>,
}

impl fmt::Debug for ChannelConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ChannelConfig")
            .field("base_url", &self.base_url)
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .field("api_key_count", &self.api_keys.as_ref().map_or(0, Vec::len))
            .field("api_key_env", &self.api_key_env)
            .field("api_keys_env", &self.api_keys_env)
            .field("request_timeout_secs", &self.request_timeout_secs)
            .field("max_key_attempts", &self.max_key_attempts)
            .field("auth_cooldown_secs", &self.auth_cooldown_secs)
            .field("rate_limit_cooldown_secs", &self.rate_limit_cooldown_secs)
            .field("models", &self.models)
            .finish()
    }
}

impl ChannelConfig {
    /// Resolve, trim, merge, and deduplicate every configured key source.
    #[must_use]
    pub fn effective_api_keys(&self) -> Vec<String> {
        let mut keys = Vec::new();
        if let Some(inline) = &self.api_keys {
            keys.extend(inline.iter().cloned());
        }
        if let Some(inline) = &self.api_key {
            keys.extend(split_keys(inline));
        }
        if let Some(env_name) = &self.api_keys_env {
            if let Ok(value) = std::env::var(env_name) {
                keys.extend(split_keys(&value));
            }
        }
        if let Some(env_name) = &self.api_key_env {
            if let Ok(value) = std::env::var(env_name) {
                keys.extend(split_keys(&value));
            }
        }
        dedupe_keys(keys)
    }
}

/// Ordered targets and optional failure override for one logical operation.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct RouteConfig {
    /// Ordered `channel.model_alias` references.
    #[serde(default)]
    pub targets: Vec<String>,
    /// Route-specific failure classes; replaces the global list when set.
    #[serde(default)]
    pub on: Option<Vec<FallbackClass>>,
}

/// Logical operation route tables.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct RoutesConfig {
    /// Image understanding via chat completions.
    #[serde(default)]
    pub image_recognition: Option<RouteConfig>,
    /// Internal prompt enhancement chat completion.
    #[serde(default)]
    pub prompt_enhancement: Option<RouteConfig>,
    /// Image generation.
    #[serde(default)]
    pub image_generation: Option<RouteConfig>,
    /// Video task creation.
    #[serde(default)]
    pub video_generation: Option<RouteConfig>,
}

/// Explicit channel/model routing configuration.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct RoutingConfig {
    /// Global fallback policy.
    #[serde(default)]
    pub fallback: FallbackPolicyConfig,
    /// Named upstream channels.
    #[serde(default)]
    pub channels: BTreeMap<String, ChannelConfig>,
    /// Logical operation routes.
    #[serde(default)]
    pub routes: RoutesConfig,
}

impl RoutingConfig {
    /// Validate channel identifiers, key sources, models, routes, and policies.
    ///
    /// # Errors
    ///
    /// Returns an actionable configuration error for the first invalid value.
    pub fn validate(&self) -> Result<()> {
        if self.channels.is_empty() {
            return Err(Error::config("routing.channels must not be empty"));
        }
        validate_failure_classes("routing.fallback.on", &self.fallback.on)?;

        for (channel_id, channel) in &self.channels {
            validate_identifier("routing channel", channel_id)?;
            if !is_http_base_url(&channel.base_url) {
                return Err(Error::config(format!(
                    "routing.channels.{channel_id}.base_url must start with http:// or https://"
                )));
            }
            validate_env_source(channel_id, "api_key_env", channel.api_key_env.as_deref())?;
            validate_env_source(channel_id, "api_keys_env", channel.api_keys_env.as_deref())?;
            if channel.effective_api_keys().is_empty() {
                return Err(Error::config(format!(
                    "routing channel {channel_id:?} resolves to zero API keys"
                )));
            }
            if channel.request_timeout_secs == 0 {
                return Err(Error::config(format!(
                    "routing.channels.{channel_id}.request_timeout_secs must be greater than zero"
                )));
            }
            if channel.max_key_attempts == 0 {
                return Err(Error::config(format!(
                    "routing.channels.{channel_id}.max_key_attempts must be greater than zero"
                )));
            }
            if channel.auth_cooldown_secs == 0 || channel.rate_limit_cooldown_secs == 0 {
                return Err(Error::config(format!(
                    "routing.channels.{channel_id} cooldown values must be greater than zero"
                )));
            }
            if channel.models.is_empty() {
                return Err(Error::config(format!(
                    "routing.channels.{channel_id}.models must not be empty"
                )));
            }
            for (model_alias, model) in &channel.models {
                validate_identifier("routing model alias", model_alias)?;
                if model.name.trim().is_empty() {
                    return Err(Error::config(format!(
                        "routing.channels.{channel_id}.models.{model_alias}.name must not be empty"
                    )));
                }
                if model.capabilities.is_empty() {
                    return Err(Error::config(format!(
                        "routing.channels.{channel_id}.models.{model_alias}.capabilities must not be empty"
                    )));
                }
            }
        }

        self.validate_required_route(
            "image_recognition",
            self.routes.image_recognition.as_ref(),
            ModelCapability::Vision,
        )?;
        if let Some(route) = &self.routes.prompt_enhancement {
            self.validate_route("prompt_enhancement", route, ModelCapability::Chat)?;
        }
        self.validate_required_route(
            "image_generation",
            self.routes.image_generation.as_ref(),
            ModelCapability::ImageGeneration,
        )?;
        self.validate_required_route(
            "video_generation",
            self.routes.video_generation.as_ref(),
            ModelCapability::VideoGeneration,
        )?;
        Ok(())
    }

    fn validate_required_route(
        &self,
        name: &str,
        route: Option<&RouteConfig>,
        capability: ModelCapability,
    ) -> Result<()> {
        let route = route
            .ok_or_else(|| Error::config(format!("routing.routes.{name} must be configured")))?;
        self.validate_route(name, route, capability)
    }

    fn validate_route(
        &self,
        name: &str,
        route: &RouteConfig,
        capability: ModelCapability,
    ) -> Result<()> {
        if route.targets.is_empty() {
            return Err(Error::config(format!(
                "routing.routes.{name}.targets must not be empty"
            )));
        }
        if let Some(classes) = &route.on {
            validate_failure_classes(&format!("routing.routes.{name}.on"), classes)?;
        }
        let mut seen = HashSet::with_capacity(route.targets.len());
        for target in &route.targets {
            if !seen.insert(target) {
                return Err(Error::config(format!(
                    "routing.routes.{name} contains duplicate target {target:?}"
                )));
            }
            let (channel_id, model_alias) = parse_target(name, target)?;
            let channel = self.channels.get(channel_id).ok_or_else(|| {
                Error::config(format!(
                    "routing.routes.{name} references unknown channel {channel_id:?}"
                ))
            })?;
            let model = channel.models.get(model_alias).ok_or_else(|| {
                Error::config(format!(
                    "routing.routes.{name} references unknown model {target:?}"
                ))
            })?;
            if !model.capabilities.contains(&capability) {
                return Err(Error::config(format!(
                    "routing.routes.{name} target {target:?} requires capability {capability:?}"
                )));
            }
        }
        Ok(())
    }
}

/// Agnes API configuration.
#[derive(Clone, Deserialize, Serialize)]
pub struct AgnesConfig {
    /// Agnes API base URL (no trailing slash).
    #[serde(default = "default_base_url")]
    pub base_url: String,

    /// Agnes API key. Accepts a single key or a comma-separated list (e.g.
    /// `"sk-1, sk-2"`), which is split into multiple pool entries — see
    /// [`AgnesConfig::effective_api_keys`]. Prefer setting via the
    /// `AGNES_API_KEY` environment variable rather than committing it to the
    /// config file.
    #[serde(default)]
    pub api_key: Option<String>,

    /// Multiple Agnes API keys used as a round-robin pool. Requests are
    /// distributed evenly across all keys. Set via the `api_keys` TOML field
    /// or the `AGNES_API_KEYS` environment variable (comma-separated).
    #[serde(default)]
    pub api_keys: Option<Vec<String>>,

    /// Request timeout in seconds for synchronous endpoints (chat, image).
    #[serde(default = "default_request_timeout")]
    pub request_timeout_secs: u64,

    /// Cooldown in seconds applied to an API key after an authentication
    /// failure (HTTP 401/403). The key is skipped by the round-robin selector
    /// until the cooldown elapses. Defaults to 600 seconds (10 minutes).
    #[serde(default = "default_key_cooldown")]
    pub key_cooldown_secs: u64,

    /// Cooldown in seconds applied to an API key after a rate-limit response
    /// (HTTP 429). Defaults to 60 seconds.
    #[serde(default = "default_key_rate_limit_cooldown")]
    pub key_rate_limit_cooldown_secs: u64,

    /// Agnes chat/text model identifier. Defaults to `MODEL_TEXT`.
    #[serde(default = "default_model_text")]
    pub model_text: String,

    /// Agnes image generation model identifier. Defaults to `MODEL_IMAGE`.
    #[serde(default = "default_model_image")]
    pub model_image: String,

    /// Agnes video generation model identifier. Defaults to `MODEL_VIDEO`.
    #[serde(default = "default_model_video")]
    pub model_video: String,

    /// MCP tool names to disable (not register with the server). Empty by
    /// default — every built-in tool is enabled. Names are matched
    /// case-sensitively against the canonical identifiers in
    /// [`crate::tools::AVAILABLE_TOOLS`]. Unknown names are ignored at
    /// registry-build time with a warning. Set via the `disabled_tools` TOML
    /// field, the `AGNES_DISABLED_TOOLS` env var (comma-separated), or the
    /// `--disable-tool` CLI flag (repeatable); all sources are merged.
    #[serde(default)]
    pub disabled_tools: Vec<String>,
}

impl fmt::Debug for AgnesConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AgnesConfig")
            .field("base_url", &self.base_url)
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .field("api_key_count", &self.api_keys.as_ref().map_or(0, Vec::len))
            .field("request_timeout_secs", &self.request_timeout_secs)
            .field("key_cooldown_secs", &self.key_cooldown_secs)
            .field(
                "key_rate_limit_cooldown_secs",
                &self.key_rate_limit_cooldown_secs,
            )
            .field("model_text", &self.model_text)
            .field("model_image", &self.model_image)
            .field("model_video", &self.model_video)
            .field("disabled_tools", &self.disabled_tools)
            .finish()
    }
}

const fn default_request_timeout() -> u64 {
    180
}

const fn default_image_recognition_fallback_enabled() -> bool {
    true
}

const fn default_image_recognition_fallback_after_secs() -> u64 {
    15
}

fn default_image_recognition_fallback_model() -> String {
    IMAGE_RECOGNITION_FALLBACK_MODEL.to_string()
}

const fn default_image_recognition_compression_enabled() -> bool {
    true
}

const fn default_image_recognition_compression_threshold_bytes() -> u64 {
    IMAGE_RECOGNITION_COMPRESSION_THRESHOLD_BYTES
}

const fn default_image_recognition_compression_max_long_edge() -> u32 {
    2048
}

const fn default_image_recognition_compression_jpeg_quality() -> u8 {
    90
}

const fn default_max_key_attempts() -> usize {
    3
}

const fn default_key_cooldown() -> u64 {
    600
}

const fn default_key_rate_limit_cooldown() -> u64 {
    60
}

pub(crate) fn default_fallback_on() -> Vec<FallbackClass> {
    vec![
        FallbackClass::Auth,
        FallbackClass::RateLimit,
        FallbackClass::Connect,
        FallbackClass::ServerError,
    ]
}

fn default_base_url() -> String {
    DEFAULT_AGNES_BASE_URL.to_string()
}

/// Default chat/text model identifier.
fn default_model_text() -> String {
    MODEL_TEXT.to_string()
}

/// Default image generation model identifier.
fn default_model_image() -> String {
    MODEL_IMAGE.to_string()
}

/// Default video generation model identifier.
fn default_model_video() -> String {
    MODEL_VIDEO.to_string()
}

impl Default for AgnesConfig {
    fn default() -> Self {
        Self {
            base_url: default_base_url(),
            api_key: None,
            api_keys: None,
            request_timeout_secs: default_request_timeout(),
            key_cooldown_secs: default_key_cooldown(),
            key_rate_limit_cooldown_secs: default_key_rate_limit_cooldown(),
            model_text: default_model_text(),
            model_image: default_model_image(),
            model_video: default_model_video(),
            disabled_tools: Vec::new(),
        }
    }
}

impl AgnesConfig {
    /// Merge all configured API keys into a single deduped pool.
    ///
    /// Sources (in order, all merged — not override semantics):
    /// 1. `agnes.api_keys` (TOML array) or `AGNES_API_KEYS` env (comma-separated)
    /// 2. `agnes.api_key` (TOML scalar) or `AGNES_API_KEY` env, or CLI `--api-key`.
    ///    The scalar form also accepts comma-separated entries for convenience.
    ///
    /// Empty strings and duplicates are dropped; the first occurrence wins.
    #[must_use]
    pub fn effective_api_keys(&self) -> Vec<String> {
        let mut keys = Vec::new();
        if let Some(list) = &self.api_keys {
            keys.extend(list.iter().cloned());
        }
        if let Some(single) = &self.api_key {
            keys.extend(split_keys(single));
        }
        dedupe_keys(keys)
    }

    /// Returns the merged, deduped list of API keys, or an error if empty.
    ///
    /// # Errors
    ///
    /// Returns a configuration error if no API key is set.
    pub fn require_api_keys(&self) -> Result<Vec<String>> {
        let keys = self.effective_api_keys();
        if keys.is_empty() {
            return Err(Error::config("agnes.api_key / agnes.api_keys is not set"));
        }
        Ok(keys)
    }
}

fn split_keys(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|key| !key.is_empty())
        .map(str::to_string)
        .collect()
}

fn dedupe_keys(keys: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    keys.into_iter()
        .map(|key| key.trim().to_string())
        .filter(|key| !key.is_empty())
        .filter(|key| seen.insert(key.clone()))
        .collect()
}

fn is_http_base_url(value: &str) -> bool {
    let value = value.trim();
    (value.starts_with("http://") || value.starts_with("https://")) && value.len() > "http://".len()
}

fn validate_identifier(kind: &str, value: &str) -> Result<()> {
    if value.is_empty()
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        return Err(Error::config(format!(
            "{kind} {value:?} must match [A-Za-z0-9_-]+"
        )));
    }
    Ok(())
}

fn validate_env_source(channel_id: &str, field: &str, value: Option<&str>) -> Result<()> {
    let Some(value) = value else {
        return Ok(());
    };
    let valid = !value.is_empty()
        && value.bytes().enumerate().all(|(index, byte)| {
            matches!(
                (index, byte),
                (0, b'A'..=b'Z' | b'a'..=b'z' | b'_')
                    | (_, b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_')
            )
        });
    if !valid {
        return Err(Error::config(format!(
            "routing.channels.{channel_id}.{field} must be a valid environment-variable name"
        )));
    }
    Ok(())
}

fn validate_failure_classes(name: &str, classes: &[FallbackClass]) -> Result<()> {
    let mut seen = Vec::with_capacity(classes.len());
    for class in classes {
        if seen.contains(class) {
            return Err(Error::config(format!(
                "{name} contains duplicate failure class {class:?}"
            )));
        }
        seen.push(*class);
    }
    Ok(())
}

fn parse_target<'a>(route_name: &str, target: &'a str) -> Result<(&'a str, &'a str)> {
    let (channel_id, model_alias) = target.split_once('.').ok_or_else(|| {
        Error::config(format!(
            "routing.routes.{route_name} target {target:?} must use channel.model"
        ))
    })?;
    if model_alias.contains('.') {
        return Err(Error::config(format!(
            "routing.routes.{route_name} target {target:?} must contain exactly one separator"
        )));
    }
    validate_identifier("routing channel reference", channel_id)?;
    validate_identifier("routing model reference", model_alias)?;
    Ok((channel_id, model_alias))
}

/// Server / transport configuration.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ServerConfig {
    /// Server name reported to MCP clients.
    #[serde(default = "default_server_name")]
    pub name: String,

    /// Bind host address.
    #[serde(default = "default_server_host")]
    pub host: String,

    /// Bind port (HTTP/SSE transports).
    #[serde(default = "default_server_port")]
    pub port: u16,

    /// Transport mode: `stdio`, `http`, `sse`, or `hybrid`.
    #[serde(default = "default_transport_mode")]
    pub transport_mode: String,
}

fn default_server_name() -> String {
    crate::NAME.to_string()
}

fn default_server_host() -> String {
    "127.0.0.1".to_string()
}

const fn default_server_port() -> u16 {
    8080
}

fn default_transport_mode() -> String {
    "stdio".to_string()
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            name: default_server_name(),
            host: default_server_host(),
            port: default_server_port(),
            transport_mode: default_transport_mode(),
        }
    }
}

/// Logging configuration.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct LoggingConfig {
    /// Log level: `trace`, `debug`, `info`, `warn`, or `error`.
    #[serde(default = "default_log_level")]
    pub level: String,
}

fn default_log_level() -> String {
    "info".to_string()
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            level: default_log_level(),
        }
    }
}

/// Shared mutex used by tests that mutate process-wide environment
/// variables. Multiple `#[test]` functions in this crate set / unset
/// `AGNES_*` env vars and call [`AppConfig::apply_env`]; without
/// serialization those tests race when the test runner schedules them on
/// different threads. Acquiring this guard at the top of each
/// env-mutating test forces them to run one at a time.
#[cfg(test)]
pub(crate) fn env_test_lock() -> std::sync::MutexGuard<'static, ()> {
    use std::sync::{Mutex, OnceLock, PoisonError};
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    // If a previous test panicked while holding the lock, recover so that
    // subsequent tests can still run.
    LOCK.get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn temp_config(content: &str) -> tempfile::NamedTempFile {
        let mut f = tempfile::NamedTempFile::new().unwrap();
        write!(f, "{content}").unwrap();
        f
    }

    #[test]
    fn parse_minimal_config() {
        let f = temp_config("[agnes]\napi_key = \"sk-test\"\n");
        let cfg = AppConfig::from_file(f.path()).unwrap();
        assert_eq!(cfg.agnes.api_key.as_deref(), Some("sk-test"));
        assert_eq!(cfg.agnes.base_url, DEFAULT_AGNES_BASE_URL);
        assert_eq!(cfg.server.transport_mode, "stdio");
    }

    #[test]
    fn parse_full_config() {
        let f = temp_config(concat!(
            "[agnes]\n",
            "base_url = \"https://example.com\"\n",
            "api_key = \"sk-test\"\n",
            "request_timeout_secs = 60\n\n",
            "[server]\n",
            "host = \"0.0.0.0\"\n",
            "port = 9000\n",
            "transport_mode = \"hybrid\"\n\n",
            "[logging]\n",
            "level = \"debug\"\n",
        ));
        let cfg = AppConfig::from_file(f.path()).unwrap();
        assert_eq!(cfg.agnes.base_url, "https://example.com");
        assert_eq!(cfg.server.port, 9000);
        assert_eq!(cfg.server.transport_mode, "hybrid");
        assert_eq!(cfg.logging.level, "debug");
    }

    #[test]
    fn validate_requires_api_key() {
        let mut cfg = AppConfig::default();
        assert!(cfg.validate().is_err());
        cfg.agnes.api_key = Some("sk-test".to_string());
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn validate_rejects_bad_base_url() {
        let mut cfg = AppConfig::default();
        cfg.agnes.api_key = Some("sk-test".to_string());
        cfg.agnes.base_url = "ftp://bad".to_string();
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn env_overrides() {
        let _env = super::env_test_lock();
        std::env::set_var("AGNES_API_KEY", "sk-env");
        std::env::set_var("AGNES_BASE_URL", "https://env.example.com/");
        let mut cfg = AppConfig::default();
        cfg.apply_env();
        assert_eq!(cfg.agnes.api_key.as_deref(), Some("sk-env"));
        assert_eq!(cfg.agnes.base_url, "https://env.example.com");
        std::env::remove_var("AGNES_API_KEY");
        std::env::remove_var("AGNES_BASE_URL");
    }

    #[test]
    fn default_models_match_constants() {
        let cfg = AgnesConfig::default();
        assert_eq!(cfg.model_text, MODEL_TEXT);
        assert_eq!(cfg.model_image, MODEL_IMAGE);
        assert_eq!(cfg.model_video, MODEL_VIDEO);
    }

    #[test]
    fn default_image_recognition_latency_fallback_matches_contract() {
        let cfg = AppConfig::default();
        assert!(cfg.image_recognition.fallback_enabled);
        assert_eq!(cfg.image_recognition.fallback_after_secs, 15);
        assert_eq!(
            cfg.image_recognition.fallback_model,
            IMAGE_RECOGNITION_FALLBACK_MODEL
        );
        assert!(cfg.image_recognition.compression_enabled);
        assert_eq!(
            cfg.image_recognition.compression_threshold_bytes,
            IMAGE_RECOGNITION_COMPRESSION_THRESHOLD_BYTES
        );
        assert_eq!(cfg.image_recognition.compression_max_long_edge, 2048);
        assert_eq!(cfg.image_recognition.compression_jpeg_quality, 90);
    }

    #[test]
    fn image_recognition_latency_fallback_parses_and_validates() {
        let cfg = AppConfig::from_toml_str(
            r#"
[agnes]
api_key = "sk-test"

[image_recognition]
fallback_enabled = true
fallback_after_secs = 7
fallback_model = "custom-fallback"
compression_enabled = true
compression_threshold_bytes = 2048
compression_max_long_edge = 1600
compression_jpeg_quality = 92
"#,
        )
        .expect("image recognition fallback config");
        assert_eq!(cfg.image_recognition.fallback_after_secs, 7);
        assert_eq!(cfg.image_recognition.fallback_model, "custom-fallback");
        assert_eq!(cfg.image_recognition.compression_threshold_bytes, 2048);
        assert_eq!(cfg.image_recognition.compression_max_long_edge, 1600);
        assert_eq!(cfg.image_recognition.compression_jpeg_quality, 92);
        cfg.validate().expect("valid fallback config");

        let mut invalid = cfg;
        invalid.image_recognition.fallback_after_secs = 0;
        assert!(invalid
            .validate()
            .expect_err("zero delay must fail")
            .to_string()
            .contains("fallback_after_secs"));
    }

    #[test]
    fn parse_config_with_custom_models() {
        let f = temp_config(concat!(
            "[agnes]\n",
            "api_key = \"sk-test\"\n",
            "model_text = \"custom-text\"\n",
            "model_image = \"custom-image\"\n",
            "model_video = \"custom-video\"\n",
        ));
        let cfg = AppConfig::from_file(f.path()).unwrap();
        assert_eq!(cfg.agnes.model_text, "custom-text");
        assert_eq!(cfg.agnes.model_image, "custom-image");
        assert_eq!(cfg.agnes.model_video, "custom-video");
    }

    #[test]
    fn env_overrides_models() {
        let _env = super::env_test_lock();
        std::env::set_var("AGNES_MODEL_TEXT", "env-text");
        std::env::set_var("AGNES_MODEL_IMAGE", "env-image");
        std::env::set_var("AGNES_MODEL_VIDEO", "env-video");
        let mut cfg = AppConfig::default();
        cfg.apply_env();
        assert_eq!(cfg.agnes.model_text, "env-text");
        assert_eq!(cfg.agnes.model_image, "env-image");
        assert_eq!(cfg.agnes.model_video, "env-video");
        std::env::remove_var("AGNES_MODEL_TEXT");
        std::env::remove_var("AGNES_MODEL_IMAGE");
        std::env::remove_var("AGNES_MODEL_VIDEO");
    }

    #[test]
    fn effective_api_keys_single() {
        let cfg = AgnesConfig {
            api_key: Some("sk-1".to_string()),
            ..AgnesConfig::default()
        };
        assert_eq!(cfg.effective_api_keys(), vec!["sk-1".to_string()]);
    }

    #[test]
    fn effective_api_keys_comma_separated() {
        let cfg = AgnesConfig {
            api_key: Some("sk-1, sk-2 , sk-3".to_string()),
            ..AgnesConfig::default()
        };
        assert_eq!(
            cfg.effective_api_keys(),
            vec!["sk-1".to_string(), "sk-2".to_string(), "sk-3".to_string()]
        );
    }

    #[test]
    fn effective_api_keys_dedup_preserves_order() {
        let cfg = AgnesConfig {
            api_keys: Some(vec!["sk-1".to_string(), "sk-2".to_string()]),
            api_key: Some("sk-2, sk-3".to_string()),
            ..AgnesConfig::default()
        };
        assert_eq!(
            cfg.effective_api_keys(),
            vec!["sk-1".to_string(), "sk-2".to_string(), "sk-3".to_string()]
        );
    }

    #[test]
    fn effective_api_keys_filters_empty() {
        let cfg = AgnesConfig {
            api_keys: Some(vec![
                "sk-1".to_string(),
                String::new(),
                "  ".to_string(),
                "sk-2".to_string(),
            ]),
            ..AgnesConfig::default()
        };
        assert_eq!(
            cfg.effective_api_keys(),
            vec!["sk-1".to_string(), "sk-2".to_string()]
        );
    }

    #[test]
    fn effective_api_keys_empty_when_unconfigured() {
        let cfg = AgnesConfig::default();
        assert!(cfg.effective_api_keys().is_empty());
    }

    #[test]
    fn require_api_keys_errors_when_empty() {
        let cfg = AgnesConfig::default();
        assert!(cfg.require_api_keys().is_err());
    }

    #[test]
    fn require_api_keys_ok_with_pool() {
        let cfg = AgnesConfig {
            api_keys: Some(vec!["sk-1".to_string(), "sk-2".to_string()]),
            ..AgnesConfig::default()
        };
        assert_eq!(cfg.require_api_keys().unwrap().len(), 2);
    }

    #[test]
    fn validate_accepts_api_keys() {
        let mut cfg = AppConfig::default();
        cfg.agnes.api_keys = Some(vec!["sk-1".to_string(), "sk-2".to_string()]);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn env_multi_keys_overrides() {
        let _env = super::env_test_lock();
        std::env::set_var("AGNES_API_KEYS", "sk-a, sk-b , sk-c");
        let mut cfg = AppConfig::default();
        cfg.apply_env();
        let expected: Vec<String> = ["sk-a", "sk-b", "sk-c"]
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        assert_eq!(cfg.agnes.api_keys, Some(expected));
        std::env::remove_var("AGNES_API_KEYS");
    }

    #[test]
    fn default_cooldowns_match_constants() {
        let cfg = AgnesConfig::default();
        assert_eq!(cfg.key_cooldown_secs, 600);
        assert_eq!(cfg.key_rate_limit_cooldown_secs, 60);
    }

    #[test]
    fn parse_config_with_cooldowns() {
        let f = temp_config(concat!(
            "[agnes]\n",
            "api_key = \"sk-test\"\n",
            "key_cooldown_secs = 120\n",
            "key_rate_limit_cooldown_secs = 30\n",
        ));
        let cfg = AppConfig::from_file(f.path()).unwrap();
        assert_eq!(cfg.agnes.key_cooldown_secs, 120);
        assert_eq!(cfg.agnes.key_rate_limit_cooldown_secs, 30);
    }

    #[test]
    fn env_overrides_cooldowns() {
        let _env = super::env_test_lock();
        std::env::set_var("AGNES_KEY_COOLDOWN_SECS", "999");
        std::env::set_var("AGNES_KEY_RATE_LIMIT_COOLDOWN_SECS", "111");
        let mut cfg = AppConfig::default();
        cfg.apply_env();
        assert_eq!(cfg.agnes.key_cooldown_secs, 999);
        assert_eq!(cfg.agnes.key_rate_limit_cooldown_secs, 111);
        std::env::remove_var("AGNES_KEY_COOLDOWN_SECS");
        std::env::remove_var("AGNES_KEY_RATE_LIMIT_COOLDOWN_SECS");
    }

    fn routing_toml() -> String {
        r#"
[routing.fallback]
on = ["auth", "rate_limit", "connect", "server_error"]

[routing.channels.primary]
base_url = "https://primary.example.com"
api_keys = ["primary-a", "primary-b"]

[routing.channels.primary.models.vision]
name = "primary-vision"
capabilities = ["chat", "vision"]

[routing.channels.primary.models.image]
name = "primary-image"
capabilities = ["image_generation"]

[routing.channels.primary.models.video]
name = "primary-video"
capabilities = ["video_generation"]

[routing.channels.backup]
base_url = "https://backup.example.com"
api_key = "backup-key"

[routing.channels.backup.models.vision]
name = "backup-vision"
capabilities = ["chat", "vision"]

[routing.channels.backup.models.image]
name = "backup-image"
capabilities = ["image_generation"]

[routing.channels.backup.models.video]
name = "backup-video"
capabilities = ["video_generation"]

[routing.routes.image_recognition]
targets = ["primary.vision", "backup.vision"]

[routing.routes.prompt_enhancement]
targets = ["primary.vision", "backup.vision"]

[routing.routes.image_generation]
targets = ["primary.image", "backup.image"]

[routing.routes.video_generation]
targets = ["primary.video", "backup.video"]
on = ["auth", "rate_limit", "connect"]
"#
        .to_string()
    }

    fn valid_routing_config() -> AppConfig {
        AppConfig::from_toml_str(&routing_toml()).expect("routing TOML")
    }

    #[test]
    fn routing_config_parses_and_validates() {
        let cfg = valid_routing_config();
        assert!(cfg.routing.is_some());
        assert!(cfg.validate().is_ok());
        assert_eq!(cfg.routing.as_ref().expect("routing").channels.len(), 2);
    }

    #[test]
    fn app_config_serialization_preserves_exclusive_mode() {
        let routing = valid_routing_config();
        let serialized = toml::to_string(&routing).expect("serialize routing config");
        assert!(serialized.contains("[routing"));
        assert!(!serialized.contains("[agnes]"));
        let reparsed = AppConfig::from_toml_str(&serialized).expect("reparse routing config");
        assert!(reparsed.routing.is_some());

        let mut legacy = AppConfig::default();
        legacy.agnes.api_key = Some("legacy-key".to_string());
        let serialized = toml::to_string(&legacy).expect("serialize legacy config");
        assert!(serialized.contains("[agnes]"));
        assert!(!serialized.contains("[routing"));
        let reparsed = AppConfig::from_toml_str(&serialized).expect("reparse legacy config");
        assert!(reparsed.routing.is_none());
    }

    #[test]
    fn routing_rejects_mixed_legacy_upstream_mode() {
        let mixed = format!("[agnes]\napi_key = \"legacy-secret\"\n{}", routing_toml());
        let error = AppConfig::from_toml_str(&mixed)
            .expect_err("mixed mode must fail")
            .to_string();
        assert!(error.contains("[agnes]"));
        assert!(error.contains("[routing]"));
        assert!(!error.contains("legacy-secret"));
    }

    #[test]
    fn routing_mode_ignores_legacy_upstream_environment() {
        let _env = super::env_test_lock();
        std::env::set_var("AGNES_API_KEY", "legacy-env-secret");
        std::env::set_var("AGNES_BASE_URL", "https://legacy-env.example.com");
        std::env::set_var("AGNES_MODEL_TEXT", "legacy-env-model");
        std::env::set_var("AGNES_MCP_PORT", "9012");

        let mut cfg = valid_routing_config();
        cfg.apply_env();

        assert!(cfg.agnes.api_key.is_none());
        assert_eq!(cfg.agnes.base_url, DEFAULT_AGNES_BASE_URL);
        assert_eq!(cfg.agnes.model_text, MODEL_TEXT);
        assert_eq!(cfg.server.port, 9012);

        std::env::remove_var("AGNES_API_KEY");
        std::env::remove_var("AGNES_BASE_URL");
        std::env::remove_var("AGNES_MODEL_TEXT");
        std::env::remove_var("AGNES_MCP_PORT");
    }

    #[test]
    fn channel_secret_sources_merge_trim_and_dedupe() {
        let _env = super::env_test_lock();
        std::env::set_var("TEST_ROUTING_KEYS", " env-a, inline-b, env-b ");
        std::env::set_var("TEST_ROUTING_KEY", "env-c");
        let channel: ChannelConfig = toml::from_str(
            r#"
base_url = "https://example.com"
api_keys = [" inline-a ", "inline-b"]
api_key = "inline-c, inline-a"
api_keys_env = "TEST_ROUTING_KEYS"
api_key_env = "TEST_ROUTING_KEY"
"#,
        )
        .expect("channel config");

        assert_eq!(
            channel.effective_api_keys(),
            ["inline-a", "inline-b", "inline-c", "env-a", "env-b", "env-c"]
        );

        std::env::remove_var("TEST_ROUTING_KEYS");
        std::env::remove_var("TEST_ROUTING_KEY");
    }

    #[test]
    fn routing_validation_rejects_bad_references_and_values() {
        let mut cfg = valid_routing_config();
        let routing = cfg.routing.as_mut().expect("routing");
        routing
            .routes
            .image_recognition
            .as_mut()
            .expect("route")
            .targets = vec!["primary.missing".to_string()];
        assert!(cfg
            .validate()
            .unwrap_err()
            .to_string()
            .contains("unknown model"));

        let mut cfg = valid_routing_config();
        let routing = cfg.routing.as_mut().expect("routing");
        routing
            .routes
            .image_generation
            .as_mut()
            .expect("route")
            .targets = vec!["primary.vision".to_string()];
        assert!(cfg
            .validate()
            .unwrap_err()
            .to_string()
            .contains("ImageGeneration"));

        let mut cfg = valid_routing_config();
        cfg.routing
            .as_mut()
            .expect("routing")
            .channels
            .get_mut("primary")
            .expect("primary")
            .max_key_attempts = 0;
        assert!(cfg
            .validate()
            .unwrap_err()
            .to_string()
            .contains("max_key_attempts"));
    }

    #[test]
    fn routing_validation_rejects_duplicate_and_malformed_targets() {
        let mut cfg = valid_routing_config();
        let route = cfg
            .routing
            .as_mut()
            .expect("routing")
            .routes
            .image_recognition
            .as_mut()
            .expect("route");
        route.targets = vec!["primary.vision".to_string(), "primary.vision".to_string()];
        assert!(cfg
            .validate()
            .unwrap_err()
            .to_string()
            .contains("duplicate target"));

        let mut cfg = valid_routing_config();
        cfg.routing
            .as_mut()
            .expect("routing")
            .routes
            .image_recognition
            .as_mut()
            .expect("route")
            .targets = vec!["primary.vision.extra".to_string()];
        assert!(cfg
            .validate()
            .unwrap_err()
            .to_string()
            .contains("exactly one separator"));
    }

    #[test]
    fn routing_debug_output_redacts_inline_keys() {
        let cfg = valid_routing_config();
        let debug = format!("{cfg:?}");
        for secret in ["primary-a", "primary-b", "backup-key"] {
            assert!(!debug.contains(secret), "debug leaked {secret}");
        }
        assert!(debug.contains("[REDACTED]"));
    }

    #[test]
    fn routing_rejects_unknown_enum_values_during_parse() {
        let bad_failure = routing_toml().replace(
            "on = [\"auth\", \"rate_limit\", \"connect\", \"server_error\"]",
            "on = [\"not_a_failure\"]",
        );
        assert!(AppConfig::from_toml_str(&bad_failure).is_err());

        let bad_capability = routing_toml().replace(
            "capabilities = [\"chat\", \"vision\"]",
            "capabilities = [\"telepathy\"]",
        );
        assert!(AppConfig::from_toml_str(&bad_capability).is_err());
    }
}

#[cfg(test)]
mod disabled_tools_tests {
    use super::*;
    use std::io::Write;

    fn temp_config(content: &str) -> tempfile::NamedTempFile {
        let mut f = tempfile::NamedTempFile::new().unwrap();
        write!(f, "{content}").unwrap();
        f
    }

    #[test]
    fn default_disabled_tools_empty() {
        let cfg = AgnesConfig::default();
        assert!(cfg.disabled_tools.is_empty());
    }

    #[test]
    fn parse_disabled_tools_from_toml() {
        let f = temp_config(concat!(
            "[agnes]\n",
            "api_key = \"sk-test\"\n",
            "disabled_tools = [\"agnes_generate_video\", \"agnes_video_status\"]\n",
        ));
        let cfg = AppConfig::from_file(f.path()).unwrap();
        assert_eq!(
            cfg.agnes.disabled_tools,
            vec![
                "agnes_generate_video".to_string(),
                "agnes_video_status".to_string()
            ]
        );
    }

    #[test]
    fn env_overrides_disabled_tools() {
        let _env = super::env_test_lock();
        std::env::set_var(
            "AGNES_DISABLED_TOOLS",
            "agnes_generate_image, agnes_video_status",
        );
        let mut cfg = AppConfig::default();
        cfg.apply_env();
        assert_eq!(
            cfg.agnes.disabled_tools,
            vec![
                "agnes_generate_image".to_string(),
                "agnes_video_status".to_string()
            ]
        );
        std::env::remove_var("AGNES_DISABLED_TOOLS");
    }

    #[test]
    fn env_disabled_tools_empty_string_keeps_default() {
        let _env = super::env_test_lock();
        std::env::set_var("AGNES_DISABLED_TOOLS", "");
        let mut cfg = AppConfig::default();
        cfg.apply_env();
        assert!(cfg.agnes.disabled_tools.is_empty());
        std::env::remove_var("AGNES_DISABLED_TOOLS");
    }

    #[test]
    fn env_disabled_tools_filters_empty_entries() {
        let _env = super::env_test_lock();
        std::env::set_var(
            "AGNES_DISABLED_TOOLS",
            "agnes_generate_image, ,  ,agnes_video_status",
        );
        let mut cfg = AppConfig::default();
        cfg.apply_env();
        assert_eq!(
            cfg.agnes.disabled_tools,
            vec![
                "agnes_generate_image".to_string(),
                "agnes_video_status".to_string()
            ]
        );
        std::env::remove_var("AGNES_DISABLED_TOOLS");
    }
}
