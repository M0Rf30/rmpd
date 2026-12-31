// SPDX-FileCopyrightText: 2026 Gianluca Boiano
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Holds a systemd-logind idle inhibitor lock while playing, so the computer
//! does not suspend automatically in the middle of a song. Mirrors MPD's
//! `inhibit_idle`; enabled with `audio.inhibit_idle`.

use async_trait::async_trait;
use mpris_server::zbus::{Connection, OwnedFd, Result as ZbusResult};
use rmpd_core::config::IntegrationConfig;
use rmpd_core::event::Event;
use rmpd_core::state::PlayerState;
use rmpd_plugin::PluginError;
use rmpd_plugin::integration::{Integration, IntegrationContext, IntegrationPlugin};
use tokio::sync::broadcast::error::RecvError;
use tracing::{debug, warn};

/// Registry entry.
pub const PLUGIN: IntegrationPlugin = IntegrationPlugin {
    name: "inhibit_idle",
    settings: &[],
    factory,
};

fn factory(cfg: &IntegrationConfig) -> Result<Box<dyn Integration>, PluginError> {
    Ok(Box::new(InhibitIdle {
        name: cfg.name.clone(),
    }))
}

struct InhibitIdle {
    name: String,
}

#[async_trait]
impl Integration for InhibitIdle {
    fn name(&self) -> &str {
        &self.name
    }

    async fn run(self: Box<Self>, mut ctx: IntegrationContext) -> Result<(), PluginError> {
        // logind releases the lock when this descriptor is closed.
        let mut lock: Option<OwnedFd> = None;
        let mut warned = false;
        // Playback may have been resumed before this integration started.
        let mut change = Some(ctx.player.status().await.state);
        loop {
            match change.take() {
                Some(PlayerState::Play) if lock.is_none() => match inhibit().await {
                    Ok(fd) => {
                        debug!("took the idle inhibitor lock");
                        lock = Some(fd);
                    }
                    // Tried again when the next song starts.
                    Err(e) if !warned => {
                        warn!("cannot take the idle inhibitor lock: {e}");
                        warned = true;
                    }
                    Err(e) => debug!("cannot take the idle inhibitor lock: {e}"),
                },
                Some(PlayerState::Play) | None => {}
                Some(_) => {
                    if lock.take().is_some() {
                        debug!("released the idle inhibitor lock");
                    }
                }
            }
            tokio::select! {
                () = ctx.shutdown.cancelled() => return Ok(()),
                event = ctx.events.recv() => match event {
                    Ok(Event::PlayerStateChanged(new)) => change = Some(new),
                    Ok(_) => {}
                    Err(RecvError::Lagged(_)) => change = Some(ctx.player.status().await.state),
                    Err(RecvError::Closed) => return Ok(()),
                },
            }
        }
    }
}

async fn inhibit() -> ZbusResult<OwnedFd> {
    Connection::system()
        .await?
        .call_method(
            Some("org.freedesktop.login1"),
            "/org/freedesktop/login1",
            Some("org.freedesktop.login1.Manager"),
            "Inhibit",
            &("idle", "rmpd", "Music playback", "block"),
        )
        .await?
        .body()
        .deserialize()
}
