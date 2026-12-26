//! Discord desktop client integration over local RPC (IPC named pipe / Unix socket).
//!
//! Lists users in the current voice channel and sets per-user listen volume
//! (0..=200) through `SET_USER_VOICE_SETTINGS`. Requires a Discord application
//! whose owner (or tester list) can authorize `rpc` + `rpc.voice.*` scopes.

use std::{
    collections::{HashMap, VecDeque},
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::{Mutex, mpsc, oneshot},
    time::timeout,
};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::{config::DiscordConfig, state::AppHandle};

const OP_HANDSHAKE: u32 = 0;
const OP_FRAME: u32 = 1;
const OP_CLOSE: u32 = 2;
const OP_PING: u32 = 3;
const OP_PONG: u32 = 4;

/// After a local volume change, Discord's own reports of the earlier steps are
/// still arriving; ignore reported volumes for this long.
const VOLUME_ECHO_WINDOW: Duration = Duration::from_secs(1);

const SCOPES: &[&str] = &["identify", "rpc", "rpc.voice.read", "rpc.voice.write"];

/// One person currently in the selected Discord voice channel.
#[derive(Debug, Clone)]
pub struct DiscordMember {
    pub user_id: String,
    pub name: String,
    /// Listen volume 0..=200 (Discord default 100).
    pub volume: i32,
    /// Local mute: you do not hear this user.
    pub mute: bool,
    pub speaking: bool,
    /// `volume` was changed here and has not been sent to Discord yet.
    volume_pending: bool,
    volume_changed_at: Option<Instant>,
}

/// Snapshot painted onto a `discord_voice` page.
#[derive(Debug, Clone)]
pub struct DiscordSnapshot {
    pub status: DiscordStatus,
    pub channel_name: Option<String>,
    pub members: Vec<DiscordMember>,
    /// Only ever set by the user. Kept while that person is away, so they are
    /// selected again when they return; see [`selected_member`].
    pub selected_user_id: Option<String>,
    /// Index of the first visible member when the channel has more users than keys.
    pub page_offset: usize,
}

impl Default for DiscordSnapshot {
    fn default() -> Self {
        Self {
            status: DiscordStatus::Idle,
            channel_name: None,
            members: Vec::new(),
            selected_user_id: None,
            page_offset: 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiscordStatus {
    Idle,
    Connecting,
    NeedAuth,
    Ready,
    NoVoice,
    Error(String),
}

impl DiscordStatus {
    pub fn label(&self) -> &str {
        match self {
            DiscordStatus::Idle => "DISCORD",
            DiscordStatus::Connecting => "WAIT",
            DiscordStatus::NeedAuth => "AUTH",
            DiscordStatus::Ready => "VOICE",
            DiscordStatus::NoVoice => "NO VC",
            DiscordStatus::Error(_) => "ERROR",
        }
    }
}

enum DiscordCmd {
    /// Send the user's pending volume, if an earlier command has not already.
    SyncVolume {
        user_id: String,
        reply: oneshot::Sender<Result<()>>,
    },
    SetMute {
        user_id: String,
        mute: bool,
        reply: oneshot::Sender<Result<bool>>,
    },
}

/// Shared Discord runtime: latest snapshot plus a command channel into the RPC task.
pub struct DiscordHub {
    pub snapshot: Mutex<DiscordSnapshot>,
    cmd_tx: Mutex<Option<mpsc::UnboundedSender<DiscordCmd>>>,
}

impl DiscordHub {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            snapshot: Mutex::new(DiscordSnapshot::default()),
            cmd_tx: Mutex::new(None),
        })
    }

    pub async fn snapshot(&self) -> DiscordSnapshot {
        self.snapshot.lock().await.clone()
    }

    pub async fn select_user(&self, user_id: &str) {
        let mut snap = self.snapshot.lock().await;
        if snap.members.iter().any(|m| m.user_id == user_id) {
            snap.selected_user_id = Some(user_id.to_string());
        }
    }

    pub async fn cycle_page(&self, offset: isize, slots: usize) {
        if slots == 0 {
            return;
        }
        let mut snap = self.snapshot.lock().await;
        let n = snap.members.len();
        if n <= slots {
            snap.page_offset = 0;
            return;
        }
        // Last visible slot is reserved as a pager when the list overflows.
        let page_size = slots.saturating_sub(1).max(1);
        let pages = n.div_ceil(page_size);
        let cur = snap.page_offset / page_size;
        let next = ((cur as isize + offset) % pages as isize + pages as isize) as usize % pages;
        snap.page_offset = next * page_size;
    }

    /// Move the selection by `offset` people, wrapping around, and show the group
    /// that person is in. With nobody selected, start at the first person shown
    /// (or the last person, going backwards).
    pub async fn cycle_user(&self, offset: isize, slots: usize) {
        let mut snap = self.snapshot.lock().await;
        let n = snap.members.len();
        if n == 0 || offset == 0 {
            return;
        }
        let current = snap
            .selected_user_id
            .as_ref()
            .and_then(|id| snap.members.iter().position(|m| &m.user_id == id));
        let next = match current {
            Some(i) => (i as isize + offset).rem_euclid(n as isize) as usize,
            None if offset > 0 => visible_offset(&snap, slots),
            None => n - 1,
        };
        snap.selected_user_id = Some(snap.members[next].user_id.clone());
        let page_size = slots.saturating_sub(1).max(1);
        snap.page_offset = if n > slots { next / page_size * page_size } else { 0 };
    }

    /// Change the selected user's volume in the snapshot and return their id.
    /// Each step builds on the last one at once, without waiting for Discord, so
    /// fast knob turns add up. Follow with [`Self::sync_volume`].
    pub async fn nudge_selected_volume(&self, delta: i32) -> Result<String> {
        let mut snap = self.snapshot.lock().await;
        if !matches!(snap.status, DiscordStatus::Ready) {
            bail!("Discord is not in a voice channel");
        }
        let selected = snap.selected_user_id.clone();
        let member = snap
            .members
            .iter_mut()
            .find(|m| Some(&m.user_id) == selected.as_ref())
            .context("no Discord user selected")?;
        member.volume = (member.volume + delta).clamp(0, 200);
        member.volume_pending = true;
        member.volume_changed_at = Some(Instant::now());
        Ok(member.user_id.clone())
    }

    pub async fn sync_volume(&self, user_id: &str) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        self.send(DiscordCmd::SyncVolume { user_id: user_id.to_string(), reply: tx }).await?;
        rx.await.context("discord volume reply dropped")?
    }

    /// The volume still to be sent for this user; `None` if already sent.
    async fn take_pending_volume(&self, user_id: &str) -> Option<i32> {
        let mut snap = self.snapshot.lock().await;
        let member = snap.members.iter_mut().find(|m| m.user_id == user_id)?;
        std::mem::take(&mut member.volume_pending).then_some(member.volume)
    }

    pub async fn set_mute(&self, user_id: &str, mute: bool) -> Result<bool> {
        let (tx, rx) = oneshot::channel();
        self.send(DiscordCmd::SetMute {
            user_id: user_id.to_string(),
            mute,
            reply: tx,
        })
        .await?;
        rx.await.context("discord mute reply dropped")?
    }

    async fn send(&self, cmd: DiscordCmd) -> Result<()> {
        let guard = self.cmd_tx.lock().await;
        let tx = guard
            .as_ref()
            .ok_or_else(|| anyhow!("Discord RPC is not connected"))?;
        tx.send(cmd)
            .map_err(|_| anyhow!("Discord RPC task is gone"))?;
        Ok(())
    }
}

/// Spawn the reconnecting Discord RPC loop. Safe to call even when `[discord]` is absent;
/// the task idles until a config with credentials appears. Ends, closing its
/// Discord connection, when `closed` is cancelled.
pub fn spawn(hub: Arc<DiscordHub>, handle: AppHandle, closed: CancellationToken) {
    let run = async move {
        loop {
            let cfg = handle.inner_config();
            let Some(discord_cfg) = cfg.discord.clone() else {
                set_status(&hub, &handle, DiscordStatus::Idle).await;
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            };
            if discord_cfg.client_id.trim().is_empty() {
                set_status(
                    &hub,
                    &handle,
                    DiscordStatus::Error("missing client_id".into()),
                )
                .await;
                tokio::time::sleep(Duration::from_secs(5)).await;
                continue;
            }

            set_status(&hub, &handle, DiscordStatus::Connecting).await;
            let result = tokio::select! {
                result = run_session(&hub, &handle, &discord_cfg) => result,
                _ = credentials_changed(&handle, &discord_cfg) => {
                    info!("Discord credentials changed in the config, reconnecting");
                    *hub.cmd_tx.lock().await = None;
                    continue;
                }
            };
            match result {
                Ok(()) => info!("Discord RPC session ended"),
                Err(e) => {
                    warn!("Discord RPC session: {e:#}");
                    set_status(&hub, &handle, DiscordStatus::Error(short_err(&e))).await;
                }
            }
            *hub.cmd_tx.lock().await = None;
            tokio::time::sleep(Duration::from_secs(3)).await;
        }
    };
    tokio::spawn(async move {
        tokio::select! {
            _ = closed.cancelled() => debug!("Discord RPC stopped: device session ended"),
            _ = run => {}
        }
    });
}

/// Resolves once a config reload has changed how we log in to Discord.
async fn credentials_changed(handle: &AppHandle, used: &DiscordConfig) {
    let key = |c: &DiscordConfig| {
        (c.client_id.clone(), c.client_secret_value(), c.redirect_uri_value())
    };
    let used = key(used);
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        if handle.inner_config().discord.as_ref().map(key).as_ref() != Some(&used) {
            return;
        }
    }
}

fn short_err(e: &anyhow::Error) -> String {
    let s = format!("{e:#}");
    if s.len() > 40 {
        s.chars().take(40).collect()
    } else {
        s
    }
}

async fn set_status(hub: &DiscordHub, handle: &AppHandle, status: DiscordStatus) {
    {
        let mut snap = hub.snapshot.lock().await;
        snap.status = status;
        if !matches!(snap.status, DiscordStatus::Ready) {
            snap.members.clear();
            snap.channel_name = None;
        }
    }
    handle.refresh_discord_page().await;
}

