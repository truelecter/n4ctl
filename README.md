# n4ctl

**Disclaimer**: this code is mainly AI written, but gets work done.

Standalone Rust controller for the **Mirabox N4** and related N4-family devices (Ajazz AKP05, Mirabox N4E / N4 Pro, etc.). No StreamDock, no CEF UI, no Node/C# plugins. One main binary plus a small Windows launcher, one TOML config.

## Integrations

- **OBS**: WebSocket v5 (`obws` 0.14). Put the password in `OBS_PASSWORD` (`password_env = "OBS_PASSWORD"`) or inline with `password = "..."`.
- **Voicemeeter** (Windows): loads `VoicemeeterRemote64.dll` via `libloading`; path is auto-detected but can be overridden with `dll_path`.
- **System volume** (Windows): default render endpoint via CoreAudio.
- **Discord mute**: driven by Discord's own "push-to-mute" keybind — configure the same combo in both the Discord client and `n4ctl`'s `hotkey` action.
- **Discord voice users**: local Discord RPC. A `discord_voice` page fills itself with people in your current voice channel; press a user to select them, then turn knob 0 to change how loud you hear them.

## Device layout

Device surface for the base N4 (top to bottom):

1. Row 1 (upper) — 5 keys with 112x112 displays (`key_0 .. key_4`)
2. Row 2 (lower) — 5 keys with 112x112 displays (`key_5 .. key_9`)
3. Sensor strip — 4 zones with backlit LED tiles (`strip_0 .. strip_3`)
4. 4 rotary encoders with press and rotate (`knob_0 .. knob_3`)

The N4's firmware uses a non-linear image-index layout (strip at 0..3, a gap at 4, row 2 at 5..9, row 1 at 10..14); `n4ctl` handles this translation for you.

## Quick start

```powershell
# 1. Plug in your N4 and confirm it's detected.
cargo run --release -- list

# 2. (optional) Verify the physical layout of each control. Pressed keys flash
#    green, released keys flash blue. Each event is also logged as key_N /
#    strip_N / knob_N so you know what to write in the TOML.
cargo run --release -- map

# 3. Copy the example config and run.
Copy-Item .\config.example.toml .\config.toml
cargo run --release -- --config .\config.toml
# (equivalent: `... -- run` — `run` is the default when omitted)
```

A `release` build is a single `n4ctl.exe` (a few MB). On Windows you also get `n4ctl-launcher.exe`, a console-free stub used by scheduled-task autostart so the task does not flash a window.

## CLI

| command | purpose |
| --- | --- |
| `n4ctl` / `n4ctl run` | run the controller (default subcommand); `--config <path>` selects the TOML |
| `n4ctl list` | enumerate matching HID devices |
| `n4ctl raw` | dump raw HID input reports (diagnostic) |
| `n4ctl map` | log decoded logical events and highlight pressed keys |
| `n4ctl probe` | light each firmware image index in turn (map physical positions to indices); optional `--max`, `--dwell-ms` |
| `n4ctl install` / `n4ctl uninstall` | Windows autostart via scheduled task (default) or Windows service; see `--help` |

## Config

See [`config.example.toml`](config.example.toml). If you omit `--config`, the first existing file among `./config.toml` and `~/n4ctl.toml` is used (otherwise `./config.toml` is attempted and you get a clear missing-file error).

Top-level sections:

- `[device]` — brightness (0..=100), optional asset root dir
- `[obs]` — `url`, `password` / `password_env`
- `[voicemeeter]` — `flavor = "banana" | "potato" | "standard"` + optional DLL path
- `[discord]` — `client_id`, `client_secret` / `client_secret_env`, optional `redirect_uri`, `volume_step`

Then one or more `[[pages]]` tables. The first page (or the one with `default = true`) is shown on startup. Each page has a `[pages.slots]` sub-table keyed by **slot id**:

- `key_0 .. key_4` — row 1 (upper, displayed)
- `key_5 .. key_9` — row 2 (lower, displayed)
- `strip_0 .. strip_3` — sensor strip (4 zones, backlit tiles)
- `knob_0 .. knob_3` — rotary encoders (no image)
- `swipe` — whole-strip swipe gesture (only fires `on_rotate`; the rotation value is `-1` for a left swipe and `+1` for a right swipe)

Each slot can define:

- `image` — PNG, JPEG, BMP, **GIF** (animated GIFs cycle on the key), or SVG path (resolved relative to the config file, or `[device].assets_root`). SVGs are rasterised to 112×112 on load and are the recommended format — they stay sharp and are trivial to recolour in a text editor.
- `image_on` — alternate image for the "active" state (2-state icons)
- `page_indicator` — `true` shows the current page's name and its position among all pages; pair it with `page.cycle` on a knob, on each page you want it
- `discord_users_indicator` — `true` on a `discord_voice` page shows which group of people is on the keys, e.g. `2/3`; pair it with `discord.cycle_user` on the knob below
- `on_press`, `on_release`, `on_rotate` — action tables (see below)

## Runtime behaviour

