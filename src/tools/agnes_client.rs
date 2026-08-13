//! HTTP client for the Agnes AI API.
//!
//! Wraps [`reqwest`] with ordered channel/model routes, per-channel
//! round-robin key pools, timeouts, and normalized error responses.
//!
//! Video task affinity: Agnes ties each video `task_id` to the channel and API
//! key that created it. The client records a full [`TaskBinding`] and reuses
//! exactly that channel/key for every subsequent status query.
//!
//! Multi-key retry & cooldown: when an API key returns HTTP 429 (rate
//! limited) or 401/403 (auth failure), it is cooled down for a configurable
//! duration and the request is retried on the next healthy key. Video task
//! queries are pinned to the creating key and never retried on a different key.

use crate::config::{AgnesConfig, AppConfig, FallbackClass, ImageRecognitionConfig};
use crate::error::{Error, Result};
use crate::routing::{ResolvedRoutingConfig, RouteKind, RoutedResponse, ServedBy, TaskBinding};
use reqwest::{Client, Method};
use serde::Serialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::RwLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Per-key health state used by the retry/cooldown layer.
///
/// `cooldown_until` is a unix timestamp in seconds; `0` means the key is
/// healthy. Updates are atomic so concurrent requests can read/write safely
/// without locking.
#[derive(Debug, Default)]
struct KeyHealth {
    cooldown_until: AtomicU64,
    cooldown_class: AtomicU8,
}

impl KeyHealth {
    /// Returns `true` when the key is usable (cooldown expired or never set).
    fn is_available(&self) -> bool {
        let until = self.cooldown_until.load(Ordering::Relaxed);
        until == 0 || unix_now() >= until
    }

    /// The failure class that caused the current cooldown, if any.
    fn cooldown_class(&self) -> Option<FallbackClass> {
        if self.is_available() {
            return None;
        }
        decode_cooldown_class(self.cooldown_class.load(Ordering::Relaxed))
    }

    /// Seconds remaining until the cooldown elapses, or `0` if available.
    fn secs_remaining(&self) -> u64 {
        let until = self.cooldown_until.load(Ordering::Relaxed);
        if until == 0 {
            return 0;
        }
        until.saturating_sub(unix_now())
    }
}

/// Encode a [`FallbackClass`] as a compact atomic-storable value.
const fn encode_cooldown_class(class: FallbackClass) -> u8 {
    match class {
        FallbackClass::Auth => 1,
        FallbackClass::RateLimit => 2,
        _ => 0,
    }
}

/// Reverse [`encode_cooldown_class`].
const fn decode_cooldown_class(value: u8) -> Option<FallbackClass> {
    match value {
        1 => Some(FallbackClass::Auth),
        2 => Some(FallbackClass::RateLimit),
        _ => None,
    }
}

/// Current unix timestamp in seconds.
fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Mutable runtime state for one immutable resolved channel.
struct ChannelRuntime {
    http: Client,
    next_key: AtomicUsize,
    /// Per-key health state, parallel to the resolved channel key pool.
    key_health: Vec<KeyHealth>,
}

/// A failed target attempt with policy-relevant structured facts.
struct AttemptFailure {
    error: Error,
    class: Option<FallbackClass>,
    reason: &'static str,
}

/// Sanitized failed-attempt summary used when a route is exhausted.
struct AttemptSummary {
    channel_id: String,
    model_alias: String,
    reason: &'static str,
    message: String,
}

/// Asynchronous client for configured Agnes-compatible upstream channels.
pub struct AgnesClient {
    routing: ResolvedRoutingConfig,
    image_recognition: ImageRecognitionConfig,
    channel_runtime: Vec<ChannelRuntime>,
    /// `task_id -> full channel/key affinity`.
    task_bindings: RwLock<HashMap<String, TaskBinding>>,
}

impl AgnesClient {
    /// Create a legacy-compatible client from one `[agnes]` configuration.
    ///
    /// # Errors
    ///
    /// Returns an error if the API key is missing or the HTTP client cannot be
    /// built.
    pub fn new(config: &AgnesConfig) -> Result<Self> {
        let routing = ResolvedRoutingConfig::from_legacy(config)?;
        Self::from_routing_with_image_recognition(&routing, ImageRecognitionConfig::default())
    }

    /// Create a client from an application configuration.
    ///
    /// # Errors
    ///
    /// Returns an error when routing normalization or an HTTP client fails.
    pub fn from_app(config: &AppConfig) -> Result<Self> {
        config.validate()?;
        let routing = ResolvedRoutingConfig::from_app(config)?;
        Self::from_routing_with_image_recognition(&routing, config.image_recognition.clone())
    }

    /// Create a client from normalized channel/model routes.
    ///
    /// # Errors
    ///
    /// Returns an error if a per-channel HTTP client cannot be built.
    pub fn from_routing(routing: &ResolvedRoutingConfig) -> Result<Self> {
        Self::from_routing_with_image_recognition(routing, ImageRecognitionConfig::default())
    }

    fn from_routing_with_image_recognition(
        routing: &ResolvedRoutingConfig,
        image_recognition: ImageRecognitionConfig,
    ) -> Result<Self> {
        let mut channel_runtime = Vec::with_capacity(routing.channels.len());
        for channel in &routing.channels {
            if channel.api_keys.len() > 1 {
                tracing::info!(
                    channel = %channel.id,
                    key_count = channel.api_keys.len(),
                    "upstream channel configured with round-robin API keys"
                );
            }
            let http = Client::builder()
                .timeout(Duration::from_secs(channel.request_timeout_secs))
                .connect_timeout(Duration::from_secs(15))
                .user_agent(crate::user_agent())
                .build()
                .map_err(|e| {
                    Error::http(format!(
                        "failed to build HTTP client for channel {}: {e}",
                        channel.id
                    ))
                })?;
            channel_runtime.push(ChannelRuntime {
                http,
                next_key: AtomicUsize::new(0),
                key_health: (0..channel.api_keys.len())
                    .map(|_| KeyHealth::default())
                    .collect(),
            });
        }
        Ok(Self {
            routing: routing.clone(),
            image_recognition,
            channel_runtime,
            task_bindings: RwLock::new(HashMap::new()),
        })
    }

    /// Total number of API keys across all configured channels.
    #[must_use]
    pub fn api_key_count(&self) -> usize {
        self.routing
            .channels
            .iter()
            .map(|channel| channel.api_keys.len())
            .sum()
    }

    /// Return the next API key in round-robin order, ignoring cooldown state.
    ///
    /// **Test-only.** Production code must go through the routed request path,
    /// which respects per-key cooldowns. This helper exists solely to verify
    /// the underlying atomic round-robin counter in unit tests without
    /// coupling to cooldown behaviour.
    #[cfg(test)]
    #[must_use]
    pub fn next_api_key(&self) -> &str {
        let channel = &self.routing.channels[0];
        let runtime = &self.channel_runtime[0];
        let idx = runtime.next_key.fetch_add(1, Ordering::Relaxed) % channel.api_keys.len();
        channel.api_keys[idx].expose_secret()
    }

