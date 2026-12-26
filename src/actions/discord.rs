//! Discord voice-channel actions: select a user, change listen volume, local-mute.

use anyhow::{Context, Result};

use crate::{
    actions::{ActionContext, i32_field, str_field},
    config::ActionSpec,
    discord,
};

pub async fn select(ctx: &ActionContext, spec: &ActionSpec) -> Result<()> {
    let user_id = str_field(spec, "user_id")?;
    let hub = ctx.discord()?;
    let snap = hub.snapshot().await;
    let already = snap.selected_user_id.as_deref() == Some(user_id);
    hub.select_user(user_id).await;
    if already {
        // Second press on the selected user toggles local mute.
        let muted = snap
            .members
            .iter()
            .find(|m| m.user_id == user_id)
            .map(|m| m.mute)
            .unwrap_or(false);
        hub.set_mute(user_id, !muted).await?;
    }
    ctx.handle().refresh_discord_page().await;
    Ok(())
}

pub async fn user_volume(ctx: &ActionContext, spec: &ActionSpec, rotation: Option<i32>) -> Result<()> {
    let hub = ctx.discord()?;
    let cfg_step = ctx
        .state
        .config
        .load_full()
        .discord
        .as_ref()
        .map(|d| d.volume_step)
        .unwrap_or(5);
    let step = i32_field(spec, "step", cfg_step);
    let ticks = rotation.unwrap_or(1);
    let user_id = hub.nudge_selected_volume(step * ticks).await?;
    let handle = ctx.handle();
    let (sent, ()) = tokio::join!(hub.sync_volume(&user_id), handle.refresh_discord_page());
    sent
}

pub async fn user_mute(ctx: &ActionContext, _spec: &ActionSpec) -> Result<()> {
    let hub = ctx.discord()?;
    let snap = hub.snapshot().await;
    let member = discord::selected_member(&snap)
        .cloned()
        .context("no Discord user selected")?;
    hub.set_mute(&member.user_id, !member.mute).await?;
    Ok(())
}

pub async fn users_page(ctx: &ActionContext, spec: &ActionSpec, rotation: Option<i32>) -> Result<()> {
    let hub = ctx.discord()?;
    let offset = if let Some(r) = rotation {
        r.signum() as isize
    } else {
        i32_field(spec, "offset", 1) as isize
    };
    hub.cycle_page(offset, user_key_count(ctx).await).await;
    ctx.handle().refresh_discord_page().await;
    Ok(())
}

pub async fn cycle_user(ctx: &ActionContext, spec: &ActionSpec, rotation: Option<i32>) -> Result<()> {
    let hub = ctx.discord()?;
    let offset = rotation.unwrap_or_else(|| i32_field(spec, "offset", 1)) as isize;
    hub.cycle_user(offset, user_key_count(ctx).await).await;
    ctx.handle().refresh_discord_page().await;
    Ok(())
}

/// How many keys of the open page show users.
async fn user_key_count(ctx: &ActionContext) -> usize {
    let cfg = ctx.state.config.load_full();
    let page_name = ctx.state.current_page.lock().await.clone();
    cfg.pages
        .iter()
        .find(|p| p.name == page_name)
        .map(|page| discord::user_keys(page).len())
        .unwrap_or(0)
}