async fn run_session(hub: &Arc<DiscordHub>, handle: &AppHandle, cfg: &DiscordConfig) -> Result<()> {
    let mut ipc = IpcClient::connect(&cfg.client_id).await?;
    info!("Connected to Discord RPC");

    authenticate(&mut ipc, cfg, hub, handle).await?;
    set_status(hub, handle, DiscordStatus::Ready).await;

    ipc.subscribe("VOICE_CHANNEL_SELECT", json!({})).await?;

    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
    *hub.cmd_tx.lock().await = Some(cmd_tx);

    let mut self_id = ipc.self_user_id.clone();
    let mut subscribed_channel: Option<String> = None;
    refresh_voice_channel(hub, handle, &mut ipc, &mut self_id, &mut subscribed_channel).await?;

    loop {
        tokio::select! {
            frame = ipc.read_payload() => {
                let payload = frame?;
                handle_rpc_payload(hub, handle, &mut ipc, payload, &mut self_id, &mut subscribed_channel).await?;
            }
            cmd = cmd_rx.recv() => {
                let Some(cmd) = cmd else { break; };
                match cmd {
                    DiscordCmd::SyncVolume { user_id, reply } => {
                        let result = sync_user_volume(&mut ipc, hub, handle, &user_id).await;
                        let failed = result.is_err();
                        let _ = reply.send(result);
                        if failed {
                            // Show the volume Discord really has.
                            refresh_voice_channel(hub, handle, &mut ipc, &mut self_id, &mut subscribed_channel).await?;
                        }
                    }
                    DiscordCmd::SetMute { user_id, mute, reply } => {
                        let result = set_user_mute(&mut ipc, hub, handle, &user_id, mute).await;
                        let _ = reply.send(result);
                    }
                }
            }
        }
    }
    Ok(())
}

async fn authenticate(
    ipc: &mut IpcClient,
    cfg: &DiscordConfig,
    hub: &DiscordHub,
    handle: &AppHandle,
) -> Result<()> {
    if let Some(mut stored) = load_tokens() {
        // The stored token keeps working after the client secret is replaced,
        // so renew it now: that puts the new secret to use, or shows it is wrong.
        let mark = secret_mark(cfg);
        if mark.is_some() && stored.secret_mark != mark {
            if let Some(refresh) = stored.refresh_token.clone() {
                match refresh_access_token(cfg, &refresh).await {
                    Ok(tokens) => {
                        save_tokens(&tokens)?;
                        info!("Discord token renewed with the new client secret");
                        stored = tokens;
                    }
                    Err(e) => warn!("could not renew the Discord token with the new client secret: {e:#}"),
                }
            }
        }
        match ipc
            .request("AUTHENTICATE", json!({ "access_token": stored.access_token }))
            .await
        {
            Ok(data) => {
                ipc.self_user_id = user_id_from_auth(&data);
                info!("Discord RPC authenticated with stored token");
                return Ok(());
            }
            Err(e) => {
                warn!("stored Discord token rejected: {e:#}");
                if let Some(refresh) = stored.refresh_token.as_deref() {
                    if let Ok(tokens) = refresh_access_token(cfg, refresh).await {
                        save_tokens(&tokens)?;
                        let data = ipc
                            .request("AUTHENTICATE", json!({ "access_token": tokens.access_token }))
                            .await
                            .context("AUTHENTICATE after refresh")?;
                        ipc.self_user_id = user_id_from_auth(&data);
                        info!("Discord RPC authenticated after token refresh");
                        return Ok(());
                    }
                }
            }
        }
    }

    set_status(hub, handle, DiscordStatus::NeedAuth).await;
    info!("Discord authorization required — approve the prompt in the Discord client");

    let mut args = json!({
        "client_id": cfg.client_id,
        "scopes": SCOPES,
    });
    if let Some(secret) = cfg.client_secret_value() {
        if let Ok(rpc_token) = fetch_rpc_token(&cfg.client_id, &secret).await {
            args["rpc_token"] = json!(rpc_token);
        }
    }

    let auth = timeout(Duration::from_secs(180), ipc.request("AUTHORIZE", args))
        .await
        .context("Discord AUTHORIZE timed out")??;
    let code = auth
        .get("code")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("AUTHORIZE returned no code"))?
        .to_string();

    let tokens = exchange_code(cfg, &code).await?;
    save_tokens(&tokens)?;
    let data = ipc
        .request("AUTHENTICATE", json!({ "access_token": tokens.access_token }))
        .await
        .context("AUTHENTICATE")?;
    ipc.self_user_id = user_id_from_auth(&data);
    info!("Discord RPC authorized");
    Ok(())
}

fn user_id_from_auth(data: &Value) -> Option<String> {
    data.get("user")
        .and_then(|u| u.get("id"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
}

async fn refresh_voice_channel(
    hub: &DiscordHub,
    handle: &AppHandle,
    ipc: &mut IpcClient,
    self_id: &mut Option<String>,
    subscribed_channel: &mut Option<String>,
) -> Result<()> {
    if self_id.is_none() {
        *self_id = ipc.self_user_id.clone();
    }
    let data = ipc.request("GET_SELECTED_VOICE_CHANNEL", json!({})).await?;
    apply_channel_payload(hub, handle, ipc, &data, self_id.as_deref(), subscribed_channel).await
}

async fn apply_channel_payload(
    hub: &DiscordHub,
    handle: &AppHandle,
    ipc: &mut IpcClient,
    data: &Value,
    self_id: Option<&str>,
    subscribed_channel: &mut Option<String>,
) -> Result<()> {
    if data.is_null() {
        if let Some(old) = subscribed_channel.take() {
            unsubscribe_voice(ipc, &old).await;
        }
        {
            let mut snap = hub.snapshot.lock().await;
            snap.status = DiscordStatus::NoVoice;
            snap.channel_name = None;
            snap.members.clear();
            snap.page_offset = 0;
        }
        handle.refresh_discord_page().await;
        return Ok(());
    }

    let channel_id = data
        .get("id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let channel_name = data
        .get("name")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());

    if subscribed_channel.as_deref() != Some(channel_id.as_str()) && !channel_id.is_empty() {
        if let Some(old) = subscribed_channel.take() {
            unsubscribe_voice(ipc, &old).await;
        }
        subscribe_voice(ipc, &channel_id).await?;
        *subscribed_channel = Some(channel_id);
    }

    let mut members = parse_members(data.get("voice_states"), self_id);
    members.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));

    {
        let mut snap = hub.snapshot.lock().await;
        snap.status = DiscordStatus::Ready;
        snap.channel_name = channel_name;
        snap.members = members;
        if snap.page_offset >= snap.members.len() {
            snap.page_offset = 0;
        }
    }
    handle.refresh_discord_page().await;
    Ok(())
}

fn parse_members(states: Option<&Value>, self_id: Option<&str>) -> Vec<DiscordMember> {
    let Some(Value::Array(arr)) = states else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for vs in arr {
        let Some(user) = vs.get("user") else { continue };
        let Some(user_id) = user.get("id").and_then(|v| v.as_str()) else {
            continue;
        };
        if self_id == Some(user_id) {
            continue;
        }
        let name = vs
            .get("nick")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .or_else(|| user.get("global_name").and_then(|v| v.as_str()))
            .or_else(|| user.get("username").and_then(|v| v.as_str()))
            .unwrap_or("user")
            .to_string();
        let volume = json_i32(vs.get("volume")).unwrap_or(100).clamp(0, 200);
        let mute = vs.get("mute").and_then(|v| v.as_bool()).unwrap_or(false);
        out.push(DiscordMember {
            user_id: user_id.to_string(),
            name,
            volume,
            mute,
            speaking: false,
            volume_pending: false,
            volume_changed_at: None,
        });
    }
    out
}

fn json_i32(v: Option<&Value>) -> Option<i32> {
    let v = v?;
    if let Some(i) = v.as_i64() {
        return Some(i as i32);
    }
    if let Some(f) = v.as_f64() {
        return Some(f.round() as i32);
    }
    None
}

async fn subscribe_voice(ipc: &mut IpcClient, channel_id: &str) -> Result<()> {
    let args = json!({ "channel_id": channel_id });
    for evt in [
        "VOICE_STATE_CREATE",
        "VOICE_STATE_UPDATE",
        "VOICE_STATE_DELETE",
        "SPEAKING_START",
        "SPEAKING_STOP",
    ] {
        ipc.subscribe(evt, args.clone()).await?;
    }
    Ok(())
}

async fn unsubscribe_voice(ipc: &mut IpcClient, channel_id: &str) {
    let args = json!({ "channel_id": channel_id });
    for evt in [
        "VOICE_STATE_CREATE",
        "VOICE_STATE_UPDATE",
        "VOICE_STATE_DELETE",
        "SPEAKING_START",
        "SPEAKING_STOP",
    ] {
        if let Err(e) = ipc.unsubscribe(evt, args.clone()).await {
            debug!("Discord unsubscribe {evt}: {e:#}");
        }
    }
}

async fn handle_rpc_payload(
    hub: &DiscordHub,
    handle: &AppHandle,
    ipc: &mut IpcClient,
    payload: Value,
    self_id: &mut Option<String>,
    subscribed_channel: &mut Option<String>,
) -> Result<()> {
    let evt = payload.get("evt").and_then(|v| v.as_str()).unwrap_or("");
    match evt {
        "VOICE_CHANNEL_SELECT" => {
            refresh_voice_channel(hub, handle, ipc, self_id, subscribed_channel).await?;
        }
        "VOICE_STATE_CREATE" | "VOICE_STATE_UPDATE" | "VOICE_STATE_DELETE" => {
            apply_voice_state_event(hub, handle, evt, payload.get("data"), self_id.as_deref()).await;
        }
        "SPEAKING_START" | "SPEAKING_STOP" => {
            let speaking = evt == "SPEAKING_START";
            if let Some(uid) = payload
                .get("data")
                .and_then(|d| d.get("user_id"))
                .and_then(|v| v.as_str())
            {
                let mut snap = hub.snapshot.lock().await;
                if let Some(m) = snap.members.iter_mut().find(|m| m.user_id == uid) {
                    m.speaking = speaking;
                }
                drop(snap);
                handle.refresh_discord_page().await;
            }
        }
        "ERROR" => {
            let msg = payload
                .get("data")
                .and_then(|d| d.get("message"))
                .and_then(|v| v.as_str())
                .unwrap_or("rpc error");
            warn!("Discord RPC event error: {msg}");
        }
        _ => {}
    }
    Ok(())
}

async fn apply_voice_state_event(
    hub: &DiscordHub,
    handle: &AppHandle,
    evt: &str,
    data: Option<&Value>,
    self_id: Option<&str>,
) {
    let Some(data) = data else { return };
    let Some(user) = data.get("user") else { return };
    let Some(user_id) = user.get("id").and_then(|v| v.as_str()) else {
        return;
    };
    if self_id == Some(user_id) {
        return;
    }

    let mut snap = hub.snapshot.lock().await;
    match evt {
        "VOICE_STATE_DELETE" => {
            snap.members.retain(|m| m.user_id != user_id);
        }
        _ => {
            let parsed = parse_members(Some(&Value::Array(vec![data.clone()])), self_id);
            if let Some(mut member) = parsed.into_iter().next() {
                if let Some(existing) = snap.members.iter_mut().find(|m| m.user_id == user_id) {
                    member.speaking = existing.speaking;
                    if existing.volume_changed_at.is_some_and(|t| t.elapsed() < VOLUME_ECHO_WINDOW) {
                        member.volume = existing.volume;
                        member.volume_pending = existing.volume_pending;
                        member.volume_changed_at = existing.volume_changed_at;
                    }
                    *existing = member;
                } else {
                    snap.members.push(member);
                    snap.members
                        .sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
                }
            }
        }
    }
    snap.status = DiscordStatus::Ready;
    drop(snap);
    handle.refresh_discord_page().await;
}