    /// Record video task affinity using only a key index.
    ///
    /// # Deprecation
    ///
    /// In routing mode with multiple channels, this method hardcodes
    /// `channel_idx = 0`, which is incorrect when the task was created by a
    /// fallback channel. Use [`Self::record_task_binding`] with the full
    /// [`TaskBinding`] returned by [`Self::create_video_task_routed`].
    #[deprecated(
        since = "0.3.0",
        note = "use record_task_binding with create_video_task_routed for correct multi-channel affinity"
    )]
    pub fn record_task_key(&self, task_id: &str, key_idx: usize) {
        let model_alias = self
            .routing
            .primary_target(RouteKind::VideoGeneration)
            .map_or_else(|_| "video".to_string(), |target| target.model_alias.clone());
        self.record_task_binding(
            task_id,
            TaskBinding {
                channel_idx: 0,
                key_idx,
                model_alias,
            },
        );
    }

    /// Record full channel/key affinity for an asynchronous video task.
    pub fn record_task_binding(&self, task_id: &str, binding: TaskBinding) {
        match self.task_bindings.write() {
            Ok(mut map) => {
                let channel_idx = binding.channel_idx;
                let key_idx = binding.key_idx;
                let model_alias = binding.model_alias.clone();
                map.insert(task_id.to_string(), binding);
                tracing::debug!(
                    task_id,
                    channel_idx,
                    key_idx,
                    model_alias,
                    tracked_tasks = map.len(),
                    "recorded video task channel/key affinity"
                );
            }
            Err(_) => {
                tracing::error!(
                    task_id,
                    channel_idx = binding.channel_idx,
                    key_idx = binding.key_idx,
                    "task_bindings RwLock poisoned; affinity recording disabled"
                );
            }
        }
    }

    /// Look up the key index bound to `task_id`, if any.
    #[must_use]
    pub fn key_index_for_task(&self, task_id: &str) -> Option<usize> {
        self.task_binding_for_task(task_id)
            .map(|binding| binding.key_idx)
    }

    /// Look up the full binding for a task created in this process.
    #[must_use]
    pub fn task_binding_for_task(&self, task_id: &str) -> Option<TaskBinding> {
        self.task_bindings.read().ok()?.get(task_id).cloned()
    }

    #[cfg(test)]
    fn key_available(&self, key_idx: usize) -> bool {
        self.channel_key_available(0, key_idx)
    }

    fn channel_key_available(&self, channel_idx: usize, key_idx: usize) -> bool {
        self.channel_runtime[channel_idx]
            .key_health
            .get(key_idx)
            .is_some_and(KeyHealth::is_available)
    }

    #[cfg(test)]
    fn mark_key_cooldown(&self, key_idx: usize, secs: u64) {
        self.mark_channel_key_cooldown(0, key_idx, secs);
    }

    #[cfg(test)]
    fn mark_channel_key_cooldown(&self, channel_idx: usize, key_idx: usize, secs: u64) {
        self.mark_channel_key_cooldown_class(channel_idx, key_idx, secs, None);
    }

    fn mark_channel_key_cooldown_class(
        &self,
        channel_idx: usize,
        key_idx: usize,
        secs: u64,
        class: Option<FallbackClass>,
    ) {
        if let Some(health) = self.channel_runtime[channel_idx].key_health.get(key_idx) {
            let until_unix = unix_now().saturating_add(secs);
            health.cooldown_until.store(until_unix, Ordering::Relaxed);
            if let Some(class) = class {
                health
                    .cooldown_class
                    .store(encode_cooldown_class(class), Ordering::Relaxed);
            }
            tracing::warn!(
                channel = %self.routing.channels[channel_idx].id,
                key_idx,
                cooldown_secs = secs,
                cooldown_class = ?class,
                available_again_unix = until_unix,
                "API key cooled down due to rate-limit / auth failure"
            );
        }
    }

    #[cfg(test)]
    fn key_cooldown_remaining(&self, key_idx: usize) -> u64 {
        self.channel_key_cooldown_remaining(0, key_idx)
    }

    fn channel_key_cooldown_remaining(&self, channel_idx: usize, key_idx: usize) -> u64 {
        self.channel_runtime[channel_idx]
            .key_health
            .get(key_idx)
            .map_or(0, KeyHealth::secs_remaining)
    }

    #[cfg(test)]
    fn select_healthy_key_idx(&self) -> usize {
        self.select_healthy_channel_key_idx(0)
    }

    fn select_healthy_channel_key_idx(&self, channel_idx: usize) -> usize {
        let n = self.routing.channels[channel_idx].api_keys.len();
        let start = self.channel_runtime[channel_idx]
            .next_key
            .fetch_add(1, Ordering::Relaxed)
            % n;
        for offset in 0..n {
            let idx = (start + offset) % n;
            if self.channel_key_available(channel_idx, idx) {
                return idx;
            }
        }
        start
    }

    /// The configured chat/text model identifier.
    #[must_use]
    pub fn text_model(&self) -> &str {
        &self
            .routing
            .primary_target(RouteKind::ImageRecognition)
            .expect("validated routing always has image-recognition route")
            .upstream_model_name
    }

    /// The configured image model identifier.
    #[must_use]
    pub fn image_model(&self) -> &str {
        &self
            .routing
            .primary_target(RouteKind::ImageGeneration)
            .expect("validated routing always has image-generation route")
            .upstream_model_name
    }

    /// The configured video model identifier.
    #[must_use]
    pub fn video_model(&self) -> &str {
        &self
            .routing
            .primary_target(RouteKind::VideoGeneration)
            .expect("validated routing always has video-generation route")
            .upstream_model_name
    }

    /// Issue a request through the image-recognition route.
    ///
    /// # Deprecation
    ///
    /// This method was previously a generic request entry point but now
    /// routes through `RouteKind::ImageRecognition` and the routing layer
    /// overwrites the `model` field. For explicit route control, use
    /// [`Self::chat_completions_for`] or [`Self::images_generations_routed`].
    #[deprecated(
        since = "0.3.0",
        note = "use chat_completions_for or images_generations_routed for explicit route control"
    )]
    pub async fn request_json(
        &self,
        method: Method,
        path: &str,
        body: Option<&serde_json::Value>,
    ) -> Result<serde_json::Value> {
        self.request_routed(RouteKind::ImageRecognition, method, path, body)
            .await
            .map(|response| response.value)
    }

    async fn request_routed(
        &self,
        route_kind: RouteKind,
        method: Method,
        path: &str,
        body: Option<&serde_json::Value>,
    ) -> Result<RoutedResponse<serde_json::Value>> {
        self.request_routed_with_model(route_kind, method, path, body, None)
            .await
    }

    async fn request_routed_with_model(
        &self,
        route_kind: RouteKind,
        method: Method,
        path: &str,
        body: Option<&serde_json::Value>,
        model_override: Option<&str>,
    ) -> Result<RoutedResponse<serde_json::Value>> {
        let route = self.routing.route(route_kind)?;
        let mut summaries = Vec::new();

        for (target_ordinal, target) in route.targets.iter().enumerate() {
            let channel = &self.routing.channels[target.channel_idx];
            let effective_body = body
                .map(|value| {
                    let model = model_override.unwrap_or(&target.upstream_model_name);
                    inject_model(value, model).map_err(|error| {
                        Error::config(format!(
                            "route {} target {}.{} request preparation failed: {error}",
                            route_kind.as_str(),
                            channel.id,
                            target.model_alias
                        ))
                    })
                })
                .transpose()?;
            tracing::debug!(
                route = route_kind.as_str(),
                channel = %channel.id,
                model_alias = %target.model_alias,
                upstream_model = model_override.unwrap_or(&target.upstream_model_name),
                target_ordinal,
                "attempting upstream route target"
            );
            match self
                .request_target(
                    target.channel_idx,
                    method.clone(),
                    path,
                    effective_body.as_ref(),
                )
                .await
            {
                Ok((value, key_idx)) => {
                    return Ok(RoutedResponse {
                        value,
                        served_by: ServedBy {
                            route: route_kind,
                            channel_id: channel.id.clone(),
                            channel_idx: target.channel_idx,
                            model_alias: target.model_alias.clone(),
                            upstream_model_name: model_override
                                .unwrap_or(&target.upstream_model_name)
                                .to_string(),
                            key_index: key_idx,
                            target_ordinal,
                        },
                    });
                }
                Err(failure) => {
                    let failure = self.sanitize_failure(failure);
                    let class = failure.class;
                    let can_fallback = class.is_some_and(|value| route.allows(value));
                    summaries.push(AttemptSummary {
                        channel_id: channel.id.clone(),
                        model_alias: target.model_alias.clone(),
                        reason: failure.reason,
                        message: failure.error.to_string(),
                    });
                    if !can_fallback || target_ordinal + 1 == route.targets.len() {
                        return if route.targets.len() == 1 {
                            Err(failure.error)
                        } else {
                            Err(route_exhausted_error(route_kind, &summaries))
                        };
                    }
                    tracing::warn!(
                        route = route_kind.as_str(),
                        channel = %channel.id,
                        model_alias = %target.model_alias,
                        target_ordinal,
                        failure_class = ?class,
                        "upstream target failed; trying configured fallback"
                    );
                }
            }
        }

        Err(Error::config(format!(
            "routing route {} has no targets",
            route_kind.as_str()
        )))
    }

    async fn request_target(
        &self,
        channel_idx: usize,
        method: Method,
        path: &str,
        body: Option<&serde_json::Value>,
    ) -> std::result::Result<(serde_json::Value, usize), AttemptFailure> {
        let channel = &self.routing.channels[channel_idx];
        let key_count = channel.api_keys.len();
        let cap = key_count.min(channel.max_key_attempts);
        let start_idx = self.select_healthy_channel_key_idx(channel_idx);
        let mut attempts_made = 0usize;
        let mut last_failure = None;

        for offset in 0..key_count {
            if attempts_made >= cap {
                break;
            }
            let key_idx = (start_idx + offset) % key_count;
            if !self.channel_key_available(channel_idx, key_idx) {
                continue;
            }
            attempts_made += 1;
            match self
                .request_once(channel_idx, method.clone(), path, body, key_idx)
                .await
            {
                Ok(value) => return Ok((value, key_idx)),
                Err(failure)
                    if matches!(
                        failure.class,
                        Some(FallbackClass::Auth | FallbackClass::RateLimit)
                    ) =>
                {
                    let cooldown = if failure.class == Some(FallbackClass::RateLimit) {
                        channel.rate_limit_cooldown_secs
                    } else {
                        channel.auth_cooldown_secs
                    };
                    self.mark_channel_key_cooldown_class(
                        channel_idx,
                        key_idx,
                        cooldown,
                        failure.class,
                    );
                    last_failure = Some(failure);
                }
                Err(failure) => return Err(failure),
            }
        }

        Err(last_failure.unwrap_or_else(|| {
            // All keys were already in cooldown from previous requests.
            // Inherit the first non-None cooldown class so the route policy
            // can decide whether to advance to the next target.
            let inherited_class = self.channel_runtime[channel_idx]
                .key_health
                .iter()
                .find_map(KeyHealth::cooldown_class);
            let reason = inherited_class.map_or("key_pool_unavailable", fallback_class_name);
            AttemptFailure {
                error: Error::api(format!(
                    "all {key_count} API keys for channel {} are in cooldown; wait and retry, or add more keys",
                    channel.id
                )),
                class: inherited_class,
                reason,
            }
        }))
    }

    async fn request_once(
        &self,
        channel_idx: usize,
        method: Method,
        path: &str,
        body: Option<&serde_json::Value>,
        key_idx: usize,
    ) -> std::result::Result<serde_json::Value, AttemptFailure> {
        let channel = &self.routing.channels[channel_idx];
        let runtime = &self.channel_runtime[channel_idx];
        let url = format!("{}{path}", channel.base_url);
        let api_key = channel.api_keys[key_idx].expose_secret();
        tracing::debug!(
            %url,
            ?method,
            channel = %channel.id,
            key_idx,
            "agnes request"
        );

        let mut req = runtime.http.request(method, &url).bearer_auth(api_key);
        if let Some(json) = body {
            req = req.json(json);
        }

        let response = req.send().await.map_err(|error| {
            let (class, reason) = if error.is_timeout() {
                (Some(FallbackClass::Timeout), "timeout")
            } else if error.is_connect() {
                (Some(FallbackClass::Connect), "connect")
            } else {
                (
                    Some(FallbackClass::AmbiguousTransport),
                    "ambiguous_transport",
                )
            };
            AttemptFailure {
                error: Error::http(format!("request to {url} failed: {error}")),
                class,
                reason,
            }
        })?;

        let status = response.status();
        let text = response.text().await.map_err(|error| {
            // If we already know the HTTP status was non-success, classify
            // based on that instead of losing it as ambiguous transport.
            let class = if status.is_success() {
                Some(FallbackClass::AmbiguousTransport)
            } else {
                classify_status(status.as_u16())
            };
            AttemptFailure {
                error: Error::http(format!("failed to read response body from {url}: {error}")),
                class,
                reason: class.map_or("ambiguous_transport", fallback_class_name),
            }
        })?;

        if !status.is_success() {
            let class = classify_status(status.as_u16());
            return Err(AttemptFailure {
                error: api_error(status.as_u16(), &text),
                class,
                reason: class.map_or("client_error", fallback_class_name),
            });
        }

        let value: serde_json::Value = serde_json::from_str(&text).map_err(|_| AttemptFailure {
            error: Error::api(format!(
                "expected JSON response, got: {}",
                truncate(&text, 300)
            )),
            class: None,
            reason: "decode_error",
        })?;

        if let Some(msg) = extract_error_message(&value) {
            return Err(AttemptFailure {
                error: Error::api(msg),
                class: None,
                reason: "protocol_error",
            });
        }
        Ok(value)
    }

    /// POST `/v1/chat/completions`.
    ///
    /// # Errors
    ///
    /// See [`request_json`](Self::request_json).
    pub async fn chat_completions(&self, body: &serde_json::Value) -> Result<serde_json::Value> {
        self.chat_completions_for(RouteKind::ImageRecognition, body)
            .await
            .map(|response| response.value)
    }

    /// POST chat completions through a specific chat-compatible route.
    ///
    /// # Errors
    ///
    /// Returns an error when the route is missing or every eligible target
    /// fails.
    pub async fn chat_completions_for(
        &self,
        route: RouteKind,
        body: &serde_json::Value,
    ) -> Result<RoutedResponse<serde_json::Value>> {
        self.request_routed(route, Method::POST, route.endpoint_path(), Some(body))
            .await
    }

    /// POST an image-recognition chat completion with an optional delayed
    /// fallback-model request. Once the fallback starts, the first successful
    /// response wins; an error from either request leaves the other request
    /// running.
    ///
    /// # Errors
    ///
    /// Returns the primary error when it completes before the fallback delay,
    /// or a combined error when both raced requests fail.
    pub async fn image_recognition_completions(
        &self,
        body: &serde_json::Value,
    ) -> Result<RoutedResponse<serde_json::Value>> {
        let primary = self.chat_completions_for(RouteKind::ImageRecognition, body);
        tokio::pin!(primary);

        if !self.image_recognition.fallback_enabled {
            return primary.await;
        }

        let fallback_delay = tokio::time::sleep(Duration::from_secs(
            self.image_recognition.fallback_after_secs,
        ));
        tokio::pin!(fallback_delay);

        tokio::select! {
            biased;
            result = &mut primary => return result,
            () = &mut fallback_delay => {}
        }

        let fallback_model = self.image_recognition.fallback_model.as_str();
        tracing::warn!(
            fallback_after_secs = self.image_recognition.fallback_after_secs,
            fallback_model,
            "image recognition primary request is still pending; launching fallback model request"
        );
        let fallback = self.request_routed_with_model(
            RouteKind::ImageRecognition,
            Method::POST,
            RouteKind::ImageRecognition.endpoint_path(),
            Some(body),
            Some(fallback_model),
        );
        tokio::pin!(fallback);

        tokio::select! {
            primary_result = &mut primary => match primary_result {
                Ok(response) => Ok(response),
                Err(primary_error) => fallback.await.map_err(|fallback_error| {
                    image_recognition_race_error(
                        &primary_error,
                        fallback_model,
                        &fallback_error,
                    )
                }),
            },
            fallback_result = &mut fallback => match fallback_result {
                Ok(response) => Ok(response),
                Err(fallback_error) => primary.await.map_err(|primary_error| {
                    image_recognition_race_error(
                        &primary_error,
                        fallback_model,
                        &fallback_error,
                    )
                }),
            },
        }
    }

    /// POST `/v1/images/generations`.
    ///
    /// # Errors
    ///
    /// See [`request_json`](Self::request_json).
    pub async fn images_generations(&self, body: &serde_json::Value) -> Result<serde_json::Value> {
        self.images_generations_routed(body)
            .await
            .map(|response| response.value)
    }

    /// POST image generation through its configured route.
    ///
    /// # Errors
    ///
    /// Returns an error when all eligible targets fail.
    pub async fn images_generations_routed(
        &self,
        body: &serde_json::Value,
    ) -> Result<RoutedResponse<serde_json::Value>> {
        self.request_routed(
            RouteKind::ImageGeneration,
            Method::POST,
            RouteKind::ImageGeneration.endpoint_path(),
            Some(body),
        )
        .await
    }

    /// POST `/v1/videos` (create an async video task).
    ///
    /// Create a video task, returning only the key index.
    ///
    /// # Deprecation
    ///
    /// This method discards the channel index from the binding, making it
    /// unsafe in routing mode where the task may have been created by a
    /// non-primary channel. Use [`Self::create_video_task_routed`] which
    /// returns the full [`TaskBinding`].
    ///
    /// # Errors
    ///
    /// Returns an error when all eligible video targets fail.
    #[deprecated(
        since = "0.3.0",
        note = "use create_video_task_routed for correct multi-channel affinity"
    )]
    pub async fn create_video_task(
        &self,
        body: &serde_json::Value,
    ) -> Result<(serde_json::Value, usize)> {
        let (response, binding) = self.create_video_task_routed(body).await?;
        Ok((response, binding.key_idx))
    }

    /// Create a video task and return its complete upstream affinity.
    ///
    /// # Errors
    ///
    /// Returns an error when all eligible video targets fail.
    pub async fn create_video_task_routed(
        &self,
        body: &serde_json::Value,
    ) -> Result<(serde_json::Value, TaskBinding)> {
        let response = self
            .request_routed(
                RouteKind::VideoGeneration,
                Method::POST,
                RouteKind::VideoGeneration.endpoint_path(),
                Some(body),
            )
            .await?;
        let target = self
            .routing
            .route(RouteKind::VideoGeneration)?
            .targets
            .get(response.served_by.target_ordinal)
            .expect("served target ordinal originates from this route");
        Ok((
            response.value,
            TaskBinding {
                channel_idx: target.channel_idx,
                key_idx: response.served_by.key_index,
                model_alias: response.served_by.model_alias,
            },
        ))
    }

    /// GET `/v1/videos/{task_id}` (retrieve a video task).
    ///
    /// Pinned to the API key that created the task (looked up via
    /// [`Self::key_index_for_task`]). Returns a clear error if the task is
    /// unknown to this server session — Agnes ties task ownership to the
    /// creating key, and querying with a different key is treated as a
    /// possible key leak, so we never silently pick a random key.
    ///
    /// # Errors
    ///
    /// Returns a configuration error if the task was not created by this
    /// session. Transport errors from the pinned request are returned directly.
    pub async fn get_video_task(&self, task_id: &str) -> Result<serde_json::Value> {
        let binding = self.task_binding_for_task(task_id).ok_or_else(|| {
            Error::config(format!(
                "video task '{task_id}' was not created by this server session; Agnes ties task ownership to the creating channel and API key, so its affinity cannot be determined. Re-create the task via agnes_generate_video, or query it from the original session."
            ))
        })?;
        let path = urlencoding::encode(task_id);
        let path = format!("/v1/videos/{path}");
        let remaining = self.channel_key_cooldown_remaining(binding.channel_idx, binding.key_idx);
        if remaining > 0 {
            tracing::warn!(
                channel = %self.routing.channels[binding.channel_idx].id,
                key_idx = binding.key_idx,
                cooldown_remaining_secs = remaining,
                "affinity-bound key is in cooldown; attempting once anyway (no fallback)"
            );
        }
        self.request_once(
            binding.channel_idx,
            Method::GET,
            &path,
            None,
            binding.key_idx,
        )
        .await
        .map_err(|failure| self.sanitize_failure(failure).error)
    }

    /// Download a URL using the first channel's HTTP client.
    ///
    /// # Deprecation
    ///
    /// In routing mode, prefer [`Self::download_url_for`] with the channel
    /// index from [`ServedBy`] so the correct channel's timeout is used.
    #[deprecated(
        since = "0.3.0",
        note = "use download_url_for with the serving channel index"
    )]
    pub async fn download_url(&self, url: &str, dest: &Path) -> Result<PathBuf> {
        self.download_url_for(url, dest, 0).await
    }

    /// Download a URL to a local file using a specific channel's HTTP client.
    ///
    /// Uses the channel at `channel_idx` (typically from [`ServedBy`]) for its
    /// timeout and user agent. Creates the parent directory if it does not
    /// exist.
    ///
    /// # Errors
    ///
    /// Returns an error if the URL is not `http(s)://`, the request fails, the
    /// status is not 2xx, or the file cannot be written.
    pub async fn download_url_for(
        &self,
        url: &str,
        dest: &Path,
        channel_idx: usize,
    ) -> Result<PathBuf> {
        if !url.starts_with("http://") && !url.starts_with("https://") {
            return Err(Error::config(format!(
                "download_url requires an http(s) URL, got: {url}"
            )));
        }
        if let Some(parent) = dest.parent() {
            if !parent.as_os_str().is_empty() {
                tokio::fs::create_dir_all(parent).await.map_err(|e| {
                    Error::config(format!("failed to create dir {}: {e}", parent.display()))
                })?;
            }
        }
        let response = self
            .channel_runtime
            .get(channel_idx)
            .ok_or_else(|| Error::config(format!("channel index {channel_idx} out of range")))?
            .http
            .get(url)
            .send()
            .await
            .map_err(|e| Error::http(format!("download from {url} failed: {e}")))?;
        let status = response.status();
        let bytes = response
            .bytes()
            .await
            .map_err(|e| Error::http(format!("failed to read download body: {e}")))?;
        if !status.is_success() {
            return Err(Error::http(format!(
                "download from {url} returned HTTP {status}"
            )));
        }
        tokio::fs::write(dest, &bytes)
            .await
            .map_err(|e| Error::config(format!("failed to write {}: {e}", dest.display())))?;
        let abs = dest.canonicalize().map_err(|e| {
            Error::config(format!("failed to canonicalize {}: {e}", dest.display()))
        })?;
        Ok(abs)
    }

    fn sanitize_failure(&self, failure: AttemptFailure) -> AttemptFailure {
        AttemptFailure {
            error: redact_error(failure.error, &self.routing),
            class: failure.class,
            reason: failure.reason,
        }
    }
}

