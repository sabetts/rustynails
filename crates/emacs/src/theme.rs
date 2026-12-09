//! Face colors, with light/dark-background variants.
//!
//! The faces come from two Emacs-inspired sets that share one theme:
//!
//! * rcirc faces (`rcirc.el`), used by the IRC client: nicks, servers, the
//!   prompt, and message markup.
//! * Dired and font-lock faces (`dired.el`, `font-lock.el`, `faces.el`, and
//!   markdown-mode.el), used by the directory editor and syntax highlighting.
//!
//! The colours are Emacs' defaults resolved to hex via `colors_list.txt`.

use serde::Deserialize;

use crate::buffer::{Color, Style};

/// Faces used for syntax highlighting, matching Emacs' defaults for the
/// 88-colour (`min-colors 88`) class on dark or light backgrounds.
#[derive(Debug, Clone, Copy)]
pub struct SyntaxFaces {
    /// `font-lock-comment-face`.
    pub comment: Style,
    /// `font-lock-string-face`.
    pub string: Style,
    /// `font-lock-keyword-face`.
    pub keyword: Style,
    /// `font-lock-builtin-face`.
    pub builtin: Style,
    /// `font-lock-function-name-face` (also `markdown-header-face`).
    pub function: Style,
    /// `font-lock-variable-name-face`.
    pub variable: Style,
    /// `font-lock-type-face`.
    pub r#type: Style,
    /// `font-lock-constant-face`.
    pub constant: Style,
    /// `shadow` (markdown markup/delimiters, list markers).
    pub markup: Style,
    /// `link` (markdown link text).
    pub link: Style,
}

/// Which background the terminal uses, selecting the face variants.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Background {
    #[default]
    Dark,
    Light,
}

/// The set of faces used for rendering.
#[derive(Debug, Clone, Copy)]
pub struct Theme {
    // ---- rcirc faces -------------------------------------------------------
    pub my_nick: Style,
    pub other_nick: Style,
    pub bright_nick: Style,
    pub dim_nick: Style,
    pub server: Style,
    pub server_prefix: Style,
    pub timestamp: Style,
    pub prompt: Style,
    pub nick_in_message: Style,
    pub url: Style,
    pub keyword: Style,
    /// `font-lock-warning-face`, used for `!!! ` error/disconnect lines.
    pub warning: Style,
    /// `flyspell-incorrect`: misspelled words in the input line.
    pub spell_error: Style,
    pub track_nick: Style,
    pub track_keyword: Style,

    // ---- Dired faces -------------------------------------------------------
    /// Regular files (the terminal default).
    pub file: Style,
    /// `dired-directory`: directory names.
    pub dir: Style,
    /// `dired-symlink`: symbolic links.
    pub symlink: Style,
    /// `dired-executable`: executable files.
    pub exec: Style,
    /// `dired-mark`: the first-column mark character (`*`, `D`); inherits
    /// `font-lock-constant-face`.
    pub mark: Style,
    /// `dired-marked`: the name of a marked file; inherits `warning`.
    pub marked: Style,
    /// `dired-flagged`: the name of a file flagged for deletion; inherits
    /// `error`.
    pub flagged: Style,
    /// `dired-header`: the `  /dir:` line (inherits `font-lock-type-face`).
    pub header: Style,
    /// Background of the hex viewer's highlighted byte (ASCII and hex halves),
    /// matching Emacs's `highlight` face.
    pub hex_highlight: Color,

    // ---- shared search faces ----------------------------------------------
    /// `lazy-highlight`: other matches during isearch.
    pub lazy_highlight: Style,
    /// `isearch`: the current match.
    pub isearch: Style,
    /// Faces for syntax highlighting.
    pub syntax: SyntaxFaces,
}

