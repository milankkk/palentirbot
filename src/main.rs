#![deny(nonstandard_style, rust_2018_idioms)]
#![warn(unused)]
#[macro_use]
extern crate eyre;

#[macro_use]
extern crate tracing;

mod commands;
mod core;
mod custom_client;
mod database;
mod pagination;
mod util;

use std::sync::Arc;

use eyre::{Context as _, Result};
use tokio::{runtime::Builder as RuntimeBuilder, signal};
use twilight_gateway::CloseFrame;

use crate::core::{
    BotConfig, Context, ReplayQueue,
    commands::slash::{Command, Commands},
    event_loop, logging,
};

fn main() {
    // twilight 0.18 no longer enables a rustls crypto provider itself; install `ring` explicitly.
    let _ = rustls::crypto::ring::default_provider().install_default();

    let dotenv_res = dotenvy::dotenv();
    let _log_worker_guard = logging::init();

    if let Err(err) = dotenv_res
        && !matches!(err, dotenvy::Error::Io(ref io_err) if io_err.kind() == std::io::ErrorKind::NotFound)
    {
        warn!("Failed to parse .env file: {err:?}");
    }

    let runtime = RuntimeBuilder::new_multi_thread()
        .enable_all()
        .thread_stack_size(4 * 1024 * 1024)
        .build()
        .expect("Could not build runtime");

    if let Err(err) = runtime.block_on(async_main()) {
        error!("critical error in main: {err:?}");
        drop(_log_worker_guard);
        std::process::exit(1);
    }
}

async fn async_main() -> Result<()> {
    BotConfig::init().context("failed to initialize config")?;

    let (ctx, shards) = tokio::time::timeout(std::time::Duration::from_secs(90), Context::new())
        .await
        .context("timed out initializing Discord/DB/osu! clients after 90s")?
        .context("failed to create ctx")?;

    let ctx = Arc::new(ctx);

    let ai_enabled = ctx.ai_enabled();
    let slash_commands: Vec<_> = Commands::get()
        .collect(Command::create)
        .into_iter()
        .filter(|cmd| ai_enabled || !matches!(cmd.name.as_str(), "ask" | "aicontext" | "aiclear"))
        .map(|mut cmd| {
            if !ai_enabled {
                if cmd.name == "setup" {
                    cmd.options
                        .retain(|opt| !matches!(opt.name.as_str(), "aichannel" | "prevent"));
                } else if cmd.name == "owner" {
                    cmd.options.retain(|opt| opt.name != "ai");
                }
            }
            cmd
        })
        .collect();
    info!("Setting {} slash commands...", slash_commands.len());

    let set_cmds_fut = async {
        if cfg!(debug_assertions) {
            ctx.interaction()
                .set_guild_commands(BotConfig::get().dev_guild, &slash_commands)
                .await
                .context("failed to set guild commands")
        } else {
            ctx.interaction()
                .set_global_commands(&slash_commands)
                .await
                .context("failed to set global commands")
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(45), set_cmds_fut)
        .await
        .context("timed out registering slash commands after 45s")??;

    let http_shutdown = Arc::new(tokio::sync::Notify::new());
    crate::core::http_server::start(Arc::clone(&ctx), Arc::clone(&http_shutdown))
        .await
        .context("failed to start HTTP API server")?;

    ReplayQueue::process(Arc::clone(&ctx));

    let shutting_down = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let shard_handles = event_loop(Arc::clone(&ctx), shards, Arc::clone(&shutting_down));
    let mut remaining_shards = shard_handles;

    let unexpected_exit = if remaining_shards.is_empty() {
        wait_for_shutdown_signal().await.ok();
        false
    } else {
        let mut any_shard = futures::future::select_all(remaining_shards);
        tokio::select! {
            (_res, idx, rest) = &mut any_shard => {
                error!(shard_index = idx, "Discord shard event loop ended unexpectedly");
                remaining_shards = rest;
                true
            }
            res = wait_for_shutdown_signal() => {
                match res {
                    Ok(sig_name) => info!("Received {sig_name}"),
                    Err(err) => error!("error while awaiting shutdown signal: {err:?}"),
                }
                remaining_shards = any_shard.into_inner();
                false
            }
        }
    };

    http_shutdown.notify_waiters();

    if unexpected_exit {
        // Allow any in-flight GPU render to finish (up to 3 minutes) before exiting for restart.
        let _ =
            tokio::time::timeout(std::time::Duration::from_secs(180), ctx.gpu_lock().lock()).await;
    } else if ctx.replay_queue.cancel_front_on_shutdown().await {
        info!("Cancelling active render for clean shutdown...");
        let _ =
            tokio::time::timeout(std::time::Duration::from_secs(5), ctx.gpu_lock().lock()).await;
    }

    info!("Shutting down shards");
    shutting_down.store(true, std::sync::atomic::Ordering::Release);
    for sender in &ctx.shard_senders {
        let _ = sender.close(CloseFrame::NORMAL);
    }
    if !remaining_shards.is_empty() {
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            futures::future::join_all(remaining_shards),
        )
        .await;
    }

    if unexpected_exit {
        eyre::bail!("Discord shard event loop terminated unexpectedly");
    }

    Ok(())
}

async fn wait_for_shutdown_signal() -> Result<&'static str> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigterm =
            signal(SignalKind::terminate()).context("failed to register SIGTERM handler")?;

        tokio::select! {
            res = signal::ctrl_c() => {
                res.context("error while awaiting ctrl+c")?;
                Ok("SIGINT")
            }
            _ = sigterm.recv() => Ok("SIGTERM"),
        }
    }

    #[cfg(not(unix))]
    {
        signal::ctrl_c()
            .await
            .context("error while awaiting ctrl+c")?;
        Ok("SIGINT")
    }
}