fn inject_model(body: &serde_json::Value, model: &str) -> Result<serde_json::Value> {
    let mut effective = body.clone();
    let object = effective
        .as_object_mut()
        .ok_or_else(|| Error::config("upstream JSON request body must be an object"))?;
    object.insert(
        "model".to_string(),
        serde_json::Value::String(model.to_string()),
    );
    Ok(effective)
}

fn image_recognition_race_error(
    primary_error: &Error,
    fallback_model: &str,
    fallback_error: &Error,
) -> Error {
    Error::api(format!(
        "image recognition primary request failed: {primary_error}; fallback model {fallback_model:?} failed: {fallback_error}"
    ))
}

const fn classify_status(status: u16) -> Option<FallbackClass> {
    match status {
        401 | 403 => Some(FallbackClass::Auth),
        429 => Some(FallbackClass::RateLimit),
        500..=599 => Some(FallbackClass::ServerError),
        _ => None,
    }
}

fn route_exhausted_error(route: RouteKind, attempts: &[AttemptSummary]) -> Error {
    let details = attempts
        .iter()
        .map(|attempt| {
            format!(
                "{}.{} ({}): {}",
                attempt.channel_id,
                attempt.model_alias,
                attempt.reason,
                truncate(&attempt.message, 300)
            )
        })
        .collect::<Vec<_>>()
        .join("; ");
    Error::api(format!(
        "routing route {} exhausted {} target(s): {details}",
        route.as_str(),
        attempts.len()
    ))
}

