//! Spell checking with embedded or user-supplied Hunspell dictionaries.

use std::borrow::Cow;
use std::collections::HashSet;
use std::path::Path;

use crate::buffer::{Line, Pos};

/// Language codes with a dictionary compiled into the program.
pub const BUILTIN_LANGUAGES: &[&str] = &["en_US", "en_GB"];

struct BundledDictionary {
    language: &'static str,
    aff: &'static str,
    dic: &'static str,
}

const BUNDLED: &[BundledDictionary] = &[
    BundledDictionary {
        language: "en_US",
        aff: include_str!("../assets/en_US/en_US.aff"),
        dic: include_str!("../assets/en_US/en_US.dic"),
    },
    BundledDictionary {
        language: "en_GB",
        aff: include_str!("../assets/en_GB/en_GB-ise.aff"),
        dic: include_str!("../assets/en_GB/en_GB-ise.dic"),
    },
];

/// The echo-area hint shown while the choices are open.
pub const INSTRUCTIONS: &str =
    "C-h or ? for more options; SPC to leave unchanged, Character to replace word";

/// A word located in a buffer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WordTarget {
    pub row: usize,
    pub start: usize,
    pub end: usize,
    pub word: String,
}

impl WordTarget {
    pub fn start_pos(&self) -> Pos {
        Pos::new(self.row, self.start)
    }

    pub fn end_pos(&self) -> Pos {
        Pos::new(self.row, self.end)
    }
}

/// The built-in spell checker.
pub struct Checker {
    dictionary: spellbook::Dictionary,
    accepted: HashSet<String>,
    language: String,
}

impl Checker {
    /// Load the embedded `en_US` dictionary.
    pub fn new() -> Result<Self, String> {
        Self::load("en_US", None)
    }

    /// Load a language dictionary from `directory`, or use a built-in one.
    pub fn load(language: &str, directory: Option<&Path>) -> Result<Self, String> {
        let language = normalize_language(language);
        let (aff, dic) = if let Some(directory) = directory {
            let aff_path = directory.join(format!("{language}.aff"));
            let dic_path = directory.join(format!("{language}.dic"));
            let aff = read_dictionary_file(&aff_path)?;
            let dic = read_dictionary_file(&dic_path)?;
            (Cow::Owned(aff), Cow::Owned(dic))
        } else if let Some(bundled) = BUNDLED.iter().find(|b| b.language == language) {
            (Cow::Borrowed(bundled.aff), Cow::Borrowed(bundled.dic))
        } else {
            return Err(format!(
                "dictionary {language} is not built in; set [spell] dictionary_dir \
                 to a directory containing {language}.aff and {language}.dic"
            ));
        };
        let dictionary = spellbook::Dictionary::new(aff.as_ref(), dic.as_ref())
            .map_err(|err| format!("loading {language} dictionary: {err:?}"))?;
        Ok(Checker {
            dictionary,
            accepted: HashSet::new(),
            language,
        })
    }

    /// The normalized language code of the loaded dictionary.
    pub fn language(&self) -> &str {
        &self.language
    }

    /// Whether `word` is in the dictionary or has been accepted this session.
    pub fn check(&self, word: &str) -> bool {
        self.dictionary.check(word) || self.accepted.contains(word)
    }

    /// Up to `limit` suggestions for `word`.
    pub fn suggest(&self, word: &str, limit: usize) -> Vec<String> {
        let mut out = Vec::new();
        self.dictionary.suggest(word, &mut out);
        out.truncate(limit);
        out
    }

    /// Accept `word` for the rest of this program run.
    pub fn accept(&mut self, word: &str) {
        self.accepted.insert(word.to_string());
    }