async fn sync_user_volume(
    ipc: &mut IpcClient,
    hub: &DiscordHub,
    handle: &AppHandle,
    user_id: &str,
) -> Result<()> {
    let Some(volume) = hub.take_pending_volume(user_id).await else {
        return Ok(());
    };
    let data = ipc
        .request(
            "SET_USER_VOICE_SETTINGS",
            json!({ "user_id": user_id, "volume": volume }),
        )
        .await?;
    let applied = json_i32(data.get("volume")).unwrap_or(volume).clamp(0, 200);
    if applied != volume {
        let mut snap = hub.snapshot.lock().await;
        if let Some(m) = snap.members.iter_mut().find(|m| m.user_id == user_id) {
            // A newer step is already on its way; do not undo it.
            if !m.volume_pending {
                m.volume = applied;
            }
        }
        drop(snap);
        handle.refresh_discord_page().await;
    }
    Ok(())
}

async fn set_user_mute(
    ipc: &mut IpcClient,
    hub: &DiscordHub,
    handle: &AppHandle,
    user_id: &str,
    mute: bool,
) -> Result<bool> {
    let data = ipc
        .request(
            "SET_USER_VOICE_SETTINGS",
            json!({ "user_id": user_id, "mute": mute }),
        )
        .await?;
    let applied = data.get("mute").and_then(|v| v.as_bool()).unwrap_or(mute);
    {
        let mut snap = hub.snapshot.lock().await;
        if let Some(m) = snap.members.iter_mut().find(|m| m.user_id == user_id) {
            m.mute = applied;
        }
    }
    handle.refresh_discord_page().await;
    Ok(applied)
}

// --- OAuth token storage / HTTP ------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredTokens {
    access_token: String,
    refresh_token: Option<String>,
    /// [`secret_mark`] of the client secret these tokens were issued with.
    #[serde(default)]
    secret_mark: Option<u64>,
}

/// Hash of the configured client secret, to notice when it was replaced.
fn secret_mark(cfg: &DiscordConfig) -> Option<u64> {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    cfg.client_secret_value()?.hash(&mut hasher);
    Some(hasher.finish())
}

fn token_path() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".n4ctl")
        .join("discord_auth.json")
}

fn load_tokens() -> Option<StoredTokens> {
    let text = std::fs::read_to_string(token_path()).ok()?;
    serde_json::from_str(&text).ok()
}

fn save_tokens(tokens: &StoredTokens) -> Result<()> {
    let path = token_path();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).ok();
    }
    let text = serde_json::to_string_pretty(tokens)?;
    std::fs::write(&path, text).with_context(|| format!("write {}", path.display()))?;
    Ok(())
}

async fn fetch_rpc_token(client_id: &str, client_secret: &str) -> Result<String> {
    let client = reqwest::Client::new();
    let resp = client
        .post("https://discord.com/api/oauth2/token/rpc")
        .form(&[("client_id", client_id), ("client_secret", client_secret)])
        .send()
        .await
        .context("POST oauth2/token/rpc")?;
    if !resp.status().is_success() {
        bail!("oauth2/token/rpc HTTP {}", resp.status());
    }
    let body: Value = resp.json().await.context("parse rpc token json")?;
    body.get("rpc_token")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .ok_or_else(|| anyhow!("rpc_token missing"))
}

async fn exchange_code(cfg: &DiscordConfig, code: &str) -> Result<StoredTokens> {
    let secret = cfg
        .client_secret_value()
        .ok_or_else(|| anyhow!("[discord] client_secret or client_secret_env is required to authorize"))?;
    let redirect = cfg.redirect_uri_value();
    let client = reqwest::Client::new();
    let resp = client
        .post("https://discord.com/api/oauth2/token")
        .form(&[
            ("client_id", cfg.client_id.as_str()),
            ("client_secret", secret.as_str()),
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", redirect.as_str()),
        ])
        .send()
        .await
        .context("POST oauth2/token")?;
    let tokens = token_response(resp).await?;
    Ok(StoredTokens { secret_mark: secret_mark(cfg), ..tokens })
}

async fn refresh_access_token(cfg: &DiscordConfig, refresh_token: &str) -> Result<StoredTokens> {
    let secret = cfg
        .client_secret_value()
        .ok_or_else(|| anyhow!("[discord] client_secret required to refresh token"))?;
    let client = reqwest::Client::new();
    let resp = client
        .post("https://discord.com/api/oauth2/token")
        .form(&[
            ("client_id", cfg.client_id.as_str()),
            ("client_secret", secret.as_str()),
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
        ])
        .send()
        .await
        .context("POST oauth2/token refresh")?;
    let tokens = token_response(resp).await?;
    Ok(StoredTokens { secret_mark: secret_mark(cfg), ..tokens })
}

