use std::time::Duration;

use eyre::Result;
use sqlx::{PgPool, postgres::PgPoolOptions};

pub use self::impls::{BlacklistHit, DISCORD_LINK_TTL_SECS, WEB_SESSION_TTL_SECS};

mod impls;

pub struct Database {
    pool: PgPool,
}

impl Database {
    #[cold]
    pub fn new(uri: &str) -> Result<Self> {
        let pool = PgPoolOptions::new()
            .max_connections(10)
            .acquire_timeout(Duration::from_secs(5))
            .idle_timeout(Duration::from_secs(300))
            .max_lifetime(Duration::from_secs(1800))
            .connect_lazy(uri)?;

        Ok(Self { pool })
    }

    /// Ensure required PostgreSQL tables exist idempotently with bounded startup retries.
    pub async fn run_migrations(&self) -> Result<()> {
        let base_sql = include_str!("../../migrations/20221130212623_base_schemas.up.sql");
        const EXTRA_SQL: &str = "
            DELETE FROM osu_links a
            USING osu_links b
            WHERE a.osu_user_id = b.osu_user_id
              AND a.ctid < b.ctid;

            CREATE UNIQUE INDEX IF NOT EXISTS idx_osu_links_osu_user_id ON osu_links (osu_user_id);
            ALTER TABLE web_user_profiles ADD COLUMN IF NOT EXISTS theme TEXT NOT NULL DEFAULT '';
            CREATE INDEX IF NOT EXISTS idx_discord_link_tokens_discord_id ON discord_link_tokens (discord_id);
        ";

        const MAX_ATTEMPTS: u8 = 5;
        let mut last_err = None;
        for attempt in 1..=MAX_ATTEMPTS {
            let res = async {
                sqlx::raw_sql(base_sql).execute(&self.pool).await?;
                sqlx::raw_sql(EXTRA_SQL).execute(&self.pool).await?;
                Ok::<(), sqlx::Error>(())
            }
            .await;

            match res {
                Ok(()) => return Ok(()),
                Err(err) => {
                    warn!(
                        attempt,
                        MAX_ATTEMPTS,
                        ?err,
                        "database migration attempt failed"
                    );
                    last_err = Some(err);
                    if attempt < MAX_ATTEMPTS {
                        tokio::time::sleep(Duration::from_secs(2)).await;
                    }
                }
            }
        }

        Err(eyre::Report::from(last_err.expect("at least one attempt"))
            .wrap_err("failed to run database migrations after retries"))
    }
}
