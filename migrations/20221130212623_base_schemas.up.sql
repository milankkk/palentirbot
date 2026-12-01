CREATE TABLE IF NOT EXISTS blacklisted_servers (
    guild_id INT8,
    reason    VARCHAR(256),
    PRIMARY KEY (guild_id)
);

CREATE TABLE IF NOT EXISTS blacklisted_users (
    user_id INT8,
    reason  VARCHAR(256),
    PRIMARY KEY (user_id)
);

CREATE TABLE IF NOT EXISTS osu_links (
    discord_id BIGINT PRIMARY KEY,
    osu_user_id BIGINT NOT NULL,
    osu_username TEXT NOT NULL
);

CREATE UNIQUE INDEX IF NOT EXISTS idx_osu_links_osu_user_id ON osu_links (osu_user_id);

CREATE TABLE IF NOT EXISTS web_user_profiles (
    osu_user_id  BIGINT PRIMARY KEY,
    username     TEXT NOT NULL,
    avatar_url   TEXT NOT NULL DEFAULT '',
    country_code TEXT NOT NULL DEFAULT '',
    theme        TEXT NOT NULL DEFAULT '',
    updated_at   BIGINT NOT NULL
);

CREATE TABLE IF NOT EXISTS web_sessions (
    token_hash   BYTEA PRIMARY KEY,
    osu_user_id  BIGINT NOT NULL REFERENCES web_user_profiles(osu_user_id) ON DELETE CASCADE,
    expires_at   BIGINT NOT NULL,
    created_at   BIGINT NOT NULL,
    last_seen_at BIGINT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_web_sessions_expires_at ON web_sessions (expires_at);

CREATE TABLE IF NOT EXISTS discord_link_tokens (
    token_hash  BYTEA PRIMARY KEY,
    discord_id  BIGINT NOT NULL,
    channel_id  BIGINT NOT NULL,
    guild_id    BIGINT,
    expires_at  BIGINT NOT NULL,
    created_at  BIGINT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_discord_link_tokens_expires_at ON discord_link_tokens (expires_at);
CREATE INDEX IF NOT EXISTS idx_discord_link_tokens_discord_id ON discord_link_tokens (discord_id);