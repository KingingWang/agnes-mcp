//! Implementation of the `serve`, `health`, and `config` commands.

use crate::cli::commands::{ConfigArgs, HealthArgs, ServeArgs};
use crate::config::AppConfig;
use crate::error::Error;
use crate::routing::{ResolvedRoutingConfig, RouteKind};
use crate::AgnesServer;
use std::path::Path;

/// Apply CLI argument overrides onto the loaded configuration.
fn apply_cli_overrides(config: &mut AppConfig, args: &ServeArgs) -> Result<(), Error> {
    if config.routing.is_some() && has_legacy_upstream_override(args) {
        return Err(Error::config(
            "legacy upstream overrides (--base-url, --api-key, --model-text, \
             --model-image, --model-video and their AGNES_* environment forms) \
             cannot be used with [routing]; configure each routing channel in TOML",
        ));
    }

    if let Some(base) = &args.base_url {
        config.agnes.base_url = base.trim_end_matches('/').to_string();
    }
    // CLI keys merge into the multi-key pool (in addition to env/TOML sources).
    // Effective keys are deduped later by `AgnesConfig::effective_api_keys`.
    if !args.api_key.is_empty() {
        let trimmed: Vec<String> = args
            .api_key
            .iter()
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty())
            .collect();
        if !trimmed.is_empty() {
            let mut merged = config.agnes.api_keys.clone().unwrap_or_default();
            merged.extend(trimmed);
            config.agnes.api_keys = Some(merged);
        }
    }
    if let Some(mode) = &args.mode {
        config.server.transport_mode.clone_from(mode);
    }
    if let Some(host) = &args.host {
        config.server.host.clone_from(host);
    }
    if let Some(port) = args.port {
        config.server.port = port;
    }
    if let Some(m) = &args.model_text {
        config.agnes.model_text.clone_from(m);
    }
    if let Some(m) = &args.model_image {
        config.agnes.model_image.clone_from(m);
    }
    if let Some(m) = &args.model_video {
        config.agnes.model_video.clone_from(m);
    }
    // CLI --disable-tool entries merge into the disabled list (in addition to
    // env/TOML sources). Unknown names are filtered later at registry build.
    if !args.disable_tool.is_empty() {
        let mut merged = config.agnes.disabled_tools.clone();
        merged.extend(args.disable_tool.iter().cloned());
        config.agnes.disabled_tools = merged;
    }
    Ok(())
}

fn has_legacy_upstream_override(args: &ServeArgs) -> bool {
    args.base_url.is_some()
        || !args.api_key.is_empty()
        || args.model_text.is_some()
        || args.model_image.is_some()
        || args.model_video.is_some()
}

/// Load configuration from file, env, and CLI overrides.
fn load_config(args: &ServeArgs) -> Result<AppConfig, Box<dyn std::error::Error>> {
    let mut config = if args.config.exists() {
        tracing::info!("loading configuration from {}", args.config.display());
        AppConfig::from_file(&args.config)?
    } else {
        tracing::warn!(
            "config file '{}' not found, using defaults",
            args.config.display()
        );
        AppConfig::default()
    };

    config.apply_env();
    apply_cli_overrides(&mut config, args)?;
    config.validate()?;
    Ok(config)
}

/// Run the `serve` command.
///
/// # Errors
///
/// Returns an error if configuration loading, server creation, or serving fails.
pub async fn run_serve_command(args: ServeArgs) -> Result<(), Box<dyn std::error::Error>> {
    let config = load_config(&args)?;

    crate::init_logging(&config.logging.level)?;

    tracing::info!("starting Agnes MCP server v{}", crate::VERSION);
    log_routing_summary(&config)?;
    tracing::info!(transport = %config.server.transport_mode, "server transport configured");

    let server = AgnesServer::new(config.clone())?;
    server.run_with_configured_mode().await?;
    Ok(())
}

/// Run the `health` command.
///
/// Probes the Agnes API directly (does not go through the MCP tool registry,
/// since `health_check` is no longer registered as an MCP tool).
///
/// # Errors
///
/// Returns an error if configuration loading or the HTTP client fails.
pub async fn run_health_command(args: HealthArgs) -> Result<(), Box<dyn std::error::Error>> {
    let config = load_config(&args.serve)?;
    crate::init_logging("warn")?;

    // Build a client directly for the probe; no tool registry needed.
    let client = crate::tools::agnes_client::AgnesClient::from_app(&config)?;
    let report = crate::tools::health::run_health_check(&client, args.verbose).await;
    println!("{report}");
    Ok(())
}

/// Run the `config` command: write an example configuration file.
///
/// # Errors
///
/// Returns an error if the file cannot be written.
pub fn run_config_command(args: &ConfigArgs) -> Result<(), Box<dyn std::error::Error>> {
    if args.output.exists() && !args.force {
        return Err(format!(
            "file '{}' already exists; use --force to overwrite",
            args.output.display()
        )
        .into());
    }
    write_example_config(&args.output)?;
    println!("example configuration written to {}", args.output.display());
    Ok(())
}

/// The bundled example configuration text.
pub const EXAMPLE_CONFIG: &str = include_str!("../../config.example.toml");