const fn fallback_class_name(class: FallbackClass) -> &'static str {
    match class {
        FallbackClass::Auth => "auth",
        FallbackClass::RateLimit => "rate_limit",
        FallbackClass::Connect => "connect",
        FallbackClass::ServerError => "server_error",
        FallbackClass::Timeout => "timeout",
        FallbackClass::AmbiguousTransport => "ambiguous_transport",
    }
}

fn redact_error(error: Error, routing: &ResolvedRoutingConfig) -> Error {
    let redact = |message: String| {
        routing.channels.iter().fold(message, |message, channel| {
            channel.api_keys.iter().fold(message, |message, key| {
                message.replace(key.expose_secret(), "[REDACTED]")
            })
        })
    };

    match error {
        Error::Config(message) => Error::Config(redact(message)),
        Error::Api(message) => Error::Api(redact(message)),
        Error::ApiStatus { status, message } => Error::ApiStatus {
            status,
            message: redact(message),
        },
        Error::Http(message) => Error::Http(redact(message)),
        Error::Json(message) => Error::Json(redact(message)),
        Error::Initialization { context, message } => Error::Initialization {
            context: redact(context),
            message: redact(message),
        },
        Error::Mcp { context, message } => Error::Mcp {
            context: redact(context),
            message: redact(message),
        },
        Error::Other(error) => Error::Other(anyhow::anyhow!(redact(error.to_string()))),
    }
}

/// Build a normalized API error from a non-2xx response body.
fn api_error(status: u16, body: &str) -> Error {
    let parsed: serde_json::Value = serde_json::from_str(body).unwrap_or(serde_json::Value::Null);
    let message = extract_error_message(&parsed)
        .unwrap_or_else(|| format!("HTTP {status}: {}", truncate(body, 300)));
    // Use ApiStatus so the multi-key retry layer can inspect the status code
    // and decide whether to cool the offending key down (429/401/403).
    Error::api_status(status, message)
}

/// Extract a human-readable message from an Agnes/OpenAI-style error object.
///
/// Returns `None` when there is no error, including the common case where the
/// Agnes API includes an `"error": null` field in successful responses.
fn extract_error_message(value: &serde_json::Value) -> Option<String> {
    let obj = value.as_object()?;
    if let Some(err) = obj.get("error") {
        // The Agnes API returns `"error": null` on success — not an error.
        if err.is_null() {
            return None;
        }
        if let Some(m) = err.get("message").and_then(serde_json::Value::as_str) {
            return Some(m.to_string());
        }
        if let Some(m) = err.get("type").and_then(serde_json::Value::as_str) {
            return Some(m.to_string());
        }
        if let Some(s) = err.as_str() {
            return Some(s.to_string());
        }
        return Some(err.to_string());
    }
    // Fall back to a top-level `message` field (some error payloads use it).
    obj.get("message")
        .and_then(serde_json::Value::as_str)
        .map(String::from)
}

/// Truncate a string to `max` characters, appending an ellipsis.
fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut truncated = s.chars().take(max).collect::<String>();
        truncated.push('…');
        truncated
    }
}

/// Chat completions request body (OpenAI-compatible).
#[derive(Debug, Clone, Serialize)]
pub struct ChatRequest {
    pub model: String,
    pub messages: Vec<ChatMessage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u64>,
}

/// A single chat message with flexible OpenAI-style content.
#[derive(Debug, Clone, Serialize)]
pub struct ChatMessage {
    pub role: String,
    pub content: serde_json::Value,
}

/// Extract the assistant text from an OpenAI-style chat completion response.
///
/// Returns `None` if the response shape is unexpected.
#[must_use]
pub fn extract_chat_text(response: &serde_json::Value) -> Option<String> {
    let choice = response.get("choices")?.as_array()?.first()?;
    let message = choice.get("message")?;
    if let Some(content) = message.get("content").and_then(|v| v.as_str()) {
        return Some(content.to_string());
    }
    choice
        .get("text")
        .and_then(|v| v.as_str())
        .map(String::from)
}

/// Recursively collect all `http(s)://` URLs found under `url`/`image_url`
/// keys in a JSON value.
#[must_use]
pub fn collect_urls(value: &serde_json::Value) -> Vec<String> {
    let mut urls = Vec::new();
    collect_urls_inner(value, &mut urls);
    urls
}

fn collect_urls_inner(value: &serde_json::Value, urls: &mut Vec<String>) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, val) in map {
                let is_url_key = key == "url" || key == "image_url";
                if let Some(s) = val.as_str().filter(|s| {
                    is_url_key && (s.starts_with("http://") || s.starts_with("https://"))
                }) {
                    urls.push(s.to_string());
                } else {
                    collect_urls_inner(val, urls);
                }
            }
        }
        serde_json::Value::Array(arr) => {
            for item in arr {
                collect_urls_inner(item, urls);
            }
        }
        _ => {}
    }
}

/// Status of an asynchronous video task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskStatus {
    /// Still running (queued / in_progress / processing / submitted / pending).
    Running,
    /// Completed successfully.
    Done,
    /// Failed / cancelled / errored.
    Failed,
    /// Unknown status string.
    Unknown,
}

impl TaskStatus {
    /// Classify a raw status string into a [`TaskStatus`].
    #[must_use]
    pub fn classify(status: &str) -> Self {
        match status.to_ascii_lowercase().as_str() {
            "queued" | "in_progress" | "processing" | "submitted" | "pending" => {
                TaskStatus::Running
            }
            "completed" | "succeeded" | "success" => TaskStatus::Done,
            "failed" | "cancelled" | "canceled" | "error" => TaskStatus::Failed,
            _ => TaskStatus::Unknown,
        }
    }
}

/// Extract a task id from a video creation or status response.
#[must_use]
pub fn extract_task_id(response: &serde_json::Value) -> Option<String> {
    for key in ["id", "task_id"] {
        if let Some(id) = response.get(key).and_then(|v| v.as_str()) {
            return Some(id.to_string());
        }
    }
    response.get("data").and_then(|d| {
        ["id", "task_id"]
            .iter()
            .find_map(|k| d.get(k).and_then(|v| v.as_str()).map(String::from))
    })
}

/// Extract the classified status of a video task.
#[must_use]
pub fn extract_task_status(response: &serde_json::Value) -> TaskStatus {
    let raw = response.get("status").and_then(|v| v.as_str()).or_else(|| {
        response
            .get("data")
            .and_then(|d| d.get("status"))
            .and_then(|v| v.as_str())
    });
    match raw {
        Some(s) => TaskStatus::classify(s),
        None => TaskStatus::Unknown,
    }
}

/// Extract the video URL from a completed task response.
///
/// The Agnes API exposes the downloadable video under `video_url`, `url`, or
/// (observed in practice) `remixed_from_video_id` for completed tasks.
#[must_use]
pub fn extract_video_url(response: &serde_json::Value) -> Option<String> {
    for key in ["video_url", "url", "remixed_from_video_id"] {
        if let Some(url) = response
            .get(key)
            .and_then(serde_json::Value::as_str)
            .filter(|s| s.starts_with("http://") || s.starts_with("https://"))
        {
            return Some(url.to_string());
        }
    }
    response.get("data").and_then(extract_video_url)
}

#[cfg(test)]
#[allow(deprecated)]
mod tests {
    use super::*;
    use crate::tools::Tool;
    use rust_mcp_sdk::schema::{CallToolResult, ContentBlock};
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[derive(Clone)]
    struct MockReply {
        status: &'static str,
        body: &'static str,
        declared_length: Option<usize>,
        delay: Duration,
    }

    impl MockReply {
        fn json(status: &'static str, body: &'static str) -> Self {
            Self {
                status,
                body,
                declared_length: None,
                delay: Duration::ZERO,
            }
        }

        fn delayed(mut self, delay: Duration) -> Self {
            self.delay = delay;
            self
        }

        fn truncated(mut self, declared_length: usize) -> Self {
            self.declared_length = Some(declared_length);
            self
        }
    }

    #[derive(Debug)]
    struct CapturedRequest {
        path: String,
        authorization: Option<String>,
        body: serde_json::Value,
    }

    async fn spawn_mock_server(
        replies: Vec<MockReply>,
    ) -> (
        String,
        Arc<Mutex<Vec<CapturedRequest>>>,
        tokio::task::JoinHandle<()>,
    ) {
        assert!(!replies.is_empty());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock server");
        let address = listener.local_addr().expect("mock address");
        let captured = Arc::new(Mutex::new(Vec::new()));
        let captured_for_server = Arc::clone(&captured);
        let server = tokio::spawn(async move {
            let mut reply_index = 0usize;
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let reply = replies
                    .get(reply_index)
                    .unwrap_or_else(|| replies.last().expect("nonempty replies"))
                    .clone();
                reply_index = reply_index.saturating_add(1);
                let captured = Arc::clone(&captured_for_server);
                tokio::spawn(async move {
                    let Some(request) = read_request(&mut socket).await else {
                        return;
                    };
                    captured.lock().expect("capture lock").push(request);
                    if !reply.delay.is_zero() {
                        tokio::time::sleep(reply.delay).await;
                    }
                    let declared_length = reply.declared_length.unwrap_or(reply.body.len());
                    let response = format!(
                        "HTTP/1.1 {}\r\nContent-Type: application/json\r\nContent-Length: \
                         {declared_length}\r\nConnection: close\r\n\r\n{}",
                        reply.status, reply.body
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });
        (format!("http://{address}"), captured, server)
    }

    async fn read_request(socket: &mut tokio::net::TcpStream) -> Option<CapturedRequest> {
        let mut bytes = Vec::new();
        let mut buffer = [0_u8; 4096];
        let (header_end, content_length) = loop {
            let read = socket.read(&mut buffer).await.ok()?;
            if read == 0 {
                return None;
            }
            bytes.extend_from_slice(&buffer[..read]);
            if let Some(header_end) = find_header_end(&bytes) {
                let header = String::from_utf8_lossy(&bytes[..header_end]);
                let content_length = header
                    .lines()
                    .find_map(|line| {
                        line.split_once(':').and_then(|(name, value)| {
                            name.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().ok())
                                .flatten()
                        })
                    })
                    .unwrap_or(0);
                break (header_end, content_length);
            }
        };
        let total_length = header_end + 4 + content_length;
        while bytes.len() < total_length {
            let read = socket.read(&mut buffer).await.ok()?;
            if read == 0 {
                break;
            }
            bytes.extend_from_slice(&buffer[..read]);
        }

        let header = String::from_utf8_lossy(&bytes[..header_end]);
        let mut lines = header.lines();
        let path = lines
            .next()?
            .split_whitespace()
            .nth(1)
            .unwrap_or_default()
            .to_string();
        let authorization = lines.find_map(|line| {
            line.split_once(':').and_then(|(name, value)| {
                name.eq_ignore_ascii_case("authorization")
                    .then(|| value.trim().to_string())
            })
        });
        let body_bytes = bytes.get(header_end + 4..total_length).unwrap_or_default();
        let body = if body_bytes.is_empty() {
            serde_json::Value::Null
        } else {
            serde_json::from_slice(body_bytes).unwrap_or(serde_json::Value::Null)
        };
        Some(CapturedRequest {
            path,
            authorization,
            body,
        })
    }

    fn find_header_end(bytes: &[u8]) -> Option<usize> {
        bytes.windows(4).position(|window| window == b"\r\n\r\n")
    }

    fn quoted_keys(keys: &[&str]) -> String {
        keys.iter()
            .map(|key| format!("{key:?}"))
            .collect::<Vec<_>>()
            .join(", ")
    }

    fn routed_app(
        primary_url: &str,
        primary_keys: &[&str],
        backup_url: &str,
        backup_keys: &[&str],
        fallback_on: &str,
        allow_ambiguous_transport: bool,
        request_timeout_secs: u64,
    ) -> AppConfig {
        let toml = format!(
            r#"
[routing.fallback]
on = [{fallback_on}]
allow_ambiguous_transport = {allow_ambiguous_transport}

[routing.channels.primary]
base_url = {primary_url:?}
api_keys = [{primary_keys}]
request_timeout_secs = {request_timeout_secs}

[routing.channels.primary.models.all]
name = "primary-model"
capabilities = ["chat", "vision", "image_generation", "video_generation"]

[routing.channels.backup]
base_url = {backup_url:?}
api_keys = [{backup_keys}]
request_timeout_secs = {request_timeout_secs}

[routing.channels.backup.models.all]
name = "backup-model"
capabilities = ["chat", "vision", "image_generation", "video_generation"]

[routing.routes.image_recognition]
targets = ["primary.all", "backup.all"]

[routing.routes.prompt_enhancement]
targets = ["primary.all", "backup.all"]

[routing.routes.image_generation]
targets = ["primary.all", "backup.all"]

[routing.routes.video_generation]
targets = ["primary.all", "backup.all"]
"#,
            primary_keys = quoted_keys(primary_keys),
            backup_keys = quoted_keys(backup_keys),
        );
        let config = AppConfig::from_toml_str(&toml).expect("routing app config");
        config.validate().expect("valid routing app config");
        config
    }

    fn tool_result_text(result: &CallToolResult) -> &str {
        match result.content.first().expect("tool text content") {
            ContentBlock::TextContent(content) => &content.text,
            _ => panic!("expected text tool content"),
        }
    }

    #[test]
    fn extract_chat_text_works() {
        let resp = serde_json::json!({
            "choices": [{"message": {"role": "assistant", "content": "hello"}}]
        });
        assert_eq!(extract_chat_text(&resp).as_deref(), Some("hello"));
    }

    #[test]
    fn extract_chat_text_missing() {
        assert!(extract_chat_text(&serde_json::json!({})).is_none());
    }

    #[test]
    fn collect_urls_nested() {
        let resp = serde_json::json!({
            "data": [{"url": "https://example.com/a.png"}, {"image_url": "https://example.com/b.png"}]
        });
        let urls = collect_urls(&resp);
        assert_eq!(urls.len(), 2);
        assert!(urls.contains(&"https://example.com/a.png".to_string()));
    }

    #[test]
    fn task_status_classification() {
        assert_eq!(TaskStatus::classify("in_progress"), TaskStatus::Running);
        assert_eq!(TaskStatus::classify("Completed"), TaskStatus::Done);
        assert_eq!(TaskStatus::classify("failed"), TaskStatus::Failed);
        assert_eq!(TaskStatus::classify("???"), TaskStatus::Unknown);
    }

    #[test]
    fn extract_task_id_top_level() {
        let resp = serde_json::json!({"id": "task_123"});
        assert_eq!(extract_task_id(&resp).as_deref(), Some("task_123"));
    }

    #[test]
    fn extract_task_id_nested() {
        let resp = serde_json::json!({"data": {"task_id": "task_456"}});
        assert_eq!(extract_task_id(&resp).as_deref(), Some("task_456"));
    }

    #[test]
    fn extract_video_url_works() {
        let resp = serde_json::json!({"video_url": "https://example.com/v.mp4"});
        assert_eq!(
            extract_video_url(&resp).as_deref(),
            Some("https://example.com/v.mp4")
        );
    }

    #[test]
    fn extract_video_url_remixed_field() {
        let resp = serde_json::json!({
            "status": "completed",
            "remixed_from_video_id": "https://example.com/video.mp4"
        });
        assert_eq!(
            extract_video_url(&resp).as_deref(),
            Some("https://example.com/video.mp4")
        );
    }

    #[test]
    fn extract_error_message_variants() {
        let v = serde_json::json!({"error": {"message": "bad"}});
        assert_eq!(extract_error_message(&v).as_deref(), Some("bad"));
        let v = serde_json::json!({"message": "oops"});
        assert_eq!(extract_error_message(&v).as_deref(), Some("oops"));
        // Agnes returns `"error": null` on success — must NOT be treated as an error.
        let v = serde_json::json!({"error": null, "status": "completed"});
        assert!(extract_error_message(&v).is_none());
        let v = serde_json::json!({"error": "rate limited"});
        assert_eq!(extract_error_message(&v).as_deref(), Some("rate limited"));
    }

    #[test]
    fn status_failure_classification_is_structured() {
        assert_eq!(classify_status(401), Some(FallbackClass::Auth));
        assert_eq!(classify_status(403), Some(FallbackClass::Auth));
        assert_eq!(classify_status(429), Some(FallbackClass::RateLimit));
        assert_eq!(classify_status(503), Some(FallbackClass::ServerError));
        assert_eq!(classify_status(400), None);
    }

    #[test]
    fn model_injection_overrides_caller_value() {
        let body = serde_json::json!({"model": "caller-model", "prompt": "hello"});
        let effective = inject_model(&body, "routed-model").expect("object body");
        assert_eq!(effective["model"], "routed-model");
        assert_eq!(body["model"], "caller-model");
    }

    #[test]
    fn truncation_respects_utf8_boundaries() {
        assert_eq!(truncate("渠道错误详情", 3), "渠道错…");
    }

    #[test]
    fn error_redaction_removes_every_key_value() {
        let cfg = crate::config::AgnesConfig {
            api_keys: Some(vec![
                "sk-primary-secret".to_string(),
                "sk-secondary-secret".to_string(),
            ]),
            ..crate::config::AgnesConfig::default()
        };
        let routing = ResolvedRoutingConfig::from_legacy(&cfg).expect("legacy routing");
        let error = Error::api_status(
            503,
            "upstream echoed sk-primary-secret and sk-secondary-secret",
        );
        let redacted = redact_error(error, &routing).to_string();
        assert!(!redacted.contains("sk-primary-secret"));
        assert!(!redacted.contains("sk-secondary-secret"));
        assert_eq!(redacted.matches("[REDACTED]").count(), 2);
    }

    #[tokio::test]
    async fn fallback_switches_url_key_and_model_atomically() {
        let (primary_url, primary_requests, primary_server) =
            spawn_mock_server(vec![MockReply::json(
                "503 Service Unavailable",
                r#"{"error":{"message":"primary unavailable"}}"#,
            )])
            .await;
        let (backup_url, backup_requests, backup_server) =
            spawn_mock_server(vec![MockReply::json(
                "200 OK",
                r#"{"choices":[{"message":{"content":"backup ok"}}]}"#,
            )])
            .await;
        let config = routed_app(
            &primary_url,
            &["primary-key"],
            &backup_url,
            &["backup-key"],
            r#""auth", "rate_limit", "connect", "server_error""#,
            false,
            5,
        );
        let client = AgnesClient::from_app(&config).expect("routed client");

        let response = client
            .chat_completions_for(
                RouteKind::ImageRecognition,
                &serde_json::json!({
                    "model": "caller-must-not-win",
                    "messages": [{"role": "user", "content": "hello"}],
                }),
            )
            .await
            .expect("backup response");

        assert_eq!(response.served_by.channel_id, "backup");
        assert_eq!(response.served_by.upstream_model_name, "backup-model");
        assert_eq!(response.served_by.target_ordinal, 1);

        let primary = primary_requests.lock().expect("primary requests");
        let backup = backup_requests.lock().expect("backup requests");
        assert_eq!(primary.len(), 1);
        assert_eq!(backup.len(), 1);
        assert_eq!(
            primary[0].authorization.as_deref(),
            Some("Bearer primary-key")
        );
        assert_eq!(primary[0].body["model"], "primary-model");
        assert_eq!(
            backup[0].authorization.as_deref(),
            Some("Bearer backup-key")
        );
        assert_eq!(backup[0].body["model"], "backup-model");
        drop(primary);
        drop(backup);
        primary_server.abort();
        backup_server.abort();
    }

    #[tokio::test]
    async fn image_recognition_latency_fallback_wins_when_primary_is_slow() {
        let (url, requests, server) = spawn_mock_server(vec![
            MockReply::json(
                "200 OK",
                r#"{"choices":[{"message":{"content":"primary"}}]}"#,
            )
            .delayed(Duration::from_millis(1_500)),
            MockReply::json(
                "200 OK",
                r#"{"choices":[{"message":{"content":"fallback"}}]}"#,
            ),
        ])
        .await;
        let mut config = AppConfig::default();
        config.agnes.base_url = url;
        config.agnes.api_key = Some("test-key".to_string());
        config.agnes.request_timeout_secs = 5;
        config.image_recognition.fallback_after_secs = 1;
        let client = AgnesClient::from_app(&config).expect("client");

        let response = client
            .image_recognition_completions(
                &serde_json::json!({"messages": [{"role": "user", "content": "hello"}]}),
            )
            .await
            .expect("fallback response");

        assert_eq!(
            extract_chat_text(&response.value).as_deref(),
            Some("fallback")
        );
        assert_eq!(
            response.served_by.upstream_model_name,
            crate::config::IMAGE_RECOGNITION_FALLBACK_MODEL
        );
        let requests = requests.lock().expect("requests");
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].body["model"], crate::config::MODEL_TEXT);
        assert_eq!(
            requests[1].body["model"],
            crate::config::IMAGE_RECOGNITION_FALLBACK_MODEL
        );
        drop(requests);
        server.abort();
    }

