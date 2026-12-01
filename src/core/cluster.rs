use eyre::{Context as _, Result};
use twilight_gateway::{bucket, Config, Intents, MessageSender, Shard};
use twilight_http::Client;

pub async fn build_shards(
    token: &str,
    http: &Client,
) -> Result<(Vec<Shard>, Vec<MessageSender>)> {
    let intents = Intents::GUILDS
        | Intents::GUILD_MEMBERS
        | Intents::GUILD_MESSAGES
        | Intents::DIRECT_MESSAGES
        | Intents::MESSAGE_CONTENT;

    let config = Config::new(token.to_owned(), intents);

    let info = http
        .gateway()
        .authed()
        .await
        .context("failed to fetch recommended shard count")?
        .model()
        .await
        .context("failed to deserialize gateway info")?;

    let shards: Vec<Shard> = bucket(0, 1, info.shards)
        .map(|id| Shard::with_config(id, config.clone()))
        .collect();

    let senders = shards.iter().map(|s| s.sender()).collect();

    Ok((shards, senders))
}
