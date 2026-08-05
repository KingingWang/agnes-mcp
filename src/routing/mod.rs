//! Resolved upstream routing configuration.
//!
//! Configuration is normalized once at startup into immutable channels and
//! ordered route targets. Runtime request code can therefore select an atomic
//! `(base_url, api_key, model)` tuple without re-parsing user configuration.

use crate::config::{
    default_fallback_on, AgnesConfig, AppConfig, ChannelConfig, FallbackClass, ModelCapability,
    RouteConfig, RoutingConfig,
};
use crate::error::{Error, Result};
use serde::Serialize;
use std::fmt;

/// Logical upstream operation selected by an MCP tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RouteKind {
    /// Multimodal image understanding through chat completions.
    ImageRecognition,
    /// Internal chat completion used to expand image/video prompts.
    PromptEnhancement,
    /// Image generation.
    ImageGeneration,
    /// Asynchronous video task creation.
    VideoGeneration,
}

impl RouteKind {
    /// Stable configuration key for this route.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ImageRecognition => "image_recognition",
            Self::PromptEnhancement => "prompt_enhancement",
            Self::ImageGeneration => "image_generation",
            Self::VideoGeneration => "video_generation",
        }
    }

    /// Capability required from every model referenced by this route.
    #[must_use]
    pub const fn required_capability(self) -> ModelCapability {
        match self {
            Self::ImageRecognition => ModelCapability::Vision,
            Self::PromptEnhancement => ModelCapability::Chat,
            Self::ImageGeneration => ModelCapability::ImageGeneration,
            Self::VideoGeneration => ModelCapability::VideoGeneration,
        }
    }

    /// Fixed v1 endpoint path for this operation.
    #[must_use]
    pub const fn endpoint_path(self) -> &'static str {
        match self {
            Self::ImageRecognition | Self::PromptEnhancement => "/v1/chat/completions",
            Self::ImageGeneration => "/v1/images/generations",
            Self::VideoGeneration => "/v1/videos",
        }
    }
}

/// API key wrapper whose debug representation never exposes the secret.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretString(String);

impl SecretString {
    /// Wrap a resolved secret value.
    #[must_use]
    pub fn new(value: String) -> Self {
        Self(value)
    }

    /// Borrow the secret for the Authorization header.
    pub(crate) fn expose_secret(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("[REDACTED]")
    }
}

/// One normalized upstream channel.
#[derive(Clone)]
pub struct ResolvedChannel {
    /// Stable user-facing channel id.
    pub id: String,
    /// Normalized base URL without a trailing slash.
    pub base_url: String,
    /// Resolved key pool.
    pub api_keys: Vec<SecretString>,
    /// Per-request timeout.
    pub request_timeout_secs: u64,
    /// Maximum real key attempts for one target.
    pub max_key_attempts: usize,
    /// Cooldown after HTTP 401/403.
    pub auth_cooldown_secs: u64,
    /// Cooldown after HTTP 429.
    pub rate_limit_cooldown_secs: u64,
}

impl fmt::Debug for ResolvedChannel {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ResolvedChannel")
            .field("id", &self.id)
            .field("base_url", &self.base_url)
            .field("api_key_count", &self.api_keys.len())
            .field("request_timeout_secs", &self.request_timeout_secs)
            .field("max_key_attempts", &self.max_key_attempts)
            .field("auth_cooldown_secs", &self.auth_cooldown_secs)
            .field("rate_limit_cooldown_secs", &self.rate_limit_cooldown_secs)
            .finish()
    }
}

/// One resolved model target inside an ordered route.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedTarget {
    /// Index into [`ResolvedRoutingConfig::channels`].
    pub channel_idx: usize,
    /// Stable model alias from configuration.
    pub model_alias: String,
    /// Upstream model identifier injected into the request body.
    pub upstream_model_name: String,
    /// Declared capabilities copied from the channel-local model definition.
    pub capabilities: Vec<ModelCapability>,
}

/// One ordered route and its effective fallback policy.
#[derive(Debug, Clone)]
pub struct ResolvedRoute {
    /// Ordered primary + fallback targets.
    pub targets: Vec<ResolvedTarget>,
    /// Failure classes that advance to the next target.
    pub fallback_on: Vec<FallbackClass>,
    /// Explicit second gate for possibly-delivered requests.
    pub allow_ambiguous_transport: bool,
}

impl ResolvedRoute {
    /// Whether this route permits fallback for the classified failure.
    #[must_use]
    pub fn allows(&self, failure: FallbackClass) -> bool {
        if failure == FallbackClass::AmbiguousTransport && !self.allow_ambiguous_transport {
            return false;
        }
        self.fallback_on.contains(&failure)
    }
}

