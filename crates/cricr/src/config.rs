//! Standalone TOML configuration.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Deserialize;

use cricr_irc::client::{ClientCert, ClientConfig};
use cricr_irc::sasl::{SaslCredentials, SaslMechanism};

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default)]
pub struct Config {
    pub defaults: Defaults,
    pub servers: Vec<ServerConfig>,
    pub ui: UiConfig,
    pub spell: SpellConfig,
    pub reconnect: ReconnectConfig,
    pub history: HistoryConfig,
}

/// Persistent scrollback cache (`[history]`).
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct HistoryConfig {
    /// Cache channel/query scrollback to disk and preload it on (re)join.
    pub enabled: bool,
    /// Cache directory; defaults to the platform cache dir.
    pub dir: Option<PathBuf>,
    /// How often (seconds) dirty buffers are flushed to disk.
    pub sync_secs: u64,
}

impl Default for HistoryConfig {
    fn default() -> Self {
        HistoryConfig {
            enabled: true,
            dir: None,
            sync_secs: 60,
        }
    }
}

/// Automatic reconnection behavior for unexpected disconnects.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct ReconnectConfig {
    /// Reconnect automatically after an unexpected disconnect.
    pub enabled: bool,
    /// Delay before the first retry, in seconds.
    pub initial_secs: f64,
    /// Upper bound on the retry delay, in seconds.
    pub max_secs: f64,
}

