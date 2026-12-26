//! Config model + hot reload.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, anyhow};
use notify::{Event, EventKind, RecursiveMode, Watcher};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::{mapping::SlotId, state::AppHandle};

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub device: DeviceSection,
    pub obs: Option<ObsConfig>,
    pub voicemeeter: Option<VoicemeeterConfig>,
    pub discord: Option<DiscordConfig>,
    #[serde(default)]
    pub pages: Vec<Page>,
    #[serde(skip)]
    pub base_dir: PathBuf,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceSection {
    pub brightness: Option<u8>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ObsConfig {
    pub url: String,
    pub password: Option<String>,
    pub password_env: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct VoicemeeterConfig {
    #[serde(default = "default_vm_flavor")]
    pub flavor: String,
}

fn default_vm_flavor() -> String {
    "potato".to_string()
}

/// Local Discord client RPC (named pipe). Used by `discord_voice` pages.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DiscordConfig {
    pub client_id: String,
    pub client_secret: Option<String>,
    pub client_secret_env: Option<String>,
    /// Must match a redirect URI on the Discord application. Default `https://localhost`.
    pub redirect_uri: Option<String>,
    /// Percent points per encoder tick when changing a selected user's volume (0..=200).
    #[serde(default = "default_discord_volume_step")]
    pub volume_step: i32,
}

fn default_discord_volume_step() -> i32 {
    5
}

impl DiscordConfig {
    pub fn client_secret_value(&self) -> Option<String> {
        self.client_secret.clone().or_else(|| {
            self.client_secret_env
                .as_ref()
                .and_then(|k| std::env::var(k).ok())
        })
    }

    pub fn redirect_uri_value(&self) -> String {
        self.redirect_uri
            .clone()
            .unwrap_or_else(|| "https://localhost".to_string())
    }
}

impl Config {
    /// The page shown at startup, and when the open page is gone from the config.
    pub fn default_page(&self) -> Option<&Page> {
        self.pages.iter().find(|p| p.default).or_else(|| self.pages.first())
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Page {
    pub name: String,
    #[serde(default)]
    pub default: bool,
    /// When true, unconfigured keys on this page are filled with users from the
    /// current Discord voice channel. Press a user to select them; knob 0
    /// changes how loud you hear that user.
    #[serde(default)]
    pub discord_voice: bool,
    /// Keys to fill with users, e.g. `["key_0", "key_1"]`. Without it, every
    /// unconfigured key is used.
    pub discord_users: Option<Vec<String>>,
    /// Knob that changes the selected user's volume (turn) and mutes them
    /// (press); the strip tile above it shows the volume. Default `knob_0`.
    pub discord_volume_knob: Option<String>,
    #[serde(default)]
    pub slots: BTreeMap<String, Slot>,
}

impl Page {
    /// Index of the knob, and of the strip tile above it, for user volume.
    pub fn discord_volume_index(&self) -> u8 {
        match self.discord_volume_knob.as_deref().and_then(SlotId::parse) {
            Some(SlotId::Knob(n)) => n,
            _ => 0,
        }
    }
}

/// Voicemeeter strip/bus to show on a key as a live gain meter (`-60..12` dB bar).
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct VoicemeeterVolumeDisplay {
    pub target: String,
    pub index: u32,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Slot {
    pub image: Option<String>,
    pub image_on: Option<String>,
    /// When true, the key shows a live local-time readout (updated every second)
    /// instead of loading `image` / `image_on` from disk.
    #[serde(default)]
    pub clock: bool,
    /// When true, the slot shows the current page's name and its position among
    /// all `[[pages]]` instead of `image` / `image_on`.
    #[serde(default)]
    pub page_indicator: bool,
    /// On a `discord_voice` page: shows which group of users is on the keys, e.g. `1/3`.
    #[serde(default)]
    pub discord_users_indicator: bool,
    /// Live default playback device level (0–100%) on this key; polled ~10×/s, instant wake on encoder.
    #[serde(default)]
    pub volume_display_system: bool,
    /// Live Voicemeeter `Gain` for this strip/bus; polled ~10×/s, instant wake on encoder (Windows only).
    #[serde(default)]
    pub volume_display_voicemeeter: Option<VoicemeeterVolumeDisplay>,
    pub on_press: Option<ActionSpec>,
    pub on_release: Option<ActionSpec>,
    pub on_rotate: Option<ActionSpec>,
}

/// Deliberately untyped so we can parse a freeform action table with custom args.
pub type ActionSpec = toml::Table;

pub fn load(path: &Path) -> Result<Config> {
    let text = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    let mut cfg: Config = toml::from_str(&text).with_context(|| "parse config TOML")?;
    cfg.base_dir = path
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));
    validate(&cfg)?;
    Ok(cfg)
}

fn validate(cfg: &Config) -> Result<()> {
    if cfg.pages.is_empty() {
        return Err(anyhow!("config has no [[pages]]"));
    }
    let names: Vec<&str> = cfg.pages.iter().map(|p| p.name.as_str()).collect();
    for (i, n) in names.iter().enumerate() {
        if names.iter().skip(i + 1).any(|m| m == n) {
            return Err(anyhow!("duplicate page name: {n}"));
        }
    }
    let defaults = cfg.pages.iter().filter(|p| p.default).count();
    if defaults > 1 {
        return Err(anyhow!("more than one page has default=true"));
    }
    for page in &cfg.pages {
        if !page.discord_voice {
            if let Some((slot, _)) = page.slots.iter().find(|(_, s)| s.discord_users_indicator) {
                return Err(anyhow!("page {}: discord_users_indicator on {slot} needs discord_voice = true", page.name));
            }
        }
        if let Some(knob) = &page.discord_volume_knob {
            if !page.discord_voice {
                return Err(anyhow!("page {}: discord_volume_knob needs discord_voice = true", page.name));
            }
            if !matches!(SlotId::parse(knob), Some(SlotId::Knob(_))) {
                return Err(anyhow!("page {}: discord_volume_knob is {knob:?}, expected knob_0 .. knob_3", page.name));
            }
            if page.slots.get(knob).is_some_and(|s| s.on_rotate.is_some()) {
                return Err(anyhow!("page {}: {knob} is discord_volume_knob and also has its own on_rotate", page.name));
            }
        }
        let Some(keys) = &page.discord_users else { continue };
        if !page.discord_voice {
            return Err(anyhow!("page {}: discord_users needs discord_voice = true", page.name));
        }
        for key in keys {
            if !matches!(SlotId::parse(key), Some(SlotId::Key(_))) {
                return Err(anyhow!("page {}: discord_users has {key:?}, expected key_0 .. key_9", page.name));
            }
            if page.slots.contains_key(key) {
                return Err(anyhow!("page {}: {key} is in discord_users and also has its own slot", page.name));
            }
        }
    }
    let wants_discord = cfg.pages.iter().any(|p| p.discord_voice);
    if wants_discord {
        let Some(d) = cfg.discord.as_ref() else {
            return Err(anyhow!(
                "a page has discord_voice=true but the [discord] section is missing"
            ));
        };
        if d.client_id.trim().is_empty() {
            return Err(anyhow!("[discord].client_id is empty"));
        }
    }
    Ok(())
}

pub fn resolve_asset(cfg: &Config, rel: &str) -> PathBuf {
    let rel = rel.trim();
    let p = Path::new(rel);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        cfg.base_dir.join(p)
    }
}

pub async fn watch(path: PathBuf, handle: AppHandle) {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Event>();
    let mut watcher = match notify::recommended_watcher(move |res: notify::Result<Event>| {
        if let Ok(ev) = res {
            let _ = tx.send(ev);
        }
    }) {
        Ok(w) => w,
        Err(e) => {
            warn!("failed to create file watcher: {e}");
            return;
        }
    };
    if let Err(e) = watcher.watch(&path, RecursiveMode::NonRecursive) {
        warn!("failed to watch config: {e}");
        return;
    }
    // Debounce a little: apply after we've had quiet for 200ms.
    let mut pending = false;
    loop {
        tokio::select! {
            Some(ev) = rx.recv() => {
                if matches!(ev.kind, EventKind::Modify(_) | EventKind::Create(_)) {
                    pending = true;
                }
            }
            _ = tokio::time::sleep(Duration::from_millis(200)), if pending => {
                pending = false;
                match load(&path) {
                    Ok(new_cfg) => {
                        info!("Reloading config");
                        handle.replace_config(Arc::new(new_cfg)).await;
                    }
                    Err(e) => warn!("config reload failed: {e}"),
                }
            }
        }
    }
}