/// Fully normalized immutable routing configuration.
#[derive(Debug, Clone)]
pub struct ResolvedRoutingConfig {
    /// Resolved channels referenced by route targets.
    pub channels: Vec<ResolvedChannel>,
    image_recognition: Option<ResolvedRoute>,
    prompt_enhancement: Option<ResolvedRoute>,
    image_generation: Option<ResolvedRoute>,
    video_generation: Option<ResolvedRoute>,
}

impl ResolvedRoutingConfig {
    /// Normalize either new routing configuration or the legacy `[agnes]`
    /// section into one runtime representation.
    ///
    /// # Errors
    ///
    /// Returns a configuration error if keys or route references cannot be
    /// resolved.
    pub fn from_app(config: &AppConfig) -> Result<Self> {
        if let Some(routing) = &config.routing {
            Self::from_routing(routing)
        } else {
            config.validate()?;
            Self::from_legacy(&config.agnes)
        }
    }

    /// Normalize a legacy single-channel configuration.
    ///
    /// # Errors
    ///
    /// Returns an error if the legacy key pool is empty.
    pub fn from_legacy(config: &AgnesConfig) -> Result<Self> {
        let api_keys = config
            .require_api_keys()?
            .into_iter()
            .map(SecretString::new)
            .collect();
        let channel = ResolvedChannel {
            id: "legacy".to_string(),
            base_url: config.base_url.trim_end_matches('/').to_string(),
            api_keys,
            request_timeout_secs: config.request_timeout_secs,
            max_key_attempts: 3,
            auth_cooldown_secs: config.key_cooldown_secs,
            rate_limit_cooldown_secs: config.key_rate_limit_cooldown_secs,
        };
        let fallback_on = default_fallback_on();
        let target = |model_alias: &str,
                      upstream_model_name: &str,
                      capabilities: Vec<ModelCapability>| ResolvedTarget {
            channel_idx: 0,
            model_alias: model_alias.to_string(),
            upstream_model_name: upstream_model_name.to_string(),
            capabilities,
        };
        Ok(Self {
            channels: vec![channel],
            image_recognition: Some(ResolvedRoute {
                targets: vec![target(
                    "text",
                    &config.model_text,
                    vec![ModelCapability::Chat, ModelCapability::Vision],
                )],
                fallback_on: fallback_on.clone(),
                allow_ambiguous_transport: false,
            }),
            prompt_enhancement: Some(ResolvedRoute {
                targets: vec![target(
                    "text",
                    &config.model_text,
                    vec![ModelCapability::Chat, ModelCapability::Vision],
                )],
                fallback_on: fallback_on.clone(),
                allow_ambiguous_transport: false,
            }),
            image_generation: Some(ResolvedRoute {
                targets: vec![target(
                    "image",
                    &config.model_image,
                    vec![ModelCapability::ImageGeneration],
                )],
                fallback_on: fallback_on.clone(),
                allow_ambiguous_transport: false,
            }),
            video_generation: Some(ResolvedRoute {
                targets: vec![target(
                    "video",
                    &config.model_video,
                    vec![ModelCapability::VideoGeneration],
                )],
                fallback_on,
                allow_ambiguous_transport: false,
            }),
        })
    }

    /// Normalize explicit channel/model/routes configuration.
    ///
    /// # Errors
    ///
    /// Returns a configuration error for unresolved keys or target references.
    pub fn from_routing(config: &RoutingConfig) -> Result<Self> {
        config.validate()?;
        let mut channels = Vec::with_capacity(config.channels.len());
        let mut channel_ids = std::collections::HashMap::with_capacity(config.channels.len());
        for (channel_id, channel) in &config.channels {
            let idx = channels.len();
            channel_ids.insert(channel_id.as_str(), idx);
            channels.push(resolve_channel(channel_id, channel)?);
        }

        let resolve =
            |kind: RouteKind, route: &Option<RouteConfig>| -> Result<Option<ResolvedRoute>> {
                route
                    .as_ref()
                    .map(|route| resolve_route(kind, route, config, &channels, &channel_ids))
                    .transpose()
            };

        Ok(Self {
            image_recognition: resolve(
                RouteKind::ImageRecognition,
                &config.routes.image_recognition,
            )?,
            prompt_enhancement: resolve(
                RouteKind::PromptEnhancement,
                &config.routes.prompt_enhancement,
            )?,
            image_generation: resolve(RouteKind::ImageGeneration, &config.routes.image_generation)?,
            video_generation: resolve(RouteKind::VideoGeneration, &config.routes.video_generation)?,
            channels,
        })
    }