impl Theme {
    pub fn for_background(background: Background) -> Theme {
        match background {
            Background::Dark => Theme {
                my_nick: Style::rgb(0x87, 0xce, 0xfa),     // LightSkyBlue
                other_nick: Style::rgb(0xee, 0xdd, 0x82),  // LightGoldenrod
                bright_nick: Style::rgb(0x7f, 0xff, 0xd4), // Aquamarine
                dim_nick: Style::default(),
                server: Style::rgb(0xff, 0x7f, 0x24), // chocolate1
                server_prefix: Style::rgb(0xff, 0x7f, 0x24),
                timestamp: Style::default(),
                prompt: Style::rgb(0x00, 0xff, 0xff), // cyan1
                nick_in_message: Style::rgb(0x00, 0xff, 0xff), // Cyan1
                url: Style::default().bold(),
                keyword: Style::default().reverse(),
                // font-lock-warning-face (dark bg): Red1, bold.
                warning: Style::rgb(0xff, 0x00, 0x00).bold(),
                // flyspell-incorrect: muted maroon wavy underline (straight here).
                spell_error: Style::default()
                    .underline()
                    .underline_color(Color::Rgb(0x8b, 0x1a, 0x1a)),
                track_nick: Style::default().reverse(),
                track_keyword: Style::default().bold(),

                file: Style::default(),
                dir: Style::rgb(0x87, 0xce, 0xfa).bold(), // LightSkyBlue
                symlink: Style::rgb(0x7f, 0xff, 0xd4).bold(), // Aquamarine
                exec: Style::rgb(0x90, 0xee, 0x90).bold(), // LightGreen
                mark: Style::rgb(0x7f, 0xff, 0xd4),       // Aquamarine (font-lock-constant-face)
                marked: Style::rgb(0xff, 0x8c, 0x00).bold(), // DarkOrange (warning)
                flagged: Style::rgb(0xff, 0xc0, 0xcb).bold(), // Pink (error)
                header: Style::rgb(0x98, 0xfb, 0x98),     // PaleGreen (font-lock-type-face)
                hex_highlight: Color::Rgb(0x55, 0x6b, 0x2f), // DarkOliveGreen

                // isearch.el: (:background "paleturquoise4" :distant-foreground "white")
                lazy_highlight: Style::fg(Color::White).bg(Color::Rgb(0x66, 0x8b, 0x8b)),
                // isearch.el: (:background "palevioletred2" :foreground "brown4")
                isearch: Style::fg(Color::Rgb(0x8b, 0x23, 0x23)).bg(Color::Rgb(0xee, 0x79, 0x9f)),
                syntax: dark_syntax(),
            },
            Background::Light => Theme {
                my_nick: Style::rgb(0x00, 0x00, 0xff),     // Blue1
                other_nick: Style::rgb(0xb8, 0x86, 0x0b),  // DarkGoldenrod
                bright_nick: Style::rgb(0x5f, 0x9e, 0xa0), // CadetBlue
                dim_nick: Style::default(),
                server: Style::rgb(0xb2, 0x22, 0x22), // Firebrick
                server_prefix: Style::rgb(0xb2, 0x22, 0x22),
                timestamp: Style::default(),
                prompt: Style::rgb(0x00, 0x00, 0x8b), // dark blue
                nick_in_message: Style::rgb(0xa0, 0x20, 0xf0), // Purple
                url: Style::default().bold(),
                keyword: Style::default().reverse(),
                warning: Style::rgb(0x8b, 0x00, 0x00).bold(), // dark red
                // flyspell-incorrect: dusty rose wavy underline (straight here).
                spell_error: Style::default()
                    .underline()
                    .underline_color(Color::Rgb(0xc0, 0x60, 0x60)),
                track_nick: Style::default().reverse(),
                track_keyword: Style::default().bold(),

                file: Style::default(),
                dir: Style::rgb(0x00, 0x00, 0xff).bold(), // Blue1
                symlink: Style::rgb(0x00, 0x8b, 0x8b).bold(), // DarkCyan
                exec: Style::rgb(0x00, 0x8b, 0x00).bold(), // DarkGreen
                mark: Style::rgb(0x00, 0x8b, 0x8b),       // DarkCyan (font-lock-constant-face)
                marked: Style::rgb(0xff, 0x8c, 0x00).bold(), // DarkOrange (warning)
                flagged: Style::rgb(0xff, 0x00, 0x00).bold(), // Red1 (error)
                header: Style::rgb(0x22, 0x8b, 0x22),     // ForestGreen (font-lock-type-face)
                hex_highlight: Color::Rgb(0xb4, 0xee, 0xb4), // DarkSeaGreen2

                // isearch.el: (:background "paleturquoise" :distant-foreground "black")
                lazy_highlight: Style::fg(Color::Black).bg(Color::Rgb(0xaf, 0xee, 0xee)),
                // isearch.el: (:background "magenta3" :foreground "lightskyblue1")
                isearch: Style::fg(Color::Rgb(0xb0, 0xe2, 0xff)).bg(Color::Rgb(0xcd, 0x00, 0xcd)),
                syntax: light_syntax(),
            },
        }
    }
}

/// `font-lock-*` face colours on a dark background.
fn dark_syntax() -> SyntaxFaces {
    SyntaxFaces {
        comment: Style::rgb(0xff, 0x7f, 0x24),          // chocolate1
        string: Style::rgb(0xff, 0xa0, 0x7a),           // LightSalmon
        keyword: Style::rgb(0x00, 0xff, 0xff),          // Cyan1
        builtin: Style::rgb(0xb0, 0xc4, 0xde),          // LightSteelBlue
        function: Style::rgb(0x87, 0xce, 0xfa),         // LightSkyBlue
        variable: Style::rgb(0xee, 0xdd, 0x82),         // LightGoldenrod
        r#type: Style::rgb(0x98, 0xfb, 0x98),           // PaleGreen
        constant: Style::rgb(0x7f, 0xff, 0xd4),         // Aquamarine
        markup: Style::rgb(0xb3, 0xb3, 0xb3),           // grey70
        link: Style::rgb(0x00, 0xff, 0xff).underline(), // Cyan1
    }
}

