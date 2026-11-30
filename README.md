# palentirbot (no correlation)

A modern revival of [shishabot](https://github.com/mezodev0/shishabot) using updated dependencies and asynchronous Rust.

![Preview](https://cdn.insertdomainname.be/example.png)

[**Invite the bot to your server**](https://discord.com/oauth2/authorize?client_id=1490728112173092875&permissions=274878286848&integration_type=0&scope=bot+applications.commands)

### Features
- **Replay Rendering**: `/render` (or reply to any osu! score embed, paste a score URL, or attach `.osr`) with trimming (`start`/`end`), `pitch`, `skin`, `skip`, `offset`, `force`, adaptive bitrate, automatic fail cutoff, caching, and low-VRAM NVENC fallback.
- **Profile Browsing & Unified `/link`**: `/rr`, `/rtop`, and `/rrn` to browse/render recent and top osu!standard scores, backed by unified osu! OAuth2 linking (`/link`) that works standalone or alongside `palentir-web` (unlocks 900p/1080p quality).
- **Miss & Sliderbreak Analyzer**: `/miss` (`!ma`) generates annotated PNG miss cards with pagination; uploading a `.osr` in chat automatically prompts Render / Analyze buttons.
- **Screenshots, Skins & Settings**: `/screenshot` (`!ss`), custom `.osk` skin installs via `/skin`, per-user Danser settings via `/settings`, and server config via `/setup` (default prefix `!`).
- **Plain Replay Site**: Built-in `fileserver/upload.py`, minimal dark watch page (`fileserver/replays/`), and `Caddyfile` for Discord `og:video` embeds and MP4/OSR downloads.
- **Optional Modules**:
  - `../palentir-ai` (`ai` feature, `ENABLE_AI`): Ollama streaming assistant (`/ask`, `@mention`, DMs, `/setup aichannel`, `/aicontext`, `/aiclear`) with vision, web search, osu! tools, and GPU VRAM handoff.
  - `../palentir-web` (`web` feature, `ENABLE_WEB`): Private web UI, `palentir-web-api` backend (`/api/web-render/*`, `/api/analyzer/*`), full Caddy config, and upload receiver.

---

## Setup & Installation

Run the bot using **Docker Compose** (recommended) or **Bare Metal**.

### Method A: Docker Compose (Recommended)

`docker-compose.yml` orchestrates `bot` (Rust bot + danser + ffmpeg + xvfb), `postgres` (PostgreSQL 16), `fileserver`, `caddy`, and optional `ollama` (`--profile ai`).

#### 1. Configure `.env`
```bash
cp .env.example .env
```
Fill in your Discord/osu! keys, custom emoji IDs, `PUBLIC_REPLAY_BASE_URL`, and a strong `UPLOAD_SECRET` (`openssl rand -hex 32`). Use `ENABLE_AI` / `ENABLE_WEB` (default `true`) to toggle optional modules at runtime.

#### 2. Danser Setup
**Automatic:** On first startup, the container downloads Danser and generates default settings if `./data/` is empty. You can also run `./scripts/setup_danser.sh ./data` manually.

#### 3. Start the Stack
```bash
docker compose up -d --build
# With optional Ollama container:
docker compose --profile ai up -d --build
```
*(Note: `Dockerfile` builds inside `palentirbot`. If building with `ai`/`web` features in Docker without sibling repos, switch those deps in `Cargo.toml` to Git URLs or build with `--no-default-features`.)*

---

### Method B: Bare Metal

#### 1. Clone & Configure `.env`
```bash
git clone https://github.com/milankkk/palentirbot.git
cd palentirbot
cp .env.example .env
```
Fill in credentials, `DATABASE_URL`, `UPLOAD_SECRET`, and `PUBLIC_BASE_URL` / `PUBLIC_REPLAY_BASE_URL`.

#### 2. Danser Setup
```bash
./scripts/setup_danser.sh ./data
```
Verify `./data/settings/default.json` (encoder/paths) and `./data/settings/credentials.json` (osu! OAuth).

#### 3. Build
```bash
# Default (core + ai + web; requires ../palentir-ai and ../palentir-web/backend)
cargo build --release

# Core bot + unified /link OAuth only
cargo build --release --no-default-features

# Individual optional features
cargo build --release --no-default-features --features ai
cargo build --release --no-default-features --features web
```
*(Note: Cargo validates `path` entries in `Cargo.toml` even when a feature is off; remove missing optional dep lines if `../palentir-ai` or `../palentir-web` is not cloned locally. Both modules can also be toggled at runtime via `ENABLE_AI` / `ENABLE_WEB`.)*

#### 4. Run
```bash
./bot.sh start   # start | restart | status | stop
```
`bot.sh` launches the upload receiver (auto-preferring `../palentir-web/fileserver` if present, or run `python3 fileserver/upload.py` with `./Caddyfile` for the standalone plain site) and the release binary (`target/release/palentirbot`, required for global slash commands).

#### 5. Profit
Pray and enjoy!