/// Write the example configuration to a path.
fn write_example_config(path: &Path) -> std::io::Result<()> {
    std::fs::write(path, EXAMPLE_CONFIG)
}

fn log_routing_summary(config: &AppConfig) -> Result<(), Error> {
    let routing = ResolvedRoutingConfig::from_app(config)?;
    for channel in &routing.channels {
        tracing::info!(
            channel = %channel.id,
            base_url = %channel.base_url,
            key_count = channel.api_keys.len(),
            "upstream channel configured"
        );
    }
    for kind in [
        RouteKind::ImageRecognition,
        RouteKind::PromptEnhancement,
        RouteKind::ImageGeneration,
        RouteKind::VideoGeneration,
    ] {
        let Ok(route) = routing.route(kind) else {
            continue;
        };
        let targets = route
            .targets
            .iter()
            .map(|target| {
                format!(
                    "{}.{}",
                    routing.channels[target.channel_idx].id, target.model_alias
                )
            })
            .collect::<Vec<_>>()
            .join(" -> ");
        tracing::info!(route = kind.as_str(), targets, "upstream route configured");
    }
    tracing::info!(
        fallback_enabled = config.image_recognition.fallback_enabled,
        fallback_after_secs = config.image_recognition.fallback_after_secs,
        fallback_model = %config.image_recognition.fallback_model,
        compression_enabled = config.image_recognition.compression_enabled,
        compression_threshold_bytes = config.image_recognition.compression_threshold_bytes,
        compression_max_long_edge = config.image_recognition.compression_max_long_edge,
        compression_jpeg_quality = config.image_recognition.compression_jpeg_quality,
        "image recognition resilience and preprocessing configured"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::commands::{Cli, Commands};
    use clap::Parser;
    use std::io::Write;
    use std::path::PathBuf;

    fn args() -> ServeArgs {
        ServeArgs {
            config: PathBuf::from("config.toml"),
            base_url: None,
            api_key: Vec::new(),
            mode: None,
            host: None,
            port: None,
            model_text: None,
            model_image: None,
            model_video: None,
            disable_tool: Vec::new(),
        }
    }

    fn routing_config() -> AppConfig {
        let mut config =
            AppConfig::from_toml_str(EXAMPLE_CONFIG).expect("bundled routing example parses");
        config
            .routing
            .as_mut()
            .expect("routing example")
            .channels
            .get_mut("agnes")
            .expect("agnes channel")
            .api_key = Some("test-key".to_string());
        config
    }

    #[test]
    fn routing_rejects_legacy_upstream_cli_override() {
        let mut config = routing_config();
        let mut options = args();
        options.base_url = Some("https://legacy.example.com".to_string());
        let error = apply_cli_overrides(&mut config, &options)
            .expect_err("legacy override must fail")
            .to_string();
        assert!(error.contains("[routing]"));
        assert!(error.contains("--base-url"));

        let mut config = routing_config();
        let mut options = args();
        options.api_key = vec!["legacy-key".to_string()];
        assert!(apply_cli_overrides(&mut config, &options).is_err());

        let mut config = routing_config();
        let mut options = args();
        options.model_text = Some("legacy-model".to_string());
        assert!(apply_cli_overrides(&mut config, &options).is_err());
    }

    #[test]
    fn routing_accepts_server_and_tool_cli_controls() {
        let mut config = routing_config();
        let mut options = args();
        options.mode = Some("http".to_string());
        options.host = Some("0.0.0.0".to_string());
        options.port = Some(9000);
        options.disable_tool = vec!["agnes_generate_video".to_string()];

        apply_cli_overrides(&mut config, &options).expect("provider-neutral overrides");

        assert_eq!(config.server.transport_mode, "http");
        assert_eq!(config.server.host, "0.0.0.0");
        assert_eq!(config.server.port, 9000);
        assert_eq!(
            config.agnes.disabled_tools,
            vec!["agnes_generate_video".to_string()]
        );
        config.validate().expect("routing remains valid");
    }

    #[test]
    fn routing_channel_can_explicitly_use_legacy_named_key_env() {
        let _env = crate::config::env_test_lock();
        let previous_key = std::env::var_os("AGNES_API_KEY");
        std::env::set_var("AGNES_API_KEY", "routing-channel-key");

        let mut file = tempfile::NamedTempFile::new().expect("temporary config");
        file.write_all(EXAMPLE_CONFIG.as_bytes())
            .expect("write routing config");
        let arguments = vec![
            std::ffi::OsString::from("agnes-mcp"),
            std::ffi::OsString::from("serve"),
            std::ffi::OsString::from("--config"),
            file.path().as_os_str().to_owned(),
        ];
        let cli = Cli::try_parse_from(arguments).expect("parse CLI");
        let Commands::Serve(options) = cli.command else {
            panic!("expected serve command");
        };

        assert!(
            options.api_key.is_empty(),
            "environment key must not masquerade as a legacy CLI override"
        );
        let config = load_config(&options).expect("routing config loads from named key env");
        assert!(config.routing.is_some());

        if let Some(value) = previous_key {
            std::env::set_var("AGNES_API_KEY", value);
        } else {
            std::env::remove_var("AGNES_API_KEY");
        }
    }
}