    /// Borrow a resolved route.
    ///
    /// # Errors
    ///
    /// Returns an actionable configuration error when an optional route was not
    /// configured.
    pub fn route(&self, kind: RouteKind) -> Result<&ResolvedRoute> {
        let route = match kind {
            RouteKind::ImageRecognition => &self.image_recognition,
            RouteKind::PromptEnhancement => &self.prompt_enhancement,
            RouteKind::ImageGeneration => &self.image_generation,
            RouteKind::VideoGeneration => &self.video_generation,
        };
        route.as_ref().ok_or_else(|| {
            Error::config(format!(
                "routing.routes.{} is not configured",
                kind.as_str()
            ))
        })
    }

    /// Borrow the primary target for a route.
    ///
    /// # Errors
    ///
    /// Returns an error when the route is not configured.
    pub fn primary_target(&self, kind: RouteKind) -> Result<&ResolvedTarget> {
        self.route(kind)?
            .targets
            .first()
            .ok_or_else(|| Error::config(format!("routing route {} is empty", kind.as_str())))
    }
}

/// Sanitized identity of the target that served a request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ServedBy {
    /// Logical operation.
    pub route: RouteKind,
    /// Stable channel id.
    pub channel_id: String,
    /// Numeric channel index into resolved channels.
    pub channel_idx: usize,
    /// Stable channel-local model alias.
    pub model_alias: String,
    /// Upstream model identifier.
    pub upstream_model_name: String,
    /// Numeric key position, never the key value.
    pub key_index: usize,
    /// Zero-based position inside the ordered route.
    pub target_ordinal: usize,
}

/// Decoded response plus sanitized routing metadata.
#[derive(Debug, Clone)]
pub struct RoutedResponse<T> {
    /// Decoded upstream value.
    pub value: T,
    /// Target identity used for the successful response.
    pub served_by: ServedBy,
}

/// Full in-process affinity for an asynchronous video task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskBinding {
    /// Index into immutable resolved channels.
    pub channel_idx: usize,
    /// Numeric key position in that channel.
    pub key_idx: usize,
    /// Stable model alias used to create the task.
    pub model_alias: String,
}

fn resolve_channel(channel_id: &str, config: &ChannelConfig) -> Result<ResolvedChannel> {
    let keys = config.effective_api_keys();
    if keys.is_empty() {
        return Err(Error::config(format!(
            "routing channel {channel_id:?} resolves to zero API keys"
        )));
    }
    Ok(ResolvedChannel {
        id: channel_id.to_string(),
        base_url: config.base_url.trim_end_matches('/').to_string(),
        api_keys: keys.into_iter().map(SecretString::new).collect(),
        request_timeout_secs: config.request_timeout_secs,
        max_key_attempts: config.max_key_attempts,
        auth_cooldown_secs: config.auth_cooldown_secs,
        rate_limit_cooldown_secs: config.rate_limit_cooldown_secs,
    })
}