impl Default for ReconnectConfig {
    fn default() -> Self {
        ReconnectConfig {
            enabled: true,
            initial_secs: 1.0,
            max_secs: 120.0,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Defaults {
    pub nick: String,
    pub user_name: String,
    pub full_name: String,
    pub port: u16,
    pub tls: bool,
    pub password: Option<String>,
}

impl Default for Defaults {
    fn default() -> Self {
        Defaults {
            nick: default_nick(),
            user_name: "user".to_string(),
            full_name: "unknown".to_string(),
            port: 6697,
            tls: true,
            password: None,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct ServerConfig {
    pub name: String,
    #[serde(default)]
    pub port: Option<u16>,
    #[serde(default)]
    pub tls: Option<bool>,
    #[serde(default)]
    pub nick: Option<String>,
    #[serde(default)]
    pub user_name: Option<String>,
    #[serde(default)]
    pub full_name: Option<String>,
    #[serde(default)]
    pub password: Option<String>,
    #[serde(default)]
    pub channels: Vec<String>,
    #[serde(default)]
    pub sasl: Option<SaslConfig>,
    #[serde(default)]
    pub nickserv: Option<NickServConfig>,
    #[serde(default)]
    pub cert: Option<PathBuf>,
    #[serde(default)]
    pub key: Option<PathBuf>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SaslConfig {
    pub mechanism: String,
    #[serde(default)]
    pub account: Option<String>,
    #[serde(default)]
    pub password: Option<String>,
    #[serde(default)]
    pub authzid: Option<String>,
}

/// NickServ identification (for networks without SASL, or as a fallback).
#[derive(Debug, Clone, Deserialize)]
pub struct NickServConfig {
    pub password: String,
    /// Account/nickserv name; defaults to the connection nickname.
    #[serde(default)]
    pub account: Option<String>,
    /// Service nick to message; defaults to "NickServ".
    #[serde(default)]
    pub service: Option<String>,
}

pub use emacs::config::{SpellConfig, UiConfig};

/// Default configuration file contents written when none exists.
pub const TEMPLATE: &str = r##"# cricr configuration

[defaults]
nick = "yournick"
user_name = "user"
full_name = "unknown"
port = 6697
tls = true

[ui]
timestamp_format = "%H:%M"
scrollback_lines = 100000
fill_column = 80      # max word-wrap column; narrow windows wrap sooner (0 = off)
clipboard = true      # mirror kills/copies to the system clipboard (OSC 52)
title_badge = true    # show buffers with activity in the terminal title (OSC 2)
compress_events = true # merge consecutive JOIN/PART/QUIT lines from one nick
background = "dark"   # or "light"
mouse = true          # capture mouse events for URL clicks, wheel scrolling, and divider dragging
window_number_delay_ms = 250  # M-g overlay delay in milliseconds
cursor_fg = "black"   # cursor text color (name or #rrggbb)
cursor_bg = "yellow"  # cursor background color
# GUI only: font family (installed name) and size; omit the family to use the
# embedded monospace font.
# font_family = "Cascadia Mono"
font_size_px = 18
window_width = 1100
window_height = 720

# Built-in spell-check dictionaries: en_US, en_GB. To use another language,
# download its Hunspell .aff and .dic files, put them in one directory as
# <language>.aff and <language>.dic, and set dictionary_dir to that directory.
[spell]
language = "en_US"
# dictionary_dir = "/path/to/dictionaries"
flyspell = true        # underline misspelled input as you type
# How to mark misspellings: "auto" (wavy), "curl", or "underline".
error_style = "auto"

# After an unexpected drop cricr reconnects with exponential backoff: it waits
# initial_secs, then doubles the delay on each failed attempt until max_secs.
# So a flaky connection is retried gently, not once per second, e.g.:
#   1s, 2s, 4s, 8s, 16s, 32s, 64s, 120s, 120s, ...
# The backoff resets after a successful connection. Set enabled = false to
# disable automatic reconnection entirely.
[reconnect]
enabled = true        # reconnect automatically after an unexpected drop
initial_secs = 1      # delay before the first retry
max_secs = 120        # cap on the retry delay

[history]
enabled = true        # cache channel/query scrollback and preload it on join
# dir = "/path/to/cache"    # defaults to the platform cache directory
sync_secs = 60        # how often dirty buffers are flushed to disk (seconds)

# No servers are configured by default. Add one like this (uncomment and
# edit), repeating the [[servers]] table for each network:
#
# [[servers]]
# name = "irc.libera.chat"
# port = 6697
# tls = true
# channels = ["#emacs", "#rcirc"]   # channels to auto-join on connect
# password = "server-password"
#
# SASL (recommended for registered nicks):
# sasl = { mechanism = "PLAIN", account = "yournick", password = "secret" }
#
# SASL EXTERNAL with a client certificate (certfp):
# cert = "cert.pem"
# key  = "key.pem"
# sasl = { mechanism = "EXTERNAL" }
#
# NickServ identification (for networks without SASL):
# nickserv = { password = "secret" }
# nickserv = { password = "secret", account = "yournick", service = "NickServ" }
"##;

impl Config {
    /// Load configuration from `path`, writing a template if it does not exist.
    pub fn load(path: &Path) -> Result<Config> {
        emacs::config::load_or_create(path, TEMPLATE)
    }

    /// Build the protocol-layer configuration for one server entry.
    pub fn client_config(&self, server: &ServerConfig) -> Result<ClientConfig> {
        let sasl = match &server.sasl {
            Some(s) => {
                let mech = match s.mechanism.to_ascii_uppercase().as_str() {
                    "EXTERNAL" => SaslMechanism::External,
                    other => {
                        debug_assert_eq!(other, "PLAIN");
                        SaslMechanism::Plain
                    }
                };
                Some(match mech {
                    SaslMechanism::Plain => SaslCredentials {
                        mechanism: mech,
                        authzid: s.authzid.clone(),
                        authcid: s
                            .account
                            .clone()
                            .or_else(|| Some(server.nick_or(&self.defaults))),
                        password: s.password.clone(),
                    },
                    SaslMechanism::External => SaslCredentials {
                        mechanism: mech,
                        authzid: s.authzid.clone(),
                        authcid: None,
                        password: None,
                    },
                })
            }
            None => None,
        };

        let client_cert = match (&server.cert, &server.key) {
            (Some(cert), Some(key)) => Some(ClientCert {
                cert_pem: std::fs::read(cert)
                    .with_context(|| format!("reading certificate {}", cert.display()))?,
                key_pem: std::fs::read(key)
                    .with_context(|| format!("reading key {}", key.display()))?,
            }),
            _ => None,
        };

        let nick = server.nick_or(&self.defaults);
        let nickserv = server
            .nickserv
            .as_ref()
            .map(|ns| cricr_irc::client::NickServ {
                account: ns.account.clone().or_else(|| Some(nick.clone())),
                password: ns.password.clone(),
                service: ns.service.clone().unwrap_or_else(|| "NickServ".to_string()),
            });

        Ok(ClientConfig {
            server: server.name.clone(),
            port: server.port.unwrap_or(self.defaults.port),
            tls: server.tls.unwrap_or(self.defaults.tls),
            nick,
            user_name: server
                .user_name
                .clone()
                .unwrap_or_else(|| self.defaults.user_name.clone()),
            full_name: server
                .full_name
                .clone()
                .unwrap_or_else(|| self.defaults.full_name.clone()),
            server_password: server
                .password
                .clone()
                .or_else(|| self.defaults.password.clone()),
            sasl,
            nickserv,
            client_cert,
            channels: server.channels.clone(),
        })
    }
}

impl ServerConfig {
    fn nick_or(&self, defaults: &Defaults) -> String {
        self.nick.clone().unwrap_or_else(|| defaults.nick.clone())
    }
}

fn default_nick() -> String {
    std::env::var("USERNAME")
        .or_else(|_| std::env::var("USER"))
        .unwrap_or_else(|_| "cricr".to_string())
}

/// The default location of the configuration file for this platform.
pub fn default_path() -> PathBuf {
    emacs::config::default_path("cricr", "cricr.toml")
}

#[cfg(test)]
mod tests {
    use super::*;
    use emacs::theme::Background;

    #[test]
    fn parses_template() {
        let cfg: Config = toml::from_str(TEMPLATE).unwrap();
        // No servers connect out of the box; the example is commented out.
        assert!(cfg.servers.is_empty());
        assert!(TEMPLATE.contains("# [[servers]]"));
        assert!(TEMPLATE.contains("# channels = [\"#emacs\", \"#rcirc\"]"));
        // The reconnect section documents the backoff so users know retries
        // slow down rather than hammering the server.
        assert!(TEMPLATE.contains("exponential backoff"));
        assert!(TEMPLATE.contains("1s, 2s, 4s, 8s"));
        assert_eq!(cfg.ui.scrollback_lines, 100_000);
        assert_eq!(cfg.ui.fill_column, 80);
        assert!(cfg.ui.clipboard);
        assert!(cfg.ui.title_badge);
        assert!(TEMPLATE.contains("title_badge"));
        assert!(cfg.ui.compress_events);
        assert!(TEMPLATE.contains("compress_events"));
        assert!(cfg.ui.mouse);
        assert_eq!(cfg.ui.window_number_delay_ms, 250);
        assert!(TEMPLATE.contains("mouse"));
        assert!(TEMPLATE.contains("window_number_delay_ms"));
        assert_eq!(cfg.ui.background, Background::Dark);
        assert_eq!(cfg.ui.cursor_fg, "black");
        assert_eq!(cfg.ui.cursor_bg, "yellow");
        assert!(TEMPLATE.contains("cursor_bg"));
        assert_eq!(cfg.spell.language, "en_US");
        assert!(cfg.spell.dictionary_dir.is_none());
        assert!(cfg.spell.flyspell);
        assert!(cfg.spell.error_style.is_curly());
        assert!(TEMPLATE.contains("Built-in spell-check dictionaries: en_US, en_GB"));
        assert!(TEMPLATE.contains("flyspell = true"));
        assert!(TEMPLATE.contains("error_style = \"auto\""));
    }

    #[test]
    fn spell_dictionary_is_configurable() {
        let cfg: Config =
            toml::from_str("[spell]\nlanguage = \"de-DE\"\ndictionary_dir = \"C:/dicts\"\n")
                .unwrap();
        assert_eq!(cfg.spell.language, "de-DE");
        assert_eq!(
            cfg.spell.dictionary_dir.as_deref(),
            Some(Path::new("C:/dicts"))
        );
        assert!(cfg.spell.flyspell);

        let cfg: Config = toml::from_str("[spell]\nflyspell = false\n").unwrap();
        assert!(!cfg.spell.flyspell);
    }

    #[test]
    fn cursor_colors_are_configurable() {
        let cfg: Config =
            toml::from_str("[ui]\ncursor_fg = \"#ffffff\"\ncursor_bg = \"blue\"\n").unwrap();
        assert_eq!(cfg.ui.cursor_fg, "#ffffff");
        assert_eq!(cfg.ui.cursor_bg, "blue");
    }

    #[test]
    fn mouse_and_window_overlay_are_configurable() {
        let cfg: Config =
            toml::from_str("[ui]\nmouse = false\nwindow_number_delay_ms = 600\n").unwrap();
        assert!(!cfg.ui.mouse);
        assert_eq!(cfg.ui.window_number_delay_ms, 600);
    }

    #[test]
    fn title_badge_defaults_and_overrides() {
        let cfg: Config = toml::from_str("").unwrap();
        assert!(cfg.ui.title_badge);

        let cfg: Config = toml::from_str("[ui]\ntitle_badge = false\n").unwrap();
        assert!(!cfg.ui.title_badge);
    }

    #[test]
    fn compress_events_defaults_and_overrides() {
        let cfg: Config = toml::from_str("").unwrap();
        assert!(cfg.ui.compress_events);

        let cfg: Config = toml::from_str("[ui]\ncompress_events = false\n").unwrap();
        assert!(!cfg.ui.compress_events);
    }

    #[test]
    fn defaults_apply() {
        let cfg: Config = toml::from_str("[[servers]]\nname = \"irc.example.org\"\n").unwrap();
        let cc = cfg.client_config(&cfg.servers[0]).unwrap();
        assert_eq!(cc.port, 6697);
        assert!(cc.tls);
        assert_eq!(cc.nick, cfg.defaults.nick);
    }

    #[test]
    fn reconnect_defaults_and_overrides() {
        let cfg: Config = toml::from_str("").unwrap();
        assert!(cfg.reconnect.enabled);
        assert_eq!(cfg.reconnect.initial_secs, 1.0);
        assert_eq!(cfg.reconnect.max_secs, 120.0);

        let cfg: Config =
            toml::from_str("[reconnect]\nenabled = false\ninitial_secs = 5\n").unwrap();
        assert!(!cfg.reconnect.enabled);
        assert_eq!(cfg.reconnect.initial_secs, 5.0);
        assert_eq!(cfg.reconnect.max_secs, 120.0);
    }

    #[test]
    fn history_defaults_and_overrides() {
        let cfg: Config = toml::from_str("").unwrap();
        assert!(cfg.history.enabled);
        assert!(cfg.history.dir.is_none());
        assert_eq!(cfg.history.sync_secs, 60);

        let cfg: Config = toml::from_str("[history]\nenabled = false\nsync_secs = 5\n").unwrap();
        assert!(!cfg.history.enabled);
        assert_eq!(cfg.history.sync_secs, 5);

        assert!(TEMPLATE.contains("[history]"));
        assert!(TEMPLATE.contains("sync_secs = 60"));
    }

    #[test]
    fn nickserv_configures_identify() {
        let toml = r##"
[[servers]]
name = "irc.example.org"
nick = "me"
channels = ["#x"]
nickserv = { password = "secret" }
"##;
        let cfg: Config = toml::from_str(toml).unwrap();
        let cc = cfg.client_config(&cfg.servers[0]).unwrap();
        let ns = cc.nickserv.unwrap();
        assert_eq!(ns.service, "NickServ");
        assert_eq!(ns.account.as_deref(), Some("me"));
        assert_eq!(ns.password, "secret");
    }

    #[test]
    fn sasl_plain_uses_account() {
        let toml = r#"
[[servers]]
name = "irc.example.org"
nick = "me"
sasl = { mechanism = "PLAIN", password = "secret" }
"#;
        let cfg: Config = toml::from_str(toml).unwrap();
        let cc = cfg.client_config(&cfg.servers[0]).unwrap();
        let sasl = cc.sasl.unwrap();
        assert_eq!(sasl.mechanism.as_str(), "PLAIN");
        assert_eq!(sasl.authcid.as_deref(), Some("me"));
        assert_eq!(sasl.password.as_deref(), Some("secret"));
    }
}