async fn token_response(resp: reqwest::Response) -> Result<StoredTokens> {
    let status = resp.status();
    let body: Value = resp.json().await.context("parse oauth token json")?;
    if !status.is_success() {
        let msg = body
            .get("error_description")
            .or_else(|| body.get("error"))
            .and_then(|v| v.as_str())
            .unwrap_or("oauth error");
        bail!("Discord OAuth HTTP {status}: {msg}");
    }
    let access_token = body
        .get("access_token")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("oauth response missing access_token"))?
        .to_string();
    let refresh_token = body
        .get("refresh_token")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    Ok(StoredTokens {
        access_token,
        refresh_token,
        secret_mark: None,
    })
}

// --- IPC -----------------------------------------------------------------------

struct IpcClient {
    stream: IpcStream,
    nonce: u64,
    self_user_id: Option<String>,
    pending_events: VecDeque<Value>,
    /// Bytes received but not parsed yet.
    read_buf: Vec<u8>,
}

enum IpcStream {
    #[cfg(windows)]
    Pipe(tokio::net::windows::named_pipe::NamedPipeClient),
    #[cfg(unix)]
    Unix(tokio::net::UnixStream),
}

impl IpcClient {
    async fn connect(client_id: &str) -> Result<Self> {
        let stream = open_ipc_stream().await?;
        let mut client = Self {
            stream,
            nonce: 1,
            self_user_id: None,
            pending_events: VecDeque::new(),
            read_buf: Vec::new(),
        };
        client
            .write_packet(OP_HANDSHAKE, &json!({ "v": 1, "client_id": client_id }))
            .await?;
        let ready = timeout(Duration::from_secs(5), client.read_payload())
            .await
            .context("Discord READY timed out")??;
        if ready.get("evt").and_then(|v| v.as_str()) != Some("READY") {
            bail!("expected READY from Discord, got {ready}");
        }
        Ok(client)
    }

    async fn request(&mut self, cmd: &str, args: Value) -> Result<Value> {
        let nonce = self.next_nonce();
        self.write_packet(
            OP_FRAME,
            &json!({
                "cmd": cmd,
                "args": args,
                "nonce": nonce,
            }),
        )
        .await?;
        self.wait_nonce(&nonce).await
    }

    async fn subscribe(&mut self, evt: &str, args: Value) -> Result<()> {
        let nonce = self.next_nonce();
        self.write_packet(
            OP_FRAME,
            &json!({
                "cmd": "SUBSCRIBE",
                "evt": evt,
                "args": args,
                "nonce": nonce,
            }),
        )
        .await?;
        self.wait_nonce(&nonce).await?;
        Ok(())
    }

    async fn unsubscribe(&mut self, evt: &str, args: Value) -> Result<()> {
        let nonce = self.next_nonce();
        self.write_packet(
            OP_FRAME,
            &json!({
                "cmd": "UNSUBSCRIBE",
                "evt": evt,
                "args": args,
                "nonce": nonce,
            }),
        )
        .await?;
        self.wait_nonce(&nonce).await?;
        Ok(())
    }

    fn next_nonce(&mut self) -> String {
        let n = self.nonce;
        self.nonce = self.nonce.wrapping_add(1);
        n.to_string()
    }