/// `font-lock-*` face colours on a light background.
fn light_syntax() -> SyntaxFaces {
    SyntaxFaces {
        comment: Style::rgb(0xb2, 0x22, 0x22),          // Firebrick
        string: Style::rgb(0x8b, 0x22, 0x52),           // VioletRed4
        keyword: Style::rgb(0xa0, 0x20, 0xf0),          // Purple
        builtin: Style::rgb(0x48, 0x3d, 0x8b),          // DarkSlateBlue
        function: Style::rgb(0x00, 0x00, 0xff),         // Blue1
        variable: Style::rgb(0xa0, 0x52, 0x2d),         // Sienna
        r#type: Style::rgb(0x22, 0x8b, 0x22),           // ForestGreen
        constant: Style::rgb(0x00, 0x8b, 0x8b),         // DarkCyan
        markup: Style::rgb(0x7f, 0x7f, 0x7f),           // grey50
        link: Style::rgb(0x3a, 0x5f, 0xcd).underline(), // RoyalBlue3
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dark_uses_light_variants() {
        let theme = Theme::for_background(Background::Dark);
        assert_eq!(theme.my_nick, Style::rgb(0x87, 0xce, 0xfa));
        assert_eq!(theme.other_nick, Style::rgb(0xee, 0xdd, 0x82));
        assert!(theme.url.bold);
        assert!(theme.track_nick.reverse);
        assert_eq!(theme.lazy_highlight.bg, Color::Rgb(0x66, 0x8b, 0x8b));
        assert_eq!(theme.isearch.bg, Color::Rgb(0xee, 0x79, 0x9f));
        assert_eq!(theme.isearch.color, Color::Rgb(0x8b, 0x23, 0x23));
    }

    #[test]
    fn light_uses_dark_variants() {
        let theme = Theme::for_background(Background::Light);
        assert_eq!(theme.my_nick, Style::rgb(0x00, 0x00, 0xff));
        assert_eq!(theme.server, Style::rgb(0xb2, 0x22, 0x22));
        assert_eq!(theme.lazy_highlight.bg, Color::Rgb(0xaf, 0xee, 0xee));
        assert_eq!(theme.isearch.bg, Color::Rgb(0xcd, 0x00, 0xcd));
    }

    #[test]
    fn dark_and_light_differ() {
        let dark = Theme::for_background(Background::Dark);
        let light = Theme::for_background(Background::Light);
        assert_eq!(dark.dir, Style::rgb(0x87, 0xce, 0xfa).bold());
        assert_eq!(light.dir, Style::rgb(0x00, 0x00, 0xff).bold());
        assert!(dark.marked.bold);
        assert!(light.flagged.bold);
        // `dired-header` inherits `font-lock-type-face` (green).
        assert_eq!(dark.header, dark.syntax.r#type);
        assert_eq!(light.header, light.syntax.r#type);
        // `dired-mark` (the marker) inherits `font-lock-constant-face`.
        assert_eq!(dark.mark, dark.syntax.constant);
        assert_eq!(light.mark, light.syntax.constant);
        assert!(!dark.mark.bold);
        // `dired-marked` (the name) inherits `warning` (DarkOrange, bold).
        assert_eq!(dark.marked, Style::rgb(0xff, 0x8c, 0x00).bold());
        // Hex byte highlight: Emacs `highlight` face (DarkOliveGreen /
        // DarkSeaGreen2).
        assert_eq!(dark.hex_highlight, Color::Rgb(0x55, 0x6b, 0x2f));
        assert_eq!(light.hex_highlight, Color::Rgb(0xb4, 0xee, 0xb4));
        // isearch faces: `lazy-highlight` and `isearch`.
        assert_eq!(dark.lazy_highlight.bg, Color::Rgb(0x66, 0x8b, 0x8b));
        assert_eq!(dark.isearch.bg, Color::Rgb(0xee, 0x79, 0x9f));
        assert_eq!(dark.isearch.color, Color::Rgb(0x8b, 0x23, 0x23));
        assert_eq!(light.lazy_highlight.bg, Color::Rgb(0xaf, 0xee, 0xee));
        assert_eq!(light.isearch.bg, Color::Rgb(0xcd, 0x00, 0xcd));
        // Syntax faces: font-lock-* defaults (chocolate1 / Firebrick comments).
        assert_eq!(dark.syntax.comment, Style::rgb(0xff, 0x7f, 0x24));
        assert_eq!(light.syntax.comment, Style::rgb(0xb2, 0x22, 0x22));
        assert!(dark.syntax.link.underline);
        // flyspell-incorrect underline.
        assert!(dark.spell_error.underline);
        assert_eq!(
            dark.spell_error.underline_color,
            Some(Color::Rgb(0x8b, 0x1a, 0x1a))
        );
        assert_eq!(
            light.spell_error.underline_color,
            Some(Color::Rgb(0xc0, 0x60, 0x60))
        );
    }
}