fn resolve_route(
    kind: RouteKind,
    route: &RouteConfig,
    config: &RoutingConfig,
    channels: &[ResolvedChannel],
    channel_indices: &std::collections::HashMap<&str, usize>,
) -> Result<ResolvedRoute> {
    if route.targets.is_empty() {
        return Err(Error::config(format!(
            "routing.routes.{} must contain at least one target",
            kind.as_str()
        )));
    }

    let mut targets = Vec::with_capacity(route.targets.len());
    let mut seen = std::collections::HashSet::with_capacity(route.targets.len());
    for target_ref in &route.targets {
        if !seen.insert(target_ref) {
            return Err(Error::config(format!(
                "routing.routes.{} contains duplicate target {target_ref:?}",
                kind.as_str()
            )));
        }
        let (channel_id, model_alias) = target_ref.split_once('.').ok_or_else(|| {
            Error::config(format!(
                "routing.routes.{} target {target_ref:?} must use channel.model",
                kind.as_str()
            ))
        })?;
        if model_alias.contains('.') {
            return Err(Error::config(format!(
                "routing.routes.{} target {target_ref:?} must contain exactly one separator",
                kind.as_str()
            )));
        }
        let channel_idx = *channel_indices.get(channel_id).ok_or_else(|| {
            Error::config(format!(
                "routing.routes.{} references unknown channel {channel_id:?}",
                kind.as_str()
            ))
        })?;
        let model = config.channels[channel_id]
            .models
            .get(model_alias)
            .ok_or_else(|| {
                Error::config(format!(
                    "routing.routes.{} references unknown model {target_ref:?}",
                    kind.as_str()
                ))
            })?;
        let required_capability = kind.required_capability();
        if !model.capabilities.contains(&required_capability) {
            return Err(Error::config(format!(
                "routing.routes.{} target {target_ref:?} requires capability {:?}",
                kind.as_str(),
                required_capability
            )));
        }
        debug_assert_eq!(channels[channel_idx].id, channel_id);
        targets.push(ResolvedTarget {
            channel_idx,
            model_alias: model_alias.to_string(),
            upstream_model_name: model.name.clone(),
            capabilities: model.capabilities.clone(),
        });
    }

    Ok(ResolvedRoute {
        targets,
        fallback_on: route
            .on
            .clone()
            .unwrap_or_else(|| config.fallback.on.clone()),
        allow_ambiguous_transport: config.fallback.allow_ambiguous_transport,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_config_normalizes_to_expected_routes() {
        let legacy = AgnesConfig {
            base_url: "https://legacy.example.com/".to_string(),
            api_keys: Some(vec!["legacy-a".to_string(), "legacy-b".to_string()]),
            model_text: "legacy-text".to_string(),
            model_image: "legacy-image".to_string(),
            model_video: "legacy-video".to_string(),
            ..AgnesConfig::default()
        };

        let routing = ResolvedRoutingConfig::from_legacy(&legacy).expect("legacy routing");
        assert_eq!(routing.channels.len(), 1);
        assert_eq!(routing.channels[0].id, "legacy");
        assert_eq!(routing.channels[0].base_url, "https://legacy.example.com");
        assert_eq!(routing.channels[0].api_keys.len(), 2);

        let recognition = routing
            .route(RouteKind::ImageRecognition)
            .expect("recognition route");
        assert_eq!(recognition.targets[0].model_alias, "text");
        assert_eq!(recognition.targets[0].upstream_model_name, "legacy-text");
        assert_eq!(
            recognition.targets[0].capabilities,
            vec![ModelCapability::Chat, ModelCapability::Vision]
        );
        assert_eq!(
            routing
                .route(RouteKind::PromptEnhancement)
                .expect("prompt route")
                .targets[0]
                .model_alias,
            "text"
        );
        assert_eq!(
            routing
                .route(RouteKind::ImageGeneration)
                .expect("image route")
                .targets[0]
                .upstream_model_name,
            "legacy-image"
        );
        assert_eq!(
            routing
                .route(RouteKind::VideoGeneration)
                .expect("video route")
                .targets[0]
                .upstream_model_name,
            "legacy-video"
        );
    }

    #[test]
    fn routing_config_resolves_channel_model_refs_in_order() {
        let config = AppConfig::from_toml_str(
            r#"
[routing.channels.primary]
base_url = "https://primary.example.com/"
api_keys = ["primary-a", "primary-b"]

[routing.channels.primary.models.vision]
name = "primary-model"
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
name = "backup-model"
capabilities = ["chat", "vision"]

[routing.channels.backup.models.image]
name = "backup-image"
capabilities = ["image_generation"]

[routing.channels.backup.models.video]
name = "backup-video"
capabilities = ["video_generation"]

[routing.routes.image_recognition]
targets = ["primary.vision", "backup.vision"]

[routing.routes.image_generation]
targets = ["primary.image", "backup.image"]

[routing.routes.video_generation]
targets = ["primary.video", "backup.video"]
"#,
        )
        .expect("routing config");
        config.validate().expect("valid routing");

        let resolved = ResolvedRoutingConfig::from_app(&config).expect("resolved routing");
        let route = resolved
            .route(RouteKind::ImageRecognition)
            .expect("recognition route");
        assert_eq!(route.targets.len(), 2);
        let first = &route.targets[0];
        let second = &route.targets[1];
        assert_eq!(resolved.channels[first.channel_idx].id, "primary");
        assert_eq!(first.model_alias, "vision");
        assert_eq!(first.upstream_model_name, "primary-model");
        assert!(first.capabilities.contains(&ModelCapability::Vision));
        assert_eq!(resolved.channels[second.channel_idx].id, "backup");
        assert_eq!(second.upstream_model_name, "backup-model");
    }

    #[test]
    fn ambiguous_transport_requires_policy_and_second_gate() {
        let route = ResolvedRoute {
            targets: Vec::new(),
            fallback_on: vec![FallbackClass::AmbiguousTransport],
            allow_ambiguous_transport: false,
        };
        assert!(!route.allows(FallbackClass::AmbiguousTransport));

        let enabled = ResolvedRoute {
            allow_ambiguous_transport: true,
            ..route
        };
        assert!(enabled.allows(FallbackClass::AmbiguousTransport));
        assert!(!enabled.allows(FallbackClass::Timeout));
    }

    #[test]
    fn resolved_routing_debug_redacts_all_keys() {
        let legacy = AgnesConfig {
            api_key: Some("legacy-secret".to_string()),
            ..AgnesConfig::default()
        };
        let resolved = ResolvedRoutingConfig::from_legacy(&legacy).expect("resolved routing");
        let debug = format!("{resolved:?}");
        assert!(!debug.contains("legacy-secret"));
        assert!(debug.contains("api_key_count"));
    }
}