    async fn wait_nonce(&mut self, nonce: &str) -> Result<Value> {
        loop {
            // Read the socket directly so queued events are not re-consumed here.
            let payload = self.read_frame_from_socket().await?;
            if payload.get("nonce").and_then(|v| v.as_str()) == Some(nonce) {
                if payload.get("evt").and_then(|v| v.as_str()) == Some("ERROR") {
                    let msg = payload
                        .get("data")
                        .and_then(|d| d.get("message"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("rpc error");
                    let code = payload
                        .get("data")
                        .and_then(|d| d.get("code"))
                        .and_then(|v| v.as_i64())
                        .unwrap_or(0);
                    bail!("Discord RPC {code}: {msg}");
                }
                return Ok(payload.get("data").cloned().unwrap_or(Value::Null));
            }
            self.pending_events.push_back(payload);
        }
    }

    async fn read_payload(&mut self) -> Result<Value> {
        if let Some(ev) = self.pending_events.pop_front() {
            return Ok(ev);
        }
        self.read_frame_from_socket().await
    }

    async fn read_frame_from_socket(&mut self) -> Result<Value> {
        loop {
            let (op, payload) = self.read_packet().await?;
            match op {
                OP_FRAME => return Ok(payload),
                OP_PING => {
                    self.write_raw(OP_PONG, &payload).await?;
                }
                OP_CLOSE => {
                    let msg = payload
                        .get("message")
                        .and_then(|v| v.as_str())
                        .unwrap_or("closed");
                    bail!("Discord RPC closed: {msg}");
                }
                other => debug!("Discord IPC opcode {other}"),
            }
        }
    }

    async fn write_packet(&mut self, op: u32, payload: &Value) -> Result<()> {
        self.write_raw(op, payload).await
    }

    async fn write_raw(&mut self, op: u32, payload: &Value) -> Result<()> {
        let body = serde_json::to_vec(payload)?;
        let mut header = [0u8; 8];
        header[0..4].copy_from_slice(&op.to_le_bytes());
        header[4..8].copy_from_slice(&(body.len() as u32).to_le_bytes());
        self.stream.write_all(&header).await?;
        self.stream.write_all(&body).await?;
        self.stream.flush().await?;
        Ok(())
    }

    /// Cancel-safe: the session loop drops this future whenever a command
    /// arrives, so a partly received packet has to stay in `read_buf`.
    async fn read_packet(&mut self) -> Result<(u32, Value)> {
        loop {
            if let Some(header) = self.read_buf.first_chunk::<8>() {
                let op = u32::from_le_bytes(header[0..4].try_into().unwrap());
                let len = u32::from_le_bytes(header[4..8].try_into().unwrap()) as usize;
                if len > 1_000_000 {
                    bail!("Discord IPC frame too large ({len})");
                }
                if let Some(body) = self.read_buf.get(8..8 + len) {
                    let payload = serde_json::from_slice(body).unwrap_or(Value::Null);
                    self.read_buf.drain(..8 + len);
                    return Ok((op, payload));
                }
            }
            self.read_buf.reserve(4096);
            if self.stream.read_buf(&mut self.read_buf).await? == 0 {
                bail!("Discord closed the connection");
            }
        }
    }
}

impl AsyncRead for IpcStream {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match &mut *self {
            #[cfg(windows)]
            IpcStream::Pipe(s) => std::pin::Pin::new(s).poll_read(cx, buf),
            #[cfg(unix)]
            IpcStream::Unix(s) => std::pin::Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for IpcStream {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        match &mut *self {
            #[cfg(windows)]
            IpcStream::Pipe(s) => std::pin::Pin::new(s).poll_write(cx, buf),
            #[cfg(unix)]
            IpcStream::Unix(s) => std::pin::Pin::new(s).poll_write(cx, buf),
        }
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match &mut *self {
            #[cfg(windows)]
            IpcStream::Pipe(s) => std::pin::Pin::new(s).poll_flush(cx),
            #[cfg(unix)]
            IpcStream::Unix(s) => std::pin::Pin::new(s).poll_flush(cx),
        }
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match &mut *self {
            #[cfg(windows)]
            IpcStream::Pipe(s) => std::pin::Pin::new(s).poll_shutdown(cx),
            #[cfg(unix)]
            IpcStream::Unix(s) => std::pin::Pin::new(s).poll_shutdown(cx),
        }
    }
}

async fn open_ipc_stream() -> Result<IpcStream> {
    #[cfg(windows)]
    {
        for i in 0..10 {
            for path in [
                format!(r"\\.\pipe\discord-ipc-{i}"),
                format!(r"\\?\pipe\discord-ipc-{i}"),
            ] {
                match tokio::net::windows::named_pipe::ClientOptions::new().open(&path) {
                    Ok(client) => return Ok(IpcStream::Pipe(client)),
                    Err(_) => continue,
                }
            }
        }
        bail!("Discord IPC pipe not found (is the Discord desktop app running?)");
    }
    #[cfg(unix)]
    {
        let mut dirs = Vec::new();
        for key in ["XDG_RUNTIME_DIR", "TMPDIR", "TMP", "TEMP"] {
            if let Ok(v) = std::env::var(key) {
                dirs.push(PathBuf::from(v));
            }
        }
        dirs.push(PathBuf::from("/tmp"));
        for dir in dirs {
            for i in 0..10 {
                let path = dir.join(format!("discord-ipc-{i}"));
                if let Ok(stream) = tokio::net::UnixStream::connect(&path).await {
                    return Ok(IpcStream::Unix(stream));
                }
            }
        }
        bail!("Discord IPC socket not found (is the Discord desktop app running?)");
    }
    #[cfg(not(any(windows, unix)))]
    {
        bail!("Discord IPC is not supported on this platform");
    }
}

/// The keys of a discord page that show users, in the order they fill up.
pub fn user_keys(page: &crate::config::Page) -> Vec<crate::mapping::SlotId> {
    use crate::mapping::SlotId;
    match &page.discord_users {
        Some(keys) => keys.iter().filter_map(|k| SlotId::parse(k)).collect(),
        None => (0..crate::inputs::DISPLAYED_KEYS)
            .map(SlotId::Key)
            .filter(|id| !page.slots.contains_key(&id.to_config_key()))
            .collect(),
    }
}

/// Index of the first member shown on `slots` user keys. People leaving can make
/// the stored offset point past the end, or make groups unnecessary.
fn visible_offset(snap: &DiscordSnapshot, slots: usize) -> usize {
    let n = snap.members.len();
    if n > slots && snap.page_offset < n { snap.page_offset } else { 0 }
}

/// Map the user keys of a discord page to members / pager.
pub fn key_assignments(
    page: &crate::config::Page,
    snap: &DiscordSnapshot,
) -> HashMap<crate::mapping::SlotId, DiscordKeyRole> {
    let keys = user_keys(page);
    let mut out = HashMap::new();
    if keys.is_empty() {
        return out;
    }

    let overflow = snap.members.len() > keys.len();
    let member_slots = if overflow {
        keys.len().saturating_sub(1)
    } else {
        keys.len()
    };

    let offset = visible_offset(snap, keys.len());
    for (i, slot) in keys.iter().take(member_slots).enumerate() {
        let idx = offset + i;
        if let Some(member) = snap.members.get(idx) {
            out.insert(*slot, DiscordKeyRole::Member(member.clone()));
        } else {
            out.insert(*slot, DiscordKeyRole::Empty);
        }
    }
    if overflow {
        if let Some(pager) = keys.get(member_slots) {
            let page_size = member_slots.max(1);
            let page = offset / page_size + 1;
            let pages = snap.members.len().div_ceil(page_size);
            out.insert(*pager, DiscordKeyRole::Pager { page, pages });
        }
    } else {
        for slot in keys.iter().skip(member_slots) {
            out.insert(*slot, DiscordKeyRole::Empty);
        }
    }
    out
}

/// Which group of users the keys show, as (number from 1, count). `None` with nobody there.
pub fn users_group(
    roles: &HashMap<crate::mapping::SlotId, DiscordKeyRole>,
    snap: &DiscordSnapshot,
) -> Option<(usize, usize)> {
    if snap.members.is_empty() {
        return None;
    }
    let pager = roles.values().find_map(|r| match r {
        DiscordKeyRole::Pager { page, pages } => Some((*page, *pages)),
        _ => None,
    });
    Some(pager.unwrap_or((1, 1)))
}

#[derive(Debug, Clone)]
pub enum DiscordKeyRole {
    Member(DiscordMember),
    Pager { page: usize, pages: usize },
    Empty,
}

pub fn selected_member(snap: &DiscordSnapshot) -> Option<&DiscordMember> {
    let id = snap.selected_user_id.as_deref()?;
    snap.members.iter().find(|m| m.user_id == id)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn voice_state(id: &str, volume: i32) -> Value {
        json!({ "user": { "id": id, "username": id }, "volume": volume })
    }

    #[tokio::test]
    async fn fast_volume_steps_add_up_and_send_once() {
        let hub = DiscordHub::new();
        {
            let mut snap = hub.snapshot.lock().await;
            snap.status = DiscordStatus::Ready;
            snap.members = parse_members(Some(&json!([voice_state("a", 100)])), None);
        }
        assert!(hub.nudge_selected_volume(5).await.is_err(), "nobody selected yet");
        hub.select_user("a").await;
        for _ in 0..4 {
            assert_eq!(hub.nudge_selected_volume(5).await.unwrap(), "a");
        }
        assert_eq!(hub.take_pending_volume("a").await, Some(120));
        assert_eq!(hub.take_pending_volume("a").await, None);
        hub.nudge_selected_volume(500).await.unwrap();
        assert_eq!(hub.take_pending_volume("a").await, Some(200));
    }

    #[tokio::test]
    async fn cycling_users_scrolls_to_the_selected_one() {
        let hub = DiscordHub::new();
        let states: Vec<Value> = ["a", "b", "c", "d", "e"].iter().map(|id| voice_state(id, 100)).collect();
        hub.cycle_user(1, 3).await; // nobody there: no-op
        hub.snapshot.lock().await.members = parse_members(Some(&Value::Array(states)), None);
        // Three keys: two people and the pager, so the groups are ab, cd, e.
        for (step, id, offset) in
            [(1, "a", 0), (1, "b", 0), (1, "c", 2), (2, "e", 4), (1, "a", 0), (-1, "e", 4), (-1, "d", 2)]
        {
            hub.cycle_user(step, 3).await;
            let snap = hub.snapshot().await;
            assert_eq!((snap.selected_user_id.as_deref(), snap.page_offset), (Some(id), offset));
        }
        // Enough keys again after people left: everyone is shown from the start.
        let mut snap = hub.snapshot().await;
        snap.members.truncate(3);
        assert_eq!(visible_offset(&snap, 3), 0);
    }

    #[test]
    fn users_fill_only_the_marked_keys() {
        use crate::mapping::SlotId::Key;
        let page: crate::config::Page = toml::from_str(
            r#"name = "d"
            discord_voice = true
            discord_users = ["key_0", "key_1", "key_2"]"#,
        )
        .unwrap();
        let ids = ["a", "b", "c", "d"];
        let states: Vec<Value> = ids.iter().map(|id| voice_state(id, 100)).collect();
        let mut snap = DiscordSnapshot {
            members: parse_members(Some(&Value::Array(states)), None),
            ..Default::default()
        };
        let roles = key_assignments(&page, &snap);
        assert_eq!(roles.len(), 3);
        assert!(matches!(&roles[&Key(1)], DiscordKeyRole::Member(m) if m.user_id == "b"));
        assert!(matches!(roles[&Key(2)], DiscordKeyRole::Pager { page: 1, pages: 2 }));
        assert_eq!(users_group(&roles, &snap), Some((1, 2)));

        snap.members.pop();
        let roles = key_assignments(&page, &snap);
        assert!(matches!(&roles[&Key(2)], DiscordKeyRole::Member(m) if m.user_id == "c"));
        assert_eq!(users_group(&roles, &snap), Some((1, 1)));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn interrupted_read_keeps_partial_packet() {
        use tokio::net::windows::named_pipe::{ClientOptions, ServerOptions};
        let name = format!(r"\\.\pipe\n4ctl-test-{}", std::process::id());
        let mut server = ServerOptions::new().create(&name).unwrap();
        let mut ipc = IpcClient {
            stream: IpcStream::Pipe(ClientOptions::new().open(&name).unwrap()),
            nonce: 1,
            self_user_id: None,
            pending_events: VecDeque::new(),
            read_buf: Vec::new(),
        };
        server.connect().await.unwrap();

        let body = br#"{"evt":"X"}"#;
        let mut packet = OP_FRAME.to_le_bytes().to_vec();
        packet.extend((body.len() as u32).to_le_bytes());
        packet.extend(body);
        let twice = [packet.clone(), packet].concat();

        // Stop in the middle of the first packet and drop the read there.
        server.write_all(&twice[..11]).await.unwrap();
        assert!(timeout(Duration::from_millis(100), ipc.read_payload()).await.is_err());
        server.write_all(&twice[11..]).await.unwrap();
        for _ in 0..2 {
            assert_eq!(ipc.read_payload().await.unwrap()["evt"], "X");
        }
    }
}