    /// Character ranges of misspelled words in `text`.
    ///
    /// Tokens that are not worth checking (short, numeric, underscored, or
    /// all-caps acronyms) are skipped. Ranges point at the word without
    /// surrounding apostrophes.
    pub fn misspelled_words(&self, text: &str) -> Vec<(usize, usize)> {
        let chars: Vec<char> = text.chars().collect();
        let mut out = Vec::new();
        let mut i = 0;
        while i < chars.len() {
            if !word_char(chars[i]) {
                i += 1;
                continue;
            }
            let start = i;
            while i < chars.len() && word_char(chars[i]) {
                i += 1;
            }
            let mut s = start;
            let mut e = i;
            while s < e && chars[s] == '\'' {
                s += 1;
            }
            while e > s && chars[e - 1] == '\'' {
                e -= 1;
            }
            let word: String = chars[s..e].iter().collect();
            if !worth_checking(&word) {
                continue;
            }
            if !self.check(&word) {
                out.push((s, e));
            }
        }
        out
    }
}

fn word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '\''
}

fn worth_checking(word: &str) -> bool {
    let len = word.chars().count();
    if len < 2 {
        return false;
    }
    if !word.chars().any(char::is_alphabetic) {
        return false;
    }
    if word.chars().any(|c| c.is_ascii_digit() || c == '_') {
        return false;
    }
    // Acronyms like IRC or URL are usually intentional.
    if word.chars().all(|c| !c.is_alphabetic() || c.is_uppercase()) {
        return false;
    }
    true
}

fn read_dictionary_file(path: &Path) -> Result<String, String> {
    std::fs::read_to_string(path)
        .map_err(|err| format!("reading spell dictionary {}: {err}", path.display()))
}

fn normalize_language(language: &str) -> String {
    let language = language.trim().replace('-', "_");
    let mut parts = language.split('_');
    let mut normalized = parts.next().unwrap_or_default().to_ascii_lowercase();
    for part in parts {
        normalized.push('_');
        normalized.push_str(&part.to_ascii_uppercase());
    }
    normalized
}

/// An active M-$ choice session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpellSession {
    /// The buffer containing the word being corrected.
    pub buffer: usize,
    /// Where the word starts and ends.
    pub target: WordTarget,
    /// The point to restore when the session exits with `x`.
    pub origin: Pos,
    /// Dictionary suggestions, most likely first.
    pub suggestions: Vec<String>,
    /// Whether the help text is showing in place of the choices.
    pub help: bool,
    /// The active dictionary language code.
    pub dictionary: String,
}

impl SpellSession {
    pub fn new(
        buffer: usize,
        target: WordTarget,
        origin: Pos,
        suggestions: Vec<String>,
        dictionary: String,
    ) -> Self {
        SpellSession {
            buffer,
            target,
            origin,
            suggestions,
            help: false,
            dictionary,
        }
    }

    /// The suggestion selected by a digit key.
    pub fn choice(&self, digit: char) -> Option<&str> {
        let index = digit.to_digit(10)? as usize;
        self.suggestions.get(index).map(String::as_str)
    }

    /// Lines shown in the `*Choices*` buffer.
    pub fn lines(&self, width: usize) -> Vec<Line> {
        if self.help {
            return wrap_plain(
                "Selections are:\n\
                 0-9  Replace the word with that choice.\n\
                 SPC  Accept the word this time.       a/A  Accept for this session.\n\
                 r    Replace with typed text.         ?    Show this help.\n\
                 x/X  Exit spell-checking.             q    Quit.",
                width,
            );
        }
        let choices = self
            .suggestions
            .iter()
            .take(10)
            .enumerate()
            .map(|(i, suggestion)| format!("({i}) {suggestion}"))
            .collect::<Vec<_>>()
            .join("  ");
        let text = if choices.is_empty() {
            "(no suggestions)".to_string()
        } else {
            choices
        };
        wrap_plain(&text, width)
    }

    /// The number of rows the choices pane needs, including its mode line.
    pub fn height(&self, width: usize) -> usize {
        self.lines(width).len() + 1
    }

    /// The mode-line detail for the `*Choices*` window.
    pub fn mode_line(&self) -> String {
        format!(" word: {}  dict: {}", self.target.word, self.dictionary)
    }
}

