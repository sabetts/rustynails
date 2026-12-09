//! Configuration shared by the programs.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::de::DeserializeOwned;
use serde::Deserialize;

use crate::theme::Background;

/// The default per-platform configuration path for `project`/`file`.
pub fn default_path(project: &str, file: &str) -> PathBuf {
    if let Some(proj) = directories::ProjectDirs::from("", "", project) {
        proj.config_dir().join(file)
    } else {
        PathBuf::from(file)
    }
}

/// Load a TOML config, writing `template` first when the file does not exist.
pub fn load_or_create<T: DeserializeOwned>(path: &Path, template: &str) -> Result<T> {
    if !path.exists() {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).ok();
        }
        std::fs::write(path, template)
            .with_context(|| format!("writing template config to {}", path.display()))?;
    }
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("reading config from {}", path.display()))?;
    toml::from_str(&text).with_context(|| format!("parsing config from {}", path.display()))
}

/// The `[ui]` section common to every program. Each program's configuration
/// embeds this type, so unfamiliar fields are simply ignored.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct UiConfig {
    /// Which face variant to use: `"dark"` (default) or `"light"`.
    pub background: Background,
    /// Cursor foreground color (a name like `"black"` or `#rrggbb`).
    pub cursor_fg: String,
    /// Cursor background color.
    pub cursor_bg: String,
    /// Mirror kills/copies to the system clipboard via OSC 52.
    pub clipboard: bool,
    /// `rcirc`: timestamp format for chat lines.
    pub timestamp_format: String,
    /// `rcirc`: scrollback lines kept per buffer.
    pub scrollback_lines: usize,
    /// `rcirc`: maximum word-wrap width in columns; narrower windows wrap
    /// sooner (0 disables wrapping).
    pub fill_column: usize,
    /// `rcirc`: show buffers with pending activity in the terminal title.
    pub title_badge: bool,
    /// `cricr`: merge consecutive JOIN/PART/QUIT lines from the same nick in
    /// channel buffers into a single summary line.
    pub compress_events: bool,
    /// `diredrs`: list dotfiles, like `ls -a`.
    pub show_hidden: bool,
    /// `diredrs`: show file sizes in human-readable units (K, M, G).
    pub human_sizes: bool,
    /// `diredrs`: lines kept above and below point before the view scrolls
    /// (Emacs' `scroll-margin`).
    pub scroll_margin: usize,
    /// Delay in milliseconds before `M-g` shows window numbers.
    pub window_number_delay_ms: u64,
    /// Capture mouse events, including URL clicks, wheel scrolling, and
    /// divider dragging.
    pub mouse: bool,
    /// GUI: font family to use. `None` uses the embedded monospace font.
    pub font_family: Option<String>,
    /// GUI: font size in logical pixels.
    pub font_size_px: u32,
    /// GUI: initial window width in logical pixels.
    pub window_width: u32,
    /// GUI: initial window height in logical pixels.
    pub window_height: u32,
}

impl Default for UiConfig {
    fn default() -> Self {
        UiConfig {
            background: Background::Dark,
            cursor_fg: "black".to_string(),
            cursor_bg: "yellow".to_string(),
            clipboard: true,
            timestamp_format: "%H:%M".to_string(),
            scrollback_lines: 100_000,
            fill_column: 80,
            title_badge: true,
            compress_events: true,
            show_hidden: true,
            human_sizes: true,
            scroll_margin: 1,
            window_number_delay_ms: 250,
            mouse: true,
            font_family: None,
            font_size_px: 18,
            window_width: 1100,
            window_height: 720,
        }
    }
}

/// How misspelled input is marked.
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum SpellErrorStyle {
    /// Resolve to the best supported style (`curl`).
    #[default]
    Auto,
    /// Red wavy underline.
    Curl,
    /// Red straight underline.
    Underline,
}

impl SpellErrorStyle {
    /// Whether misspellings should use a wavy underline.
    pub const fn is_curly(self) -> bool {
        matches!(self, SpellErrorStyle::Auto | SpellErrorStyle::Curl)
    }
}

/// The `[spell]` section common to every program.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct SpellConfig {
    /// Dictionary language code. `en_US` and `en_GB` are built in; any other
    /// language needs a Hunspell `.aff`/`.dic` pair in `dictionary_dir`.
    pub language: String,
    /// Directory containing `<language>.aff` and `<language>.dic`.
    pub dictionary_dir: Option<PathBuf>,
    /// Underline misspelled words in the input line as they are typed.
    pub flyspell: bool,
    /// How to mark misspelled words.
    pub error_style: SpellErrorStyle,
}

impl Default for SpellConfig {
    fn default() -> Self {
        SpellConfig {
            language: "en_US".to_string(),
            dictionary_dir: None,
            flyspell: true,
            error_style: SpellErrorStyle::Auto,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_path_uses_the_file_name() {
        let path = default_path("rust-emacs-test", "test.toml");
        assert!(path.ends_with("test.toml"));
    }

    #[test]
    fn load_or_create_writes_and_parses_a_template() {
        #[derive(Deserialize)]
        struct TestConfig {
            value: u32,
        }

        let path = std::env::temp_dir().join(format!(
            "rust-emacs-config-{}-{}.toml",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let config: TestConfig = load_or_create(&path, "value = 7\n").unwrap();
        assert_eq!(config.value, 7);
        assert!(path.exists());
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn defaults_cover_both_programs() {
        let ui = UiConfig::default();
        assert_eq!(ui.background, Background::Dark);
        assert_eq!(ui.timestamp_format, "%H:%M");
        assert_eq!(ui.scrollback_lines, 100_000);
        assert_eq!(ui.fill_column, 80);
        assert!(ui.clipboard);
        assert!(ui.title_badge);
        assert!(ui.compress_events);
        assert!(ui.show_hidden);
        assert!(ui.human_sizes);
        assert_eq!(ui.scroll_margin, 1);
        assert_eq!(ui.window_number_delay_ms, 250);
        assert!(ui.mouse);
        assert_eq!(ui.cursor_fg, "black");
        assert_eq!(ui.cursor_bg, "yellow");
        assert_eq!(ui.font_family, None);
        assert_eq!(ui.font_size_px, 18);
        assert_eq!(ui.window_width, 1100);
        assert_eq!(ui.window_height, 720);
    }

    #[test]
    fn spell_defaults_and_overrides() {
        let spell = SpellConfig::default();
        assert_eq!(spell.language, "en_US");
        assert!(spell.dictionary_dir.is_none());
        assert!(spell.flyspell);
        assert_eq!(spell.error_style, SpellErrorStyle::Auto);
        assert!(spell.error_style.is_curly());

        let spell: SpellConfig =
            toml::from_str("language = \"de_DE\"\ndictionary_dir = \"C:/dictionaries\"\n").unwrap();
        assert_eq!(spell.language, "de_DE");
        assert_eq!(
            spell.dictionary_dir.as_deref(),
            Some(Path::new("C:/dictionaries"))
        );
        assert!(spell.flyspell);
        assert_eq!(spell.error_style, SpellErrorStyle::Auto);

        let spell: SpellConfig = toml::from_str("flyspell = false\n").unwrap();
        assert!(!spell.flyspell);

        let spell: SpellConfig = toml::from_str("error_style = \"underline\"\n").unwrap();
        assert_eq!(spell.error_style, SpellErrorStyle::Underline);
        assert!(!spell.error_style.is_curly());

        let spell: SpellConfig = toml::from_str("error_style = \"curl\"\n").unwrap();
        assert_eq!(spell.error_style, SpellErrorStyle::Curl);
        assert!(spell.error_style.is_curly());
    }
}
