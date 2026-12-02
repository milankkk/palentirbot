#[cfg(feature = "ai")]
use crate::core::ai::AiClient;
use eyre::{Result, WrapErr};
use flexmap::tokio::TokioMutexMap;
use rosu_v2::{Osu, error::OsuError};
use std::{
    sync::{Arc, Mutex, MutexGuard, RwLock},
    time::{Duration, Instant},
};
use tokio::fs;
use twilight_gateway::{MessageSender, Shard};
use twilight_http::{Client, client::InteractionClient};
use twilight_model::{
    channel::message::AllowedMentions,
    id::{
        Id,
        marker::{ApplicationMarker, MessageMarker, UserMarker},
    },
};

use crate::{
    core::BotConfig, custom_client::CustomClient, database::Database, pagination::Pagination,
    util::hasher::IntBuildHasher,
};

use super::{Cache, ReplayQueue, cluster::build_shards, settings::RootSettings, stats::BotStats};

use self::skin_list::SkinList;

mod configs;
mod skin_list;

pub struct Context {
    pub cache: Cache,
    pub shard_senders: Vec<MessageSender>,
    pub http: Arc<Client>,
    pub paginations: TokioMutexMap<Id<MessageMarker>, Pagination, IntBuildHasher>,
    pub stats: BotStats,
    pub replay_queue: ReplayQueue,
    root_settings: RootSettings,
    skin_list: Mutex<SkinList>,
    application_id: Id<ApplicationMarker>,
    clients: Clients,
    osu_refresh_lock: tokio::sync::Mutex<Option<Instant>>,
    gpu_lock: tokio::sync::Mutex<()>,
    #[cfg(feature = "ai")]
    ai: Option<AiClient>,
}

/// Execute an async osu! API call against `ctx.osu()`, refreshing the OAuth client once on 401/NoToken.
#[macro_export]
macro_rules! osu_call {
    ($ctx:expr, |$osu:ident| $req:expr) => {{
        let $osu = $ctx.osu();
        match $req.await {
            Ok(val) => Ok(val),
            Err(err) => {
                if $crate::core::Context::is_osu_auth_error(&err) {
                    if let Ok($osu) = $ctx.refresh_osu_client().await {
                        $req.await
                    } else {
                        Err(err)
                    }
                } else {
                    Err(err)
                }
            }
        }
    }};
}

