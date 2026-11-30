# palentirbot

Asynchronous Rust Discord bot for osu!standard replay rendering (via [danser-go](https://github.com/Wieku/danser-go)), miss/sliderbreak analysis, score screenshots, custom skin management, and an optional Ollama AI assistant module.

## Modular Repository Layout

The stack is split into three repositories so the core bot stays public and self-contained while the AI crate and custom web frontend can be maintained independently:

| Repository | Role | Required |
| :--- | :--- | :--- |
| `palentirbot` (this repo) | Core Discord bot, Danser renderer, miss analyzer, unified osu! OAuth / Discord linking + health HTTP server (`127.0.0.1:5556`), and plain replay fileserver + Caddy embed site (`127.0.0.1:5555`). | Yes |
| `../palentir-ai` | Optional Rust library crate providing the Ollama backend, streaming tool loop, web search/browse, and live osu! API tools (`ai` Cargo feature, runtime `ENABLE_AI`). | Optional |
| `../palentir-web` | Optional private web frontend (`replays/`), Rust web API backend crate (`backend/` -> `palentir-web-api`, `web` Cargo feature, runtime `ENABLE_WEB`), full Caddy config (`caddy/`), and upload receiver (`fileserver/`). | Optional |

## Features and Commands

Default prefix is `!` (configurable per server via `/setup setprefix`). Most commands are available as both `/` slash commands and prefix commands.

### Replay Rendering
- `/render`, `!render`, context menu `Render score`: Render an osu!standard replay from an attached `.osr`, an osu! score URL, or by replying to a Bathbot/Owobot-style score embed.
- Prefix/slash render options:
  - `start=MM:SS` / `end=MM:SS` (or seconds): Trim output to a time range.
  - `pitch=<float>`: Override audio pitch.
  - `skin="<name>"`: Override skin for this render.
  - `skip`: Skip beatmap intro.
  - `offset=<ms>`: Adjust audio offset.
  - `force`: Bypass cached render output.
- Pipeline capabilities:
  - Adaptive bitrate planning to stay under Discord embed size limits.
  - Automatic fail-cutoff detection for failed plays.
  - Render output caching, per-user queue limits, and interactive cancel button.
  - GPU lock coordination and automatic low-VRAM NVENC retry fallback.

### Profile and Score Browsing
- `/rr`, `!rr [user]`: List recent renderable osu!standard plays with interactive render buttons.
- `/rtop`, `!rtop [user]`: Paginated list of renderable osu!standard plays from a player's top 200.
- `/rrn`, `!rrn [user]`: Analyze and immediately render the player's latest osu!standard play.
- `/link`, `!link`: Verify and link your Discord account to your osu! profile via unified osu! OAuth2 (unlocks `rr`, `rtop`, `rrn` defaults and 900p/1080p quality tiers; works with or without `palentir-web`).

### Screenshots
- `/screenshot`, `!ss <time>`, `!screenshot <time>`: Capture a PNG frame at a given timestamp from an `.osr`, score URL, or replied score embed.

### Miss and Sliderbreak Analyzer
- `/miss`, `!miss`, `!ma`: Analyze misses and sliderbreaks from an `.osr`, score URL, username, or replied score embed, generating annotated PNG cards with interactive pagination.
- Passive `.osr` upload prompt: Uploading a `.osr` file in chat automatically offers quick action buttons to render or analyze it.

### User Settings and Skins
- `/settings`: Manage per-user Danser settings (`menu`, `view`, `edit`, `preset`, `copy`, `default`), including quality tiers (`720p60`, `900p60`, `1080p60`).
- `/skin`: Manage custom osu! skins (list, add via direct `.osk` URL with SSRF validation and safe ZIP extraction, remove).
- `!skinlist` / `!skins`: List installed skins.

### Utility, Moderation, and Administration
- `/queue`, `!queue`: Display active render progress and pending queue entries.
- `/help`, `!help`: Interactive slash command browser and prefix command list.
- `/ping`, `!ping`: Measure bot latency.
- `/invite`, `!invite`: Generate the bot invite URL.
- `!kys`: Sends the configured reaction GIF.
- `/setup`: Server administrator settings:
  - `/setup view`: Show current server prefix and channel settings.
  - `/setup setprefix <prefix>`: Set a custom text command prefix (up to 16 characters).
  - `/setup aichannel [channel]` (requires `ai` feature): Set or clear a dedicated prefixless AI chat channel.
  - `/setup prevent ai [mode] [channel]` (requires `ai` feature): Block or allow AI features in a channel.
- `/blacklist`: Manage PostgreSQL-backed server and user blacklists.
- `/owner`: Owner-only controls for cache statistics, default Danser settings, and (with `ai` feature) runtime Ollama model/parameter management.

### Optional AI Assistant (`ai` Feature / `palentir-ai`)
When compiled with the `ai` feature (enabled by default):
- Triggers: `/ask`, `!ask` (`!ai`, `!a`), `@mention`, direct messages, direct replies to bot AI messages, or any message in `/setup aichannel`.
- Context controls: `/aicontext` (`!aicontext`, `!context`, `!aic`) displays context window usage and engine stats; `/aiclear` sets a per-channel history cutoff and reloads `prompt.txt`.
- Capabilities: Streaming Ollama responses, vision/image attachments, configurable thinking depth, SSRF-protected web search and page browsing (SearXNG or direct DuckDuckGo/Bing/Wikimedia), live osu! API and PP lookup tools, and automatic VRAM unloading before Danser GPU renders.

### Local HTTP API, Unified Auth, and Plain Replay Site
- Core HTTP server (`127.0.0.1:5556`, always active): Exposes `/api/web-render/health`, `/api/web-render/queue`, and the unified osu! OAuth2 / Discord linking endpoints (`/api/auth/osu/*`, `/api/auth/me`, `/api/auth/theme`, `/api/auth/logout`). When `web` is disabled or `ENABLE_WEB=false`, Discord `/link` OAuth renders a standalone dark HTML confirmation page so linking works without the custom site.
- Optional Web Backend API (`web` feature / `../palentir-web/backend`, controlled at runtime by `ENABLE_WEB=true`): Mounts `/api/web-render/{config,inspect,submit,jobs/*}` and `/api/analyzer/*` (including skin manifest/asset serving) on `127.0.0.1:5556`.
- Plain replay site (`fileserver/upload.py`, `fileserver/replays/{watch.html,404.html}`, `Caddyfile`): Minimal dark page for Discord `og:video`/`og:image` embeds, HTML5 playback, MP4 download, and conditional `.osr` download when a matching replay file exists.

## Building and Running

### Prerequisites
- Rust toolchain (1.92+)
- PostgreSQL 16+
- FFmpeg and Xvfb (for headless Danser rendering)
- Python 3 (for the replay upload receiver)
- Caddy 2 (for serving replays and reverse-proxying)
- Optional: Ollama (if building with the `ai` feature)

### 1. Environment Configuration
```bash
cp .env.example .env
```
Set the required values in `.env`:
- Discord & osu!: `DISCORD_TOKEN`, `OSU_CLIENT_ID`, `OSU_CLIENT_SECRET`, `OWNERS_USER_ID`, `DEV_GUILD_ID`
- Database: `DATABASE_URL`
- Replay hosting: `PUBLIC_REPLAY_BASE_URL`, `UPLOAD_SECRET` (`openssl rand -hex 32`), `UPLOAD_URL`, `UPLOAD_PORT`
- Paths: `DANSER_PATH`, `FOLDERS_PATH`
- Discord emoji IDs: `EMOJI_HIT_*`, `GRADE_*`
- Runtime feature toggles (default `true`): `ENABLE_AI`, `ENABLE_WEB`
- Optional AI variables: `OLLAMA_URL`, `OLLAMA_MODEL`, `AI_SYSTEM_PROMPT`, `SEARXNG_URL`

### 2. Danser Setup
```bash
./scripts/setup_danser.sh ./data
```
Verify `./data/settings/default.json` and `./data/settings/credentials.json` match your encoder and osu! OAuth settings.

### 3. Bare-Metal Build

Default build includes both optional crates (`default = ["ai", "web"]`, requiring sibling `../palentir-ai` and `../palentir-web/backend`):
```bash
cargo build --release
```

Individual feature combinations:
```bash
# Core bot + unified osu! OAuth only (no AI, no web API backend)
cargo build --release --no-default-features

# Core bot + AI only
cargo build --release --no-default-features --features ai

# Core bot + web API backend only
cargo build --release --no-default-features --features web
```
At runtime, a binary built with `ai` and/or `web` can still toggle either module off via `ENABLE_AI=false` or `ENABLE_WEB=false` in `.env` (both default to `true`).

Note: Cargo resolves `path` entries in `Cargo.toml` even for disabled optional features. If `../palentir-ai` or `../palentir-web/backend` is not present on disk, remove the missing optional dependency line from `Cargo.toml` (or point it to a Git URL) before building without that feature.

### 4. Running Services
Use the included process manager script:
```bash
./bot.sh start
./bot.sh restart
./bot.sh status
./bot.sh stop
```
`bot.sh` starts the replay upload server (automatically preferring `../palentir-web/fileserver` if present, otherwise falling back to `../fileserver`, or you can run `python3 fileserver/upload.py` directly for the standalone plain site) and the compiled release binary (`target/release/palentirbot`).

Release mode is required for global Discord slash command registration (debug builds register commands only to `DEV_GUILD_ID`).

### 5. Plain Site vs Private Web Repo (`palentir-web`)
- Plain site (included here): Run `fileserver/upload.py` and use `./Caddyfile` with `./fileserver/replays` for Discord embeds and MP4/OSR downloads.
- Private site (`../palentir-web`): Clone `palentir-web` alongside `palentirbot` and deploy its Caddyfile (`caddy/install_caddy.sh`). `./bot.sh` will automatically launch `../palentir-web/fileserver/again.py`.

### 6. Docker / Podman Compose
`docker-compose.yml` and `podman-compose.yml` orchestrate `bot`, `postgres`, `fileserver`, `caddy`, and `ollama`:
```bash
docker compose up -d --build
# or
podman compose up -d --build
```
Note: `Dockerfile` and `Containerfile` build inside the `palentirbot` directory context. When building containerized images with `ai` or `web` features enabled, either switch those dependencies in `Cargo.toml` to Git URLs or build with `--no-default-features` as noted above.
