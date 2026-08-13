# agnes-mcp

A [Model Context Protocol](https://modelcontextprotocol.io) server that exposes the **Agnes AI** free models — image recognition, text-to-image, image-to-image, text-to-video, image-to-video, and keyframe animation — to any MCP-compatible client (Claude Desktop, Cursor, etc.).

Built in Rust with [`rust-mcp-sdk`](https://github.com/rust-mcp-stack/rust-mcp-sdk), statically compilable, Docker-ready, and zero-warning clean.

## Features

| Tool | Description |
| --- | --- |
| `agnes_image_recognition` | Vision / image understanding — describe, analyze, and answer questions about images. Accepts URLs, local files, or base64. Optional `detail`: `low` / `high` / `auto`. |
| `agnes_generate_image` | Text-to-image and image-to-image. Reference images (`image_urls`) accept http(s) URLs, **local file paths**, `data:` URIs, or raw base64 (local files and base64 are encoded inline as `data:` URIs). Optional `enhance_prompt` (expand prompt before generation) and `save_to` (download to local path). |
| `agnes_generate_video` | Text-to-video, image-to-video, multi-image, and keyframe animation. **Asynchronous only**: submits the task and returns a task id immediately. Optional `enhance_prompt`. Poll the result via `agnes_video_status`. |
| `agnes_video_status` | Check the status of a video generation task (single status check, no polling). Call periodically until the task reports `completed`. Optional `save_to` to download once complete. |

## Quick start

### 1. Configure

Generate a config file (or copy `config.example.toml`):

```bash
./agnes-mcp config --output config.toml
```

The generated v0.3 configuration defines channels, channel-local models, and
ordered routes. Set the primary channel key through `AGNES_API_KEY` (recommended):

```bash
export AGNES_API_KEY="sk-..."
```

#### Multiple API keys (round-robin load balancing)

For higher throughput, you can supply multiple API keys per channel. Requests
are distributed across that channel's healthy key pool.

- **Routing TOML**: `api_keys = ["sk-1", "sk-2", "sk-3"]` under a
  `[routing.channels.<name>]` table, or point `api_keys_env` at a
  comma-separated environment variable.
- **Legacy mode**: `[agnes].api_keys`, `AGNES_API_KEYS`, and repeatable
  `--api-key` continue to work.

Inline single/list keys and the channel's named environment sources are merged,
trimmed, and deduplicated in deterministic order.

#### Retry & cooldown (automatic key failover)

When an API key returns HTTP **429** (rate limited) or **401/403** (auth failure
/ revoked), it is automatically cooled down and the request is retried on the
next healthy key in the same channel. Once that target's key attempts are
exhausted, the logical route may advance to its next `channel.model` target:

- **429** → `rate_limit_cooldown_secs` (default **60s**)
- **401 / 403** → `auth_cooldown_secs` (default **600s**)

The default cross-target policy permits `auth`, `rate_limit`, `connect`, and
explicit `server_error`. Timeout and ambiguous transport failures do not
fallback by default, preventing duplicate inference charges or duplicate video
tasks. Ordinary 4xx and malformed success responses also stop immediately.

#### Image recognition latency fallback

Image recognition uses `agnes-2.5-flash` by default. If its request is still
pending after 15 seconds, the server launches one additional request with
`agnes-2.0-flash`. The original request remains active, and the first
successful response wins. Configure or disable this behavior independently:

```toml
[image_recognition]
fallback_enabled = true
fallback_after_secs = 15
fallback_model = "agnes-2.0-flash"
compression_enabled = true
compression_threshold_bytes = 1048576
compression_max_long_edge = 2048
compression_jpeg_quality = 90
```

The equivalent environment variables are
`AGNES_IMAGE_RECOGNITION_FALLBACK_ENABLED`,
`AGNES_IMAGE_RECOGNITION_FALLBACK_AFTER_SECS`, and
`AGNES_IMAGE_RECOGNITION_FALLBACK_MODEL`. Compression settings use
`AGNES_IMAGE_RECOGNITION_COMPRESSION_ENABLED`,
`AGNES_IMAGE_RECOGNITION_COMPRESSION_THRESHOLD_BYTES`,
`AGNES_IMAGE_RECOGNITION_COMPRESSION_MAX_LONG_EDGE`, and
`AGNES_IMAGE_RECOGNITION_COMPRESSION_JPEG_QUALITY`.

Compression is adaptive: inline images at or below 1 MiB are passed through
byte-for-byte. Larger local files, data URIs, and raw base64 images are decoded,
EXIF orientation is applied, the long edge is limited to 2048px, and the result
is encoded as JPEG quality 90. The original is retained when recompression does
not make it smaller. HTTP(S) URLs remain untouched rather than being downloaded
by the MCP server.

#### Video task affinity (important)

Some providers tie each video `task_id` to the upstream identity that created
it. This server pins every video status query to the exact creating channel and
API key. As a consequence:

- A video task created in **session A** (process) cannot be queried from **session B**. You'll see: `video task '...' was not created by this server session`.
- Video status queries are **not retried across keys, models, or channels**,
  even if the bound key is in cooldown.
- Restart the server and previously-created task IDs become unqueryable (affinity is in-process only).

### 2. Run (stdio — for MCP clients)

```bash
./agnes-mcp serve --config config.toml --mode stdio
```

### 3. Run (HTTP/SSE — for network access)

```bash
./agnes-mcp serve --config config.toml --mode hybrid --host 0.0.0.0 --port 8080
```

Transport modes: `stdio`, `http`, `sse`, `hybrid`.

### Connect from an MCP client

Example Claude Desktop / Cursor `mcp.json` entry:

```json
{
  "mcpServers": {
    "agnes": {
      "command": "/path/to/agnes-mcp",
      "args": ["serve", "--config", "/path/to/config.toml", "--mode", "stdio"],
      "env": {
        "AGNES_API_KEY": "sk-..."
      }
    }
  }
}
```

## Configuration

Legacy mode reads configuration in priority order: CLI args > environment
variables > TOML file > defaults. Routing mode resolves each channel only from
its inline keys and explicitly named `api_key_env` / `api_keys_env` sources.
Legacy upstream CLI/environment overrides are rejected in routing mode instead
of silently mutating an arbitrary channel.

| Source | Keys |
| --- | --- |
| Env vars | `AGNES_API_KEY` (or `AGNES_TOKEN`), `AGNES_API_KEYS`, `AGNES_BASE_URL`, `AGNES_MODEL_TEXT`, `AGNES_MODEL_IMAGE`, `AGNES_MODEL_VIDEO`, `AGNES_IMAGE_RECOGNITION_FALLBACK_*`, `AGNES_IMAGE_RECOGNITION_COMPRESSION_*`, `AGNES_DISABLED_TOOLS`, `AGNES_KEY_COOLDOWN_SECS`, `AGNES_KEY_RATE_LIMIT_COOLDOWN_SECS`, `AGNES_MCP_HOST`, `AGNES_MCP_PORT`, `AGNES_MCP_TRANSPORT`, `AGNES_MCP_LOG_LEVEL` |
| TOML `[agnes]` | `base_url`, `api_key`, `api_keys`, `model_text`, `model_image`, `model_video`, `disabled_tools`, `request_timeout_secs`, `key_cooldown_secs`, `key_rate_limit_cooldown_secs` |
| TOML `[image_recognition]` | `fallback_enabled`, `fallback_after_secs`, `fallback_model`, `compression_enabled`, `compression_threshold_bytes`, `compression_max_long_edge`, `compression_jpeg_quality` |
| TOML `[routing.channels.<id>]` | `base_url`, inline or named-env key sources, timeout, key-attempt limit, cooldowns, and channel-local models |
| TOML `[routing.routes.<operation>]` | Ordered `channel.model_alias` targets and optional route-level failure classes |
| TOML `[server]` | `name`, `host`, `port`, `transport_mode` |
| TOML `[logging]` | `level` |

See [`config.example.toml`](config.example.toml) for a fully commented example.

### Channel/model fallback routing

Routing is opt-in and separates connectivity from model identity:

```toml
[routing.fallback]
on = ["auth", "rate_limit", "connect", "server_error"]
allow_ambiguous_transport = false

[routing.channels.primary]
base_url = "https://primary.example.com"
api_key_env = "PRIMARY_API_KEY"

[routing.channels.primary.models.vision]
name = "primary-vision-model"
capabilities = ["chat", "vision"]

[routing.channels.backup]
base_url = "https://backup.example.com"
api_key_env = "BACKUP_API_KEY"

[routing.channels.backup.models.vision]
name = "backup-vision-model"
capabilities = ["chat", "vision"]

[routing.routes.image_recognition]
targets = ["primary.vision", "backup.vision"]
```

The router injects the selected target's upstream model immediately before the
request. A fallback therefore switches base URL, API key, and model atomically.
Four logical routes are available: `image_recognition`, `prompt_enhancement`,
`image_generation`, and `video_generation`. Route-level `on` replaces the
global failure list. `ambiguous_transport` additionally requires
`allow_ambiguous_transport = true`.

Do not mix `[agnes]` and `[routing]` in one file. Existing `[agnes]`
configuration and `AgnesClient::new(&AgnesConfig)` remain supported; the public
`AppConfig` shape gained routing state in v0.3.0, so external struct literals
should use `..AppConfig::default()` or a supported constructor.

### Disabling tools

By default every built-in MCP tool is registered and exposed to clients. If you only
need a subset (e.g. you do not want to expose video generation), list the tool
names to disable in legacy `[agnes].disabled_tools`, or use the provider-neutral
environment/CLI controls in routing mode. Names must match the canonical
identifiers exactly (case-sensitive); unknown names are ignored with a warning.

Available tool names:

- `agnes_image_recognition`
- `agnes_generate_image`
- `agnes_generate_video`
- `agnes_video_status`

Configure via these sources (entries are merged and deduplicated):

- **TOML** (`[agnes]`):

  ```toml
  disabled_tools = ["agnes_generate_video", "agnes_video_status"]
  ```

- **Env**: `AGNES_DISABLED_TOOLS="agnes_generate_video,agnes_video_status"`
- **CLI**: `--disable-tool agnes_generate_video --disable-tool agnes_video_status`
  (repeatable flag).

Default is empty — no tools are disabled.

## Tool parameters

### Configurable models

In routing mode, each model alias has its own upstream `name` beneath
`[routing.channels.<channel>.models.<alias>]`; routes select aliases in fallback
order. Legacy `[agnes]` model fields, environment variables, and CLI flags
remain supported only when `[routing]` is absent.

### `enhance_prompt` (image / video generation)

Both `agnes_generate_image` and `agnes_generate_video` accept an optional `enhance_prompt` boolean (default `false`). When `true`, the chat model first expands the prompt into a rich, detailed generation prompt (subject + scene + style + lighting + composition + quality) before generation. This **adds one extra chat-model round trip (~1–5s)** — leave it `false` if your prompt is already detailed. On enhancement failure, generation falls back to the original prompt and a warning is appended to the output. When successful, the enhanced prompt is echoed for observability.

### `image_urls` accepted formats (image-to-image)

`agnes_generate_image` accepts a list of reference images via `image_urls`. Each entry can be any of:

- **http(s) URL** — passed through unchanged: `https://example.com/ref.png`
- **Local file path** — the file is read and encoded as a `data:` URI inline (no public hosting required): `/path/to/ref.png`
- **`data:` URI** — passed through unchanged: `data:image/png;base64,...`
- **Raw base64 text** — wrapped as `data:image/png;base64,<input>`

This matches the Agnes API behavior, which supports `data:` URIs in `extra_body.image` for image-to-image generation. `agnes_image_recognition` also accepts the same set of input formats.

### `save_to` (image / video download)

`agnes_generate_image`, `agnes_generate_video`, and `agnes_video_status` accept an optional `save_to` path. When set, the generated asset is downloaded to that local path (a directory for multiple images, or a file path for a single file). `agnes_generate_video` is asynchronous-only and returns a task id without downloading; use `agnes_video_status` with `save_to` to download the video once the task reports `completed`. Download failures are reported in the output but do not suppress the returned URL.

## CLI

```bash
agnes-mcp serve    # start the MCP server
agnes-mcp health   # check Agnes API connectivity
agnes-mcp config   # generate an example configuration file
```

Run `agnes-mcp serve --help` for all flags.

## Build

```bash
cargo build --release
```

Requirements: Rust 1.74+ (edition 2021). The project uses `rustls` (no OpenSSL), so static/musl builds work without any system TLS dependency.

### Static (musl) build

```bash
rustup target add x86_64-unknown-linux-musl
cargo build --release --target x86_64-unknown-linux-musl
```

## Docker

```bash
# Standard (distroless runtime)
docker build -t agnes-mcp .

# Alpine (with shell, for debugging)
docker build -f Dockerfile.alpine -t agnes-mcp:alpine .

# Scratch (tiny static image)
docker build -f Dockerfile.scratch -t agnes-mcp:scratch .

docker run --rm -p 8080:8080 -e AGNES_API_KEY="sk-..." agnes-mcp
```

Or with Docker Compose:

```bash
AGNES_API_KEY="sk-..." docker compose up --build
```

## Project structure

```
src/
  main.rs              Entry point + CLI
  lib.rs               Library root, logging init
  cli/                 clap commands (serve / health / config)
  config/              TOML + env configuration
  error/               Error types
  server/              AgnesServer, MCP handler, transports
  tools/               MCP tools + shared Agnes HTTP client
    agnes_client.rs    Agnes API client (chat / image / video)
    image_recognition.rs  agnes_image_recognition
    image.rs           agnes_generate_image
    video.rs           agnes_generate_video + agnes_video_status
    prompt.rs          prompt enhancement helper (internal, not an MCP tool)
    health.rs          CLI health check (not an MCP tool)
  utils/               Input validation & image encoding helpers
```

## Quality gates

This project enforces zero warnings:

```bash
cargo fmt -- --check
cargo clippy --all-targets -- -D warnings
cargo clippy --all-features --all-targets -- -D warnings
cargo test --all-features
```

## License

MIT
