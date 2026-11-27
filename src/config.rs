use std::fs;
use std::path::PathBuf;

use serde::Deserialize;

/// Action a button takes when pressed.
///   - `Launch`  : unconditionally spawn the command.
///   - `Toggle`  : if the `check` reports the app open, focus it via Hyprland;
///                 otherwise spawn the command.
///   - `Command` : run the command verbatim (used for stateful toggles like
///                 mic mute, where the command itself toggles external state).
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ActionKind {
    Launch,
    Toggle,
    Command,
}

/// How a button's "active" indicator state is determined. The string in
/// the config maps onto these via custom logic in `parse_check` — anything
/// that isn't a known keyword is treated as a Hyprland window class.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckKind {
    /// Lit when a Hyprland window with this exact class is open.
    Window(String),
    /// Lit when the default PipeWire/PulseAudio source is muted.
    PipewireSourceMuted,
    /// Lit when the default PipeWire/PulseAudio sink is muted.
    PipewireSinkMuted,
}

pub fn parse_check(s: &str) -> CheckKind {
    match s {
        "pipewire-source" => CheckKind::PipewireSourceMuted,
        "pipewire-sink" => CheckKind::PipewireSinkMuted,
        other => CheckKind::Window(other.to_string()),
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct ButtonConfig {
    pub label: String,
    pub icon: String,
    /// Optional alternate icon shown when the button is in "active" state
    /// (check passed). When both icons are set the button crossfades between
    /// them — great for toggles like speaker ↔ muted-speaker.
    #[serde(default)]
    pub icon_active: Option<String>,
    pub action: ActionKind,
    pub command: String,
    #[serde(default)]
    pub check: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    /// Grid column count. Buttons flow into rows after this many in a row.
    #[serde(default = "default_columns")]
    pub columns: u32,
    #[serde(default)]
    pub buttons: Vec<ButtonConfig>,
    #[serde(default)]
    pub pill: PillConfig,
}

/// Closed-pill widget carousel configuration. `enabled` lists the widgets
/// in swipe/scroll order; missing or empty falls back to all three.
/// Recognized widget names: `player`, `clock`, `stats`.
#[derive(Debug, Clone, Deserialize)]
pub struct PillConfig {
    #[serde(default = "default_pill_widgets")]
    pub enabled: Vec<String>,
    #[serde(default = "default_clock_format")]
    pub clock_format: String,
}

fn default_pill_widgets() -> Vec<String> {
    vec!["player".to_string(), "clock".to_string(), "stats".to_string()]
}

fn default_clock_format() -> String {
    "24h".to_string()
}

impl Default for PillConfig {
    fn default() -> Self {
        Self {
            enabled: default_pill_widgets(),
            clock_format: default_clock_format(),
        }
    }
}

impl PillConfig {
    pub fn is_24h(&self) -> bool {
        !matches!(self.clock_format.trim().to_ascii_lowercase().as_str(), "12h" | "12" | "ampm")
    }
}

fn default_columns() -> u32 {
    4
}

impl Default for Config {
    fn default() -> Self {
        Self {
            columns: default_columns(),
            buttons: Vec::new(),
            pill: PillConfig::default(),
        }
    }
}

const DEFAULT_CONFIG: &str = r#"# cay launcher configuration
# Columns in the grid (buttons flow into rows automatically).
columns = 4

# Each [[buttons]] block adds one button.
#
# Fields:
#   label   – tooltip text shown on hover.
#   icon    – an absolute path (/foo/bar.svg), a desktop app id (firefox,
#             discord, …) which uses the system icon, or a GTK icon name
#             (audio-input-microphone-symbolic).
#   action  – "launch" (always spawn), "toggle" (focus if running, else spawn),
#             or "command" (run the shell command verbatim).
#   command – the shell command to run. For "toggle" this is what launches
#             the app when it's not already running.
#   check   – optional. Lights the button up when:
#               • a string matching a Hyprland window class is open, OR
#               • the special values "pipewire-source" / "pipewire-sink"
#                 indicate the matching audio device is muted.

# [[buttons]]
# label = "Firefox"
# icon = "firefox"
# action = "toggle"
# command = "firefox"
# check = "firefox"
#
# [[buttons]]
# label = "Mute mic"
# icon = "audio-input-microphone-symbolic"
# action = "command"
# command = "wpctl set-mute @DEFAULT_AUDIO_SOURCE@ toggle"
# check = "pipewire-source"

# Closed-pill widget carousel. Swipe horizontally or scroll the wheel over
# the pill to cycle. MPRIS Active force-snaps to the player widget.
#
# [pill]
# enabled = ["player", "clock", "stats"]   # order is the swipe order
# clock_format = "24h"                       # or "12h"
"#;

pub fn config_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("cay").join("config.toml"))
}

/// Load config, or write+return a default if no file exists. Parse errors
/// are logged and fall back to an empty config so the launcher just shows
/// no buttons rather than crashing the whole island.
pub fn load_or_default() -> Config {
    let Some(path) = config_path() else {
        return Config::default();
    };
    if !path.exists() {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let _ = fs::write(&path, DEFAULT_CONFIG);
        return Config::default();
    }
    let raw = match fs::read_to_string(&path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("cay: failed to read {}: {}", path.display(), e);
            return Config::default();
        }
    };
    match toml::from_str::<Config>(&raw) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("cay: failed to parse {}: {}", path.display(), e);
            Config::default()
        }
    }
}