fn wrap_plain(text: &str, width: usize) -> Vec<Line> {
    let mut out = Vec::new();
    for paragraph in text.split('\n') {
        let lines = Line::plain(paragraph).wrap(width.max(1));
        out.extend(
            lines
                .into_iter()
                .map(|line| Line::plain(line.text()).no_wrap()),
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    struct TempDictionaryDir(PathBuf);

    impl TempDictionaryDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "rust-emacs-spell-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&path).unwrap();
            TempDictionaryDir(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDictionaryDir {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).ok();
        }
    }

    #[test]
    fn dictionary_checks_and_suggests() {
        let checker = Checker::new().unwrap();
        assert_eq!(checker.language(), "en_US");
        assert!(checker.check("hello"));
        assert!(checker.check("world"));
        assert!(!checker.check("helllo"));
        assert!(checker.suggest("helllo", 5).iter().any(|w| w == "hello"));
    }

    #[test]
    fn builtin_languages_are_available() {
        assert!(BUILTIN_LANGUAGES.contains(&"en_US"));
        assert!(BUILTIN_LANGUAGES.contains(&"en_GB"));
        let checker = Checker::load("EN-gb", None).unwrap();
        assert_eq!(checker.language(), "en_GB");
        assert!(checker.check("colour"));
    }

    #[test]
    fn external_dictionary_directory_loads_and_overrides_builtin() {
        let dir = TempDictionaryDir::new();
        std::fs::write(dir.path().join("en_US.aff"), "").unwrap();
        std::fs::write(dir.path().join("en_US.dic"), "1\nexternalword\n").unwrap();
        let checker = Checker::load("en_US", Some(dir.path())).unwrap();
        assert!(checker.check("externalword"));
        assert!(!checker.check("hello"));
    }

    #[test]
    fn missing_dictionaries_report_actionable_errors() {
        let missing_builtin = Checker::load("de_DE", None).err().unwrap();
        assert!(missing_builtin.contains("dictionary_dir"));
        assert!(missing_builtin.contains("de_DE.aff"));

        let dir = TempDictionaryDir::new();
        let missing_file = Checker::load("de_DE", Some(dir.path())).err().unwrap();
        assert!(missing_file.contains("de_DE.aff"));
    }

    #[test]
    fn accepted_words_check_for_the_session() {
        let mut checker = Checker::new().unwrap();
        assert!(!checker.check("cricr"));
        checker.accept("cricr");
        assert!(checker.check("cricr"));
    }

    #[test]
    fn misspelled_words_reports_bad_tokens() {
        let checker = Checker::new().unwrap();
        let text = "hello wrld IRC abc123 x";
        let words: Vec<String> = checker
            .misspelled_words(text)
            .iter()
            .map(|(s, e)| text.chars().skip(*s).take(e - s).collect())
            .collect();
        assert_eq!(words, vec!["wrld"]);
    }

    #[test]
    fn misspelled_words_trim_apostrophes() {
        let checker = Checker::new().unwrap();
        assert_eq!(checker.misspelled_words("'wrld'"), vec![(1, 5)]);
    }

    #[test]
    fn accepted_words_are_not_misspelled() {
        let mut checker = Checker::new().unwrap();
        assert_eq!(checker.misspelled_words("wrld"), vec![(0, 4)]);
        checker.accept("wrld");
        assert!(checker.misspelled_words("wrld").is_empty());
    }

    #[test]
    fn choices_are_numbered_and_capped() {
        let session = SpellSession::new(
            0,
            WordTarget {
                row: 0,
                start: 0,
                end: 3,
                word: "foo".to_string(),
            },
            Pos::new(0, 3),
            (0..12).map(|i| format!("word{i}")).collect(),
            "en_GB".to_string(),
        );
        let text: String = session
            .lines(200)
            .iter()
            .map(|line| line.text())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(text.starts_with("(0) word0"));
        assert!(text.contains("(9) word9"));
        assert!(!text.contains("(10) word10"));
        assert_eq!(session.choice('3'), Some("word3"));
        assert_eq!(session.choice('x'), None);
        assert_eq!(session.mode_line(), " word: foo  dict: en_GB");
    }
}