impl Context {
    pub fn interaction(&self) -> InteractionClient<'_> {
        self.http.interaction(self.application_id)
    }

    pub fn bot_user_id(&self) -> Id<UserMarker> {
        self.application_id.cast()
    }

    /// Build the Discord OAuth2 bot + application-commands invite URL.
    pub fn invite_url(&self) -> String {
        format!(
            "https://discord.com/oauth2/authorize?client_id={}&permissions=274878286848&integration_type=0&scope=bot+applications.commands",
            self.bot_user_id()
        )
    }

    pub fn osu(&self) -> Arc<Osu> {
        Arc::clone(
            &self
                .clients
                .osu
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        )
    }

    pub fn is_osu_auth_error(err: &OsuError) -> bool {
        matches!(err, OsuError::NoToken)
            || matches!(err, OsuError::Response { status, .. } if status.as_u16() == 401)
    }

    pub async fn refresh_osu_client(&self) -> Result<Arc<Osu>> {
        let mut guard = self.osu_refresh_lock.lock().await;
        if let Some(last) = *guard
            && last.elapsed() < Duration::from_secs(10)
        {
            return Ok(self.osu());
        }

        let config = BotConfig::get();
        let fresh = Arc::new(
            Osu::new(
                config.tokens.osu_client_id,
                &config.tokens.osu_client_secret,
            )
            .await
            .wrap_err("failed to re-authenticate osu! API client")?,
        );
        {
            let mut slot = self
                .clients
                .osu
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *slot = Arc::clone(&fresh);
        }
        *guard = Some(Instant::now());
        info!("Re-authenticated osu! API client");

        Ok(fresh)
    }

    pub fn psql(&self) -> &Database {
        &self.clients.psql
    }

    pub fn client(&self) -> &CustomClient {
        &self.clients.custom
    }

    pub fn skin_list(&self) -> MutexGuard<'_, SkinList> {
        self.skin_list
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[cfg(feature = "ai")]
    pub fn ai(&self) -> Option<&AiClient> {
        self.ai.as_ref()
    }

    pub fn ai_enabled(&self) -> bool {
        #[cfg(feature = "ai")]
        {
            self.ai.is_some()
        }
        #[cfg(not(feature = "ai"))]
        {
            false
        }
    }

    pub fn web_enabled(&self) -> bool {
        cfg!(feature = "web") && BotConfig::get().enable_web
    }

    pub fn gpu_lock(&self) -> &tokio::sync::Mutex<()> {
        &self.gpu_lock
    }

    pub async fn new() -> Result<(Self, Vec<Shard>)> {
        let config = BotConfig::get();

        create_missing_folders_and_files(config).await?;

        let discord_token = &config.tokens.discord;

        let bytes = fs::read(config.paths.server_settings())
            .await
            .context("failed to read server settings file")?;

        let root_settings =
            serde_json::from_slice(&bytes).context("failed to deserialize server settings file")?;

        let mentions = AllowedMentions {
            replied_user: true,
            ..Default::default()
        };

        let http = Client::builder()
            .token(discord_token.to_owned())
            .timeout(Duration::from_secs(30))
            .remember_invalid_token(false)
            .default_allowed_mentions(mentions)
            .build();

        let http = Arc::new(http);

        let current_user = http.current_user().await?.model().await?;
        let application_id = current_user.id.cast();

        info!(
            "Connecting to Discord as {}#{}...",
            current_user.name, current_user.discriminator
        );

        let psql =
            Database::new(&config.database_url).wrap_err("failed to create database client")?;
        psql.run_migrations()
            .await
            .wrap_err("failed to run database migrations")?;

        let osu_client_id = config.tokens.osu_client_id;
        let osu_client_secret = &config.tokens.osu_client_secret;
        let osu = Osu::new(osu_client_id, osu_client_secret).await?;

        let custom = CustomClient::new();

        let cache = Cache::new();
        let stats = BotStats::new();

        let clients = Clients::new(osu, custom, psql);
        let (shards, shard_senders) = build_shards(discord_token, &http).await?;

        let paginations = TokioMutexMap::with_shard_amount_and_hasher(16, IntBuildHasher);

        let ctx = Self {
            cache,
            http,
            clients,
            osu_refresh_lock: tokio::sync::Mutex::new(None),
            gpu_lock: tokio::sync::Mutex::new(()),
            shard_senders,
            application_id,
            root_settings,
            paginations,
            stats,
            replay_queue: ReplayQueue::load().await,
            skin_list: Mutex::default(),
            #[cfg(feature = "ai")]
            ai: if config.enable_ai {
                Some(AiClient::new(config.paths.folders().clone()).await)
            } else {
                info!("AI module disabled via ENABLE_AI=false");
                None
            },
        };

        Ok((ctx, shards))
    }
}

#[cfg(feature = "ai")]
impl palentir_ai::OsuClientRefresher for Context {
    fn current_osu(&self) -> Arc<Osu> {
        self.osu()
    }

    fn refresh_osu<'a>(
        &'a self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Arc<Osu>>> + Send + 'a>> {
        Box::pin(self.refresh_osu_client())
    }
}

struct Clients {
    custom: CustomClient,
    osu: RwLock<Arc<Osu>>,
    psql: Database,
}

impl Clients {
    fn new(osu: Osu, custom: CustomClient, psql: Database) -> Self {
        Self {
            osu: RwLock::new(Arc::new(osu)),
            custom,
            psql,
        }
    }
}

async fn create_missing_folders_and_files(config: &BotConfig) -> Result<()> {
    for (name, path) in [
        ("Downloads", config.paths.downloads()),
        ("Replays", config.paths.replays()),
        ("Skins", config.paths.skins()),
        ("Songs", config.paths.songs()),
    ] {
        fs::create_dir_all(&path)
            .await
            .with_context(|| format!("failed to create {name} folder"))?;
    }

    let danser_entry = match fs::read_dir(config.paths.danser()).await {
        Ok(mut dir) => dir.next_entry().await.ok().flatten(),
        Err(_) => None,
    };

    ensure!(
        danser_entry.is_some(),
        "danser not found! please download from https://github.com/Wieku/danser-go/releases/"
    );

    let danser_bin = config.paths.danser().join("danser");
    if tokio::fs::metadata(&danser_bin)
        .await
        .is_ok_and(|m| m.is_dir())
    {
        warn!(
            path = ?danser_bin,
            "`DANSER_PATH/danser` is a directory instead of the danser executable binary; replay rendering will fail until danser files are placed directly inside DANSER_PATH"
        );
    }

    let server_settings = config.paths.server_settings();
    if !tokio::fs::try_exists(&server_settings)
        .await
        .unwrap_or(false)
    {
        crate::util::fs::write_bytes_atomic(&server_settings, b"{\"Servers\":[]}")
            .await
            .context("failed creating initial server settings file")?;
    }

    Ok(())
}