- **Hot reload.** Saving `config.toml` re-parses, validates and re-renders without restart.
- **OBS sync.** On connect `n4ctl` subscribes to OBS events and updates scene / virtual-cam icons as you change things in OBS itself.
- **Voicemeeter sync.** A background poller (~400 ms) mirrors each `voicemeeter.mute` slot's state from the live Voicemeeter session.
- **Auto reconnect.** If the device disappears or a read stream errors out repeatedly, the session tears down and is re-established with a 2 s backoff, on the page that was open — no process restart needed.

Swap colours by opening the SVG in any editor — e.g. `fill="#22c55e"` on `mic_on.svg`. Changes are picked up on the next hot reload.

### Built-in actions

| `action =` | params | notes |
| --- | --- | --- |
| `obs.scene` | `scene` (name), optional `collection` | 2-state: only the active-scene slot lights up. |
| `obs.virtual_cam` | — | Toggles OBS virtual camera; icon follows live state. |
| `system.volume` | `step` (percent per tick, signed) | Usually on `on_rotate`. |
| `hotkey` | `keys = ["Ctrl", "Shift", "M"]` | Simulates a global key combo. Use for Discord mute etc. |
| `voicemeeter.gain` | `target = "Strip" \| "Bus"`, `index`, `step` (dB/tick), optional `min`/`max` | |
| `voicemeeter.mute` | `target`, `index` | Polled every ~400ms so the icon reflects Voicemeeter's real state. |
| `page.next` / `page.prev` | — | Cycle through `[[pages]]`. |
| `page.cycle` | — | Cycle pages; on `on_rotate` bindings (knobs or `swipe`) it honors the rotation sign. |
| `page.goto` | `page` (name) | Jump to a named page. |
| `discord.user_volume` | optional `step` | Change the selected Discord user's listen volume (0–200). Default binding: knob 0 rotate on a `discord_voice` page. |
| `discord.user_mute` | — | Toggle local mute of the selected Discord user. Default: knob 0 press. |
| `discord.users_page` | optional `offset` | Cycle overflow pages when the channel has more users than free keys. |
| `discord.cycle_user` | optional `offset` | Select the next / previous person; on `on_rotate` it follows the turn direction. The keys scroll to show whoever is selected. |
| `discord.select` | `user_id` | Select a voice-channel user (normally bound automatically). |

Any slot key can be omitted; keys without an `image` just stay blank.

### Discord voice page

A page with `discord_voice = true` fills keys with people currently in your Discord voice channel (you are omitted). List the keys to use in `discord_users`, e.g. `["key_0", "key_1", "key_2"]`; without it every **unconfigured** `key_*` is used. Press a user to select them (highlighted). Turn **knob 0** to change that user's listen volume; press it to local-mute them. Set `discord_volume_knob = "knob_1"` to use another knob. Nobody is selected until you press someone or turn a knob bound to `discord.cycle_user`, which goes through everyone in the channel, including people who don't fit on the keys. Pressing the already-selected user also toggles local mute. If the channel has more users than user keys, the last of them becomes **MORE**; pressing it or swiping the strip shows the next group. The strip tile above the volume knob, unless configured, shows the selected user's volume. Discord's RPC has no separate volume for a user's stream.

Configured slots on that page keep their own images and actions, so you can still put `page.next` on `key_9`.

Discord only allows this through a **local RPC** application that you own (or are a tester on):

1. Open [Discord Developer Portal](https://discord.com/developers/applications) and create an application.
2. OAuth2 → add redirect URI `https://localhost`.
3. Copy the Client ID and Client Secret.
4. If the app is not RPC-approved, add your Discord account under the application's testers (required for `rpc` / `rpc.voice.*`).
5. Put the credentials in config:

```toml
[discord]
client_id = "YOUR_CLIENT_ID"
client_secret_env = "DISCORD_CLIENT_SECRET"   # or client_secret = "..."
# redirect_uri = "https://localhost"
# volume_step = 5

[[pages]]
name = "discord"
discord_voice = true
discord_users = ["key_0", "key_1", "key_2", "key_3", "key_4"]   # top row
discord_volume_knob = "knob_0"

[pages.slots.knob_1]
on_rotate = { action = "discord.cycle_user" }   # turn to go through people

[pages.slots.strip_1]
discord_users_indicator = true   # which group of people is shown, e.g. 2/3

[pages.slots.key_9]
image = "assets/next_page.svg"
on_press = { action = "page.next" }
```

The Discord desktop app must be running. On first connect, approve the authorization prompt in Discord (or n4ctl uses the stored token in `~/.n4ctl/discord_auth.json` after that). Only one local app can own Discord voice settings at a time — close the official Stream Deck Discord plugin if volume changes are ignored.

## Build

```powershell
cargo build --release
.\target\release\n4ctl.exe --help
```

Release is tested with `mirajazz = "0.13"`, `obws = "0.14"`, `enigo = "0.3"`, stable Rust 1.80+.

Licensed under the [Mozilla Public License 2.0](LICENSE). Device I/O uses [`mirajazz`](https://github.com/4ndv/mirajazz) (MPL-2.0); input decoding takes behavioral cues from [`opendeck-akp05`](https://github.com/ambiso/opendeck-akp05).