    #[tokio::test]
    async fn image_recognition_primary_can_win_after_fallback_starts() {
        let (url, requests, server) = spawn_mock_server(vec![
            MockReply::json(
                "200 OK",
                r#"{"choices":[{"message":{"content":"primary"}}]}"#,
            )
            .delayed(Duration::from_millis(1_100)),
            MockReply::json(
                "200 OK",
                r#"{"choices":[{"message":{"content":"fallback"}}]}"#,
            )
            .delayed(Duration::from_millis(500)),
        ])
        .await;
        let mut config = AppConfig::default();
        config.agnes.base_url = url;
        config.agnes.api_key = Some("test-key".to_string());
        config.agnes.request_timeout_secs = 5;
        config.image_recognition.fallback_after_secs = 1;
        let client = AgnesClient::from_app(&config).expect("client");

        let response = client
            .image_recognition_completions(
                &serde_json::json!({"messages": [{"role": "user", "content": "hello"}]}),
            )
            .await
            .expect("primary response");

        assert_eq!(
            extract_chat_text(&response.value).as_deref(),
            Some("primary")
        );
        assert_eq!(
            response.served_by.upstream_model_name,
            crate::config::MODEL_TEXT
        );
        let requests = requests.lock().expect("requests");
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].body["model"], crate::config::MODEL_TEXT);
        assert_eq!(
            requests[1].body["model"],
            crate::config::IMAGE_RECOGNITION_FALLBACK_MODEL
        );
        drop(requests);
        server.abort();
    }

    #[tokio::test]
    async fn image_recognition_latency_fallback_can_be_disabled() {
        let (url, requests, server) = spawn_mock_server(vec![MockReply::json(
            "200 OK",
            r#"{"choices":[{"message":{"content":"primary"}}]}"#,
        )
        .delayed(Duration::from_millis(1_100))])
        .await;
        let mut config = AppConfig::default();
        config.agnes.base_url = url;
        config.agnes.api_key = Some("test-key".to_string());
        config.agnes.request_timeout_secs = 5;
        config.image_recognition.fallback_enabled = false;
        config.image_recognition.fallback_after_secs = 1;
        let client = AgnesClient::from_app(&config).expect("client");

        let response = client
            .image_recognition_completions(
                &serde_json::json!({"messages": [{"role": "user", "content": "hello"}]}),
            )
            .await
            .expect("primary response");

        assert_eq!(
            extract_chat_text(&response.value).as_deref(),
            Some("primary")
        );
        let requests = requests.lock().expect("requests");
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].body["model"], crate::config::MODEL_TEXT);
        drop(requests);
        server.abort();
    }

    #[tokio::test]
    async fn key_pool_exhaustion_triggers_cross_channel_fallback() {
        // Pre-cool all primary keys so request_target returns class=RateLimit
        // (inherited from cooldown state) instead of class=None.
        let (primary_url, primary_requests, primary_server) =
            spawn_mock_server(vec![MockReply::json("200 OK", r#"{"ok":true}"#)]).await;
        let (backup_url, backup_requests, backup_server) =
            spawn_mock_server(vec![MockReply::json("200 OK", r#"{"backup":true}"#)]).await;
        let config = routed_app(
            &primary_url,
            &["primary-a", "primary-b"],
            &backup_url,
            &["backup-key"],
            "\"auth\", \"rate_limit\", \"connect\", \"server_error\"",
            false,
            5,
        );
        let client = AgnesClient::from_app(&config).expect("routed client");

        // Cool down both primary keys with RateLimit (simulating prior 429s).
        // BTreeMap sorts "backup" before "primary", so primary is channel 1.
        let primary_idx = client
            .routing
            .channels
            .iter()
            .position(|ch| ch.id == "primary")
            .expect("primary channel exists");
        client.mark_channel_key_cooldown_class(primary_idx, 0, 600, Some(FallbackClass::RateLimit));
        client.mark_channel_key_cooldown_class(primary_idx, 1, 600, Some(FallbackClass::RateLimit));

        let response = client
            .chat_completions_for(
                RouteKind::ImageRecognition,
                &serde_json::json!({"messages": []}),
            )
            .await
            .expect("backup should serve after key pool exhaustion");

        assert_eq!(response.served_by.channel_id, "backup");
        assert_eq!(response.served_by.target_ordinal, 1);

        // Primary should receive zero requests (all keys in cooldown).
        assert!(primary_requests.lock().expect("primary").is_empty());
        // Backup should receive exactly one request.
        assert_eq!(backup_requests.lock().expect("backup").len(), 1);

        primary_server.abort();
        backup_server.abort();
    }

    #[tokio::test]
    async fn same_channel_keys_exhaust_before_channel_fallback() {
        let (primary_url, primary_requests, primary_server) =
            spawn_mock_server(vec![MockReply::json(
                "429 Too Many Requests",
                r#"{"error":{"message":"slow down"}}"#,
            )])
            .await;
        let (backup_url, backup_requests, backup_server) =
            spawn_mock_server(vec![MockReply::json("200 OK", r#"{"ok":true}"#)]).await;
        let config = routed_app(
            &primary_url,
            &["primary-a", "primary-b"],
            &backup_url,
            &["backup-key"],
            r#""auth", "rate_limit", "connect", "server_error""#,
            false,
            5,
        );
        let client = AgnesClient::from_app(&config).expect("routed client");

        client
            .images_generations_routed(&serde_json::json!({"prompt": "hello"}))
            .await
            .expect("backup succeeds");

        let primary = primary_requests.lock().expect("primary requests");
        let backup = backup_requests.lock().expect("backup requests");
        assert_eq!(primary.len(), 2);
        assert_eq!(
            primary
                .iter()
                .map(|request| request.authorization.as_deref())
                .collect::<Vec<_>>(),
            vec![Some("Bearer primary-a"), Some("Bearer primary-b")]
        );
        assert!(primary
            .iter()
            .all(|request| request.body["model"] == "primary-model"));
        assert_eq!(backup.len(), 1);
        assert_eq!(
            backup[0].authorization.as_deref(),
            Some("Bearer backup-key")
        );
        assert_eq!(backup[0].body["model"], "backup-model");
        drop(primary);
        drop(backup);
        primary_server.abort();
        backup_server.abort();
    }

    #[tokio::test]
    async fn client_and_decode_failures_do_not_fallback() {
        for (reply, expected_reason) in [
            (
                MockReply::json(
                    "400 Bad Request",
                    r#"{"error":{"message":"bad primary-key request"}}"#,
                ),
                "client_error",
            ),
            (MockReply::json("200 OK", "not-json"), "decode_error"),
        ] {
            let (primary_url, primary_requests, primary_server) =
                spawn_mock_server(vec![reply]).await;
            let (backup_url, backup_requests, backup_server) =
                spawn_mock_server(vec![MockReply::json("200 OK", r#"{"ok":true}"#)]).await;
            let config = routed_app(
                &primary_url,
                &["primary-key"],
                &backup_url,
                &["backup-key"],
                r#""auth", "rate_limit", "connect", "server_error""#,
                false,
                5,
            );
            let client = AgnesClient::from_app(&config).expect("routed client");

            let error = client
                .chat_completions_for(
                    RouteKind::ImageRecognition,
                    &serde_json::json!({"messages": []}),
                )
                .await
                .expect_err("primary failure must stop")
                .to_string();

            assert_eq!(primary_requests.lock().expect("primary").len(), 1);
            assert!(backup_requests.lock().expect("backup").is_empty());
            assert!(error.contains("primary.all"));
            assert!(error.contains(expected_reason));
            assert!(!error.contains("primary-key"));
            primary_server.abort();
            backup_server.abort();
        }
    }

    #[tokio::test]
    async fn timeout_requires_explicit_route_policy() {
        let delayed =
            MockReply::json("200 OK", r#"{"late":true}"#).delayed(Duration::from_millis(1_500));
        let (primary_url, primary_requests, primary_server) =
            spawn_mock_server(vec![delayed.clone()]).await;
        let (backup_url, backup_requests, backup_server) =
            spawn_mock_server(vec![MockReply::json("200 OK", r#"{"ok":true}"#)]).await;
        let config = routed_app(
            &primary_url,
            &["primary-key"],
            &backup_url,
            &["backup-key"],
            r#""auth", "rate_limit", "connect", "server_error""#,
            false,
            1,
        );
        let client = AgnesClient::from_app(&config).expect("routed client");
        assert!(client
            .images_generations_routed(&serde_json::json!({"prompt": "hello"}))
            .await
            .is_err());
        assert_eq!(primary_requests.lock().expect("primary").len(), 1);
        assert!(backup_requests.lock().expect("backup").is_empty());
        primary_server.abort();
        backup_server.abort();

        let (primary_url, _, primary_server) = spawn_mock_server(vec![delayed]).await;
        let (backup_url, backup_requests, backup_server) =
            spawn_mock_server(vec![MockReply::json("200 OK", r#"{"ok":true}"#)]).await;
        let config = routed_app(
            &primary_url,
            &["primary-key"],
            &backup_url,
            &["backup-key"],
            r#""timeout""#,
            false,
            1,
        );
        let client = AgnesClient::from_app(&config).expect("routed client");
        let response = client
            .images_generations_routed(&serde_json::json!({"prompt": "hello"}))
            .await
            .expect("explicit timeout fallback");
        assert_eq!(response.served_by.channel_id, "backup");
        assert_eq!(backup_requests.lock().expect("backup").len(), 1);
        primary_server.abort();
        backup_server.abort();
    }

    #[tokio::test]
    async fn ambiguous_transport_requires_both_policy_gates() {
        for (allow_ambiguous, expect_backup) in [(false, false), (true, true)] {
            let (primary_url, primary_requests, primary_server) =
                spawn_mock_server(vec![MockReply::json("200 OK", "{}").truncated(100)]).await;
            let (backup_url, backup_requests, backup_server) =
                spawn_mock_server(vec![MockReply::json("200 OK", r#"{"ok":true}"#)]).await;
            let config = routed_app(
                &primary_url,
                &["primary-key"],
                &backup_url,
                &["backup-key"],
                r#""ambiguous_transport""#,
                allow_ambiguous,
                5,
            );
            let client = AgnesClient::from_app(&config).expect("routed client");
            let result = client
                .chat_completions_for(
                    RouteKind::ImageRecognition,
                    &serde_json::json!({"messages": []}),
                )
                .await;

            assert_eq!(primary_requests.lock().expect("primary").len(), 1);
            assert_eq!(
                backup_requests.lock().expect("backup").len(),
                usize::from(expect_backup)
            );
            assert_eq!(result.is_ok(), expect_backup);
            primary_server.abort();
            backup_server.abort();
        }
    }

    #[tokio::test]
    async fn video_status_uses_creating_channel_and_key_without_fallback() {
        let (primary_url, primary_requests, primary_server) =
            spawn_mock_server(vec![MockReply::json(
                "503 Service Unavailable",
                r#"{"error":{"message":"primary unavailable"}}"#,
            )])
            .await;
        let (backup_url, backup_requests, backup_server) = spawn_mock_server(vec![
            MockReply::json(
                "429 Too Many Requests",
                r#"{"error":{"message":"first key limited"}}"#,
            ),
            MockReply::json("200 OK", r#"{"id":"task-123","status":"queued"}"#),
            MockReply::json(
                "500 Internal Server Error",
                r#"{"error":{"message":"status unavailable"}}"#,
            ),
        ])
        .await;
        let config = routed_app(
            &primary_url,
            &["primary-key"],
            &backup_url,
            &["backup-a", "backup-b"],
            r#""auth", "rate_limit", "connect", "server_error""#,
            false,
            5,
        );
        let client = AgnesClient::from_app(&config).expect("routed client");

        let (created, binding) = client
            .create_video_task_routed(&serde_json::json!({"prompt": "hello"}))
            .await
            .expect("backup creates video");
        assert_eq!(extract_task_id(&created).as_deref(), Some("task-123"));
        assert_eq!(binding.key_idx, 1);
        assert_eq!(client.routing.channels[binding.channel_idx].id, "backup");
        client.record_task_binding("task-123", binding);

        assert!(client.get_video_task("task-123").await.is_err());

        let primary = primary_requests.lock().expect("primary");
        let backup = backup_requests.lock().expect("backup");
        assert_eq!(primary.len(), 1);
        assert_eq!(primary[0].path, "/v1/videos");
        assert_eq!(backup.len(), 3);
        assert_eq!(
            backup
                .iter()
                .map(|request| request.authorization.as_deref())
                .collect::<Vec<_>>(),
            vec![
                Some("Bearer backup-a"),
                Some("Bearer backup-b"),
                Some("Bearer backup-b")
            ]
        );
        assert_eq!(backup[2].path, "/v1/videos/task-123");
        drop(primary);
        drop(backup);
        primary_server.abort();
        backup_server.abort();
    }

    #[tokio::test]
    async fn image_prompt_enhancement_degrades_once_to_original_prompt() {
        let (primary_url, primary_requests, primary_server) = spawn_mock_server(vec![
            MockReply::json(
                "503 Service Unavailable",
                r#"{"error":{"message":"enhancement unavailable"}}"#,
            ),
            MockReply::json(
                "200 OK",
                r#"{"data":[{"url":"https://example.com/image.png"}]}"#,
            ),
        ])
        .await;
        let (backup_url, backup_requests, backup_server) =
            spawn_mock_server(vec![MockReply::json(
                "503 Service Unavailable",
                r#"{"error":{"message":"backup enhancement unavailable"}}"#,
            )])
            .await;
        let config = routed_app(
            &primary_url,
            &["primary-key"],
            &backup_url,
            &["backup-key"],
            r#""server_error""#,
            false,
            5,
        );
        let client = Arc::new(AgnesClient::from_app(&config).expect("routed client"));
        let tool = crate::tools::image::GenerateImageTool::new(client);

        let result = tool
            .execute(serde_json::json!({
                "prompt": "original image prompt",
                "enhance_prompt": true,
            }))
            .await
            .expect("generation degrades successfully");
        let text = tool_result_text(&result);
        assert_eq!(text.matches("prompt enhancement failed").count(), 1);

        let primary = primary_requests.lock().expect("primary");
        let backup = backup_requests.lock().expect("backup");
        assert_eq!(primary.len(), 2);
        assert_eq!(primary[0].path, "/v1/chat/completions");
        assert_eq!(primary[1].path, "/v1/images/generations");
        assert_eq!(primary[1].body["prompt"], "original image prompt");
        assert_eq!(primary[1].body["model"], "primary-model");
        assert_eq!(backup.len(), 1);
        assert_eq!(backup[0].path, "/v1/chat/completions");
        drop(primary);
        drop(backup);
        primary_server.abort();
        backup_server.abort();
    }

    #[tokio::test]
    async fn video_prompt_enhancement_degrades_once_to_original_prompt() {
        let (primary_url, primary_requests, primary_server) = spawn_mock_server(vec![
            MockReply::json(
                "503 Service Unavailable",
                r#"{"error":{"message":"enhancement unavailable"}}"#,
            ),
            MockReply::json("200 OK", r#"{"id":"video-task","status":"queued"}"#),
        ])
        .await;
        let (backup_url, backup_requests, backup_server) =
            spawn_mock_server(vec![MockReply::json(
                "503 Service Unavailable",
                r#"{"error":{"message":"backup enhancement unavailable"}}"#,
            )])
            .await;
        let config = routed_app(
            &primary_url,
            &["primary-key"],
            &backup_url,
            &["backup-key"],
            r#""server_error""#,
            false,
            5,
        );
        let client = Arc::new(AgnesClient::from_app(&config).expect("routed client"));
        let tool = crate::tools::video::GenerateVideoTool::new(client);

        let result = tool
            .execute(serde_json::json!({
                "prompt": "original video prompt",
                "enhance_prompt": true,
            }))
            .await
            .expect("video creation degrades successfully");
        let text = tool_result_text(&result);
        assert_eq!(text.matches("prompt enhancement failed").count(), 1);
        assert!(text.contains("video-task"));

        let primary = primary_requests.lock().expect("primary");
        let backup = backup_requests.lock().expect("backup");
        assert_eq!(primary.len(), 2);
        assert_eq!(primary[0].path, "/v1/chat/completions");
        assert_eq!(primary[1].path, "/v1/videos");
        assert_eq!(primary[1].body["prompt"], "original video prompt");
        assert_eq!(primary[1].body["model"], "primary-model");
        assert_eq!(backup.len(), 1);
        assert_eq!(backup[0].path, "/v1/chat/completions");
        drop(primary);
        drop(backup);
        primary_server.abort();
        backup_server.abort();
    }

    fn build_client_with_keys(keys: &[&str]) -> AgnesClient {
        let cfg = crate::config::AgnesConfig {
            api_keys: Some(keys.iter().map(|s| (*s).to_string()).collect()),
            ..crate::config::AgnesConfig::default()
        };
        AgnesClient::new(&cfg).expect("client builds with at least one key")
    }

    #[test]
    fn round_robin_cycles_through_keys() {
        let client = build_client_with_keys(&["sk-a", "sk-b", "sk-c"]);
        assert_eq!(client.api_key_count(), 3);
        // 6 picks should cycle through the pool exactly twice.
        let picks: Vec<&str> = (0..6).map(|_| client.next_api_key()).collect();
        assert_eq!(picks, vec!["sk-a", "sk-b", "sk-c", "sk-a", "sk-b", "sk-c"]);
    }

    #[test]
    fn round_robin_single_key_always_returns_it() {
        let client = build_client_with_keys(&["solo"]);
        for _ in 0..5 {
            assert_eq!(client.next_api_key(), "solo");
        }
    }

    #[test]
    fn record_and_lookup_task_key() {
        let client = build_client_with_keys(&["sk-a", "sk-b", "sk-c"]);
        // Unknown task before recording
        assert!(client.key_index_for_task("task-unknown").is_none());

        client.record_task_key("task-1", 1);
        client.record_task_key("task-2", 0);

        assert_eq!(client.key_index_for_task("task-1"), Some(1));
        assert_eq!(client.key_index_for_task("task-2"), Some(0));
        assert!(client.key_index_for_task("task-3").is_none());
    }

    #[test]
    fn record_task_key_overwrites_on_replay() {
        let client = build_client_with_keys(&["sk-a", "sk-b"]);
        client.record_task_key("task-x", 0);
        assert_eq!(client.key_index_for_task("task-x"), Some(0));
        // Re-creating a task with the same id rebinds to the new key.
        client.record_task_key("task-x", 1);
        assert_eq!(client.key_index_for_task("task-x"), Some(1));
    }

    #[tokio::test]
    async fn get_video_task_unknown_id_errors_without_network_call() {
        // Use a bogus base_url; if affinity lookup fails first (as designed),
        // no network call is attempted and we get the clear config error.
        let cfg = crate::config::AgnesConfig {
            api_keys: Some(vec!["sk-x".to_string()]),
            base_url: "http://0.0.0.0:0".to_string(), // never reached
            ..crate::config::AgnesConfig::default()
        };
        let client = AgnesClient::new(&cfg).expect("client builds");

        let err = client.get_video_task("external-task-id").await;
        assert!(err.is_err(), "expected error for unknown task");
        let msg = err.unwrap_err().to_string();
        assert!(
            msg.contains("was not created by this server session"),
            "error message should explain affinity failure, got: {msg}"
        );
    }

    #[test]
    fn key_health_available_by_default() {
        let client = build_client_with_keys(&["sk-a", "sk-b"]);
        assert!(client.key_available(0));
        assert!(client.key_available(1));
    }

    #[test]
    fn mark_cooldown_makes_key_unavailable() {
        let client = build_client_with_keys(&["sk-a", "sk-b"]);
        client.mark_key_cooldown(0, 600);
        assert!(
            !client.key_available(0),
            "cooled-down key should be unavailable"
        );
        assert!(client.key_available(1), "other keys should be unaffected");
    }

    #[test]
    fn cooldown_reports_remaining_seconds() {
        let client = build_client_with_keys(&["sk-a"]);
        // Fresh key: 0 remaining.
        assert_eq!(client.key_cooldown_remaining(0), 0);
        client.mark_key_cooldown(0, 600);
        let remaining = client.key_cooldown_remaining(0);
        assert!(
            (590..=600).contains(&remaining),
            "remaining should be ~600s right after a 600s cooldown, got {remaining}"
        );
    }

    #[test]
    fn select_healthy_key_skips_cooled_down() {
        let client = build_client_with_keys(&["sk-a", "sk-b", "sk-c"]);
        // Cool down keys 0 and 1.
        client.mark_key_cooldown(0, 600);
        client.mark_key_cooldown(1, 600);
        // The healthy selector must return 2 (the only available key). We try
        // multiple picks because round-robin starts at a random position; any
        // available pick must be key 2.
        for _ in 0..6 {
            let idx = client.select_healthy_key_idx();
            assert!(
                client.key_available(idx),
                "select_healthy_key_idx returned a cooled-down key {idx}"
            );
        }
    }

    #[test]
    fn select_healthy_returns_some_index_when_all_cooled() {
        // When every key is cooled down, the selector must still return a
        // valid index (callers will attempt the call and likely fail).
        let client = build_client_with_keys(&["sk-a", "sk-b"]);
        client.mark_key_cooldown(0, 600);
        client.mark_key_cooldown(1, 600);
        let idx = client.select_healthy_key_idx();
        assert!(
            idx < 2,
            "must return an in-range index even when all cooled"
        );
    }

    #[tokio::test]
    async fn retry_exhausts_keys_and_returns_status_error() {
        // Spin up a tiny mock that always returns HTTP 401, so every key gets
        // cooled down and the loop exhausts the pool. Using a real listener
        // lets us assert that retry actually rotates through keys.
        use std::sync::atomic::AtomicUsize as TestAtomic;
        use std::sync::Arc;

        let attempt_counter = Arc::new(TestAtomic::new(0));
        let counter_clone = attempt_counter.clone();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_url = format!("http://{addr}");

        let server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                counter_clone.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let body = b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n";
                let _ = tokio::io::AsyncWriteExt::write_all(&mut sock, body).await;
            }
        });

        let cfg = crate::config::AgnesConfig {
            api_keys: Some(vec!["sk-a".to_string(), "sk-b".to_string()]),
            base_url: server_url,
            // Tiny cooldown so we can observe state quickly.
            key_cooldown_secs: 1,
            ..crate::config::AgnesConfig::default()
        };
        let client = AgnesClient::new(&cfg).expect("client builds");

        let result = client.request_json(Method::GET, "/x", None).await;
        assert!(result.is_err(), "expected error after exhausting keys");
        // Each key gets one attempt → 2 attempts total.
        let attempts = attempt_counter.load(std::sync::atomic::Ordering::Relaxed);
        assert_eq!(
            attempts, 2,
            "retry should rotate through all keys, got {attempts} attempts"
        );
        // Both keys should now be in cooldown.
        assert!(!client.key_available(0));
        assert!(!client.key_available(1));

        server.abort();
    }

    /// Regression: cooled-down keys inside the round-robin scan window must
    /// NOT consume the retry budget. With 4 keys [A, B*, C*, D] (B, C pre-cooled)
    /// and MAX_RETRY_ATTEMPTS=3, the loop must try A then D — not stop after
    /// A + 2 skipped iterations. Verified by counting HTTP requests received
    /// by a mock that returns 429 for every request.
    #[tokio::test]
    async fn retry_budget_skips_cooled_keys_without_counting() {
        use std::sync::atomic::AtomicUsize as TestAtomic;
        use std::sync::Arc;

        let attempt_counter = Arc::new(TestAtomic::new(0));
        let counter_clone = attempt_counter.clone();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_url = format!("http://{addr}");

        let server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                counter_clone.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let body = b"HTTP/1.1 429 Too Many Requests\r\nContent-Length: 0\r\n\r\n";
                let _ = tokio::io::AsyncWriteExt::write_all(&mut sock, body).await;
            }
        });

        let cfg = crate::config::AgnesConfig {
            api_keys: Some(vec![
                "sk-a".to_string(),
                "sk-b".to_string(),
                "sk-c".to_string(),
                "sk-d".to_string(),
            ]),
            base_url: server_url,
            key_cooldown_secs: 1,
            key_rate_limit_cooldown_secs: 1,
            ..crate::config::AgnesConfig::default()
        };
        let client = AgnesClient::new(&cfg).expect("client builds");

        // Pre-cool keys 1 and 2 (sk-b, sk-c). select_healthy_key_idx must
        // return 0 (sk-a) as the first healthy key.
        client.mark_key_cooldown(1, 600);
        client.mark_key_cooldown(2, 600);
        assert!(client.key_available(0), "sk-a should be healthy");
        assert!(!client.key_available(1), "sk-b should be cooled");
        assert!(!client.key_available(2), "sk-c should be cooled");
        assert!(client.key_available(3), "sk-d should be healthy");

        let result = client.request_json(Method::GET, "/x", None).await;
        assert!(result.is_err(), "expected error after exhausting retries");

        let attempts = attempt_counter.load(std::sync::atomic::Ordering::Relaxed);
        // cap = min(4, MAX_RETRY_ATTEMPTS=3) = 3 healthy attempts.
        // Healthy keys reachable in scan order from start_idx=0 are: A (0), D (3).
        // B and C are skipped without consuming budget. So 2 actual requests.
        assert_eq!(
            attempts, 2,
            "retry should make 2 real requests (sk-a then sk-d);              cooled sk-b/sk-c must not consume the budget, got {attempts}"
        );

        server.abort();
    }
}
