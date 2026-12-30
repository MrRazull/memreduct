//! G2 locale catalog, a minimal typed settings snapshot and safe text helpers.
//!
//! This module is pure: no Win32 calls, no `unsafe`, no file writes and no
//! background state. It covers the pure parts of the G2 locale/settings slice:
//!
//! * reading the multilingual `bin/memreduct.lng` (UTF-16LE with BOM, 30
//!   sections with native-language names, three-digit keys) into
//!   [`LocaleCatalog`];
//! * choosing a language with an English fallback and building an immutable
//!   per-ID [`Labels`] table. English comes from the embedded
//!   [`ENGLISH_STRINGS`] table (a verbatim copy of the `STRINGTABLE` in
//!   `src/resource.rc`, numbered as in `src/resource.h`); the real `.lng`
//!   has no English section. Missing or empty translations fall back to
//!   English **per ID**, so incomplete locales are usable;
//! * safe rendering of the one localized status template
//!   ([`format_status`]): only a template containing exactly one `%s` and
//!   otherwise only literal text or `%%` is accepted. There is no printf,
//!   no variadic machinery and no `format!` over a localized template. An
//!   unsafe template falls back to English, then to the raw value, matching
//!   C `mr_format_status` (`src/core.c`);
//! * UTF-16 tooltip truncation to at most [`TOOLTIP_MAX_UTF16_UNITS`] code
//!   units without splitting a surrogate pair ([`utf16_prefix`],
//!   [`truncate_tooltip`], [`tooltip_units`]);
//! * [`G2Settings`]: defaults and clamping for the small set of C INI keys
//!   needed by the G2 slice. The mask and the automatic-freeze permission
//!   are deliberately **not** duplicated here — they are read by
//!   [`crate::config::ConfigRead`]. No writing of the profile is provided.
//!
//! # `.lng` format (observed in `bin/memreduct.lng`)
//!
//! The file is UTF-16LE with a `FF FE` BOM, comments start with `;` (this
//! parser also accepts `#`, as C `_r_parseini` does), a section is
//! `[native name]` and a value is `NNN=text` with exactly three ASCII
//! digits. The real file has trailing whitespace after one section name
//! (`[日本語 ]`); section names and keys are trimmed here, value text is
//! kept as-is after `=`. There are no escape sequences and no quotes in the
//! file. Duplicate keys keep the **first** occurrence (C `_r_parseini` only
//! inserts a hash key when it is absent); an empty value still occupies the
//! key but falls back to English on lookup. Duplicate sections are merged
//! into one language with the same first-key-wins rule. A malformed line is
//! ignored, never fatal.
//!
//! `000` is not a label: it exists only in the `Русский` section and is the
//! language-file timestamp (C `_r_locale_getversion`). It is exposed through
//! [`LocaleCatalog::language_version`].
//!
//! Keys 45..=50 are legacy `IDS_*_CHK` names that have neither an English
//! string in `src/resource.rc` nor an entry in `.lng`; [`Labels::get`]
//! returns `None` for them. All other 92 IDs have non-empty English text.
//!
//! Decoding accepts UTF-16LE with BOM (the real format) and, as a Rust/test
//! convenience, UTF-8 with or without BOM. UTF-16BE, UTF-32, odd-length
//! UTF-16LE and invalid sequences are explicit [`LocaleError`]s rather than
//! silently replaced text. [`LocaleCatalog::load`] is strictly read-only.
//!
//! # Language choice
//!
//! [`LocaleCatalog::select`] applies this order:
//!
//! 1. `None`/empty request → built-in English (`EnglishDefault`);
//! 2. `English`, `en` or `eng` (ASCII case-insensitive) → built-in English
//!    (`EnglishRequested`);
//! 3. exact native section name, then case-insensitive native name
//!    (`NativeName`);
//! 4. English name or BCP-47 code from [`LANGUAGE_ALIASES`] — for example
//!    `Russian`, `ru`, `Chinese (Simplified)`, `zh-Hans`, `pt-BR`
//!    (`Alias`);
//! 5. anything else → built-in English (`EnglishFallback`).
//!
//! Aliases make the C default-language case work: Windows returns an
//! English locale name such as `Russian`, while `.lng` sections are named
//! `Русский`. The alias table is not taken from `.lng` itself; it mirrors
//! the 30 section names in `bin/i18n/*.ini` and adds a BCP-47 code.
//!
//! A matched section is never rejected because it is incomplete: each
//! missing/empty ID keeps the English text. [`Labels::localized_count`]
//! reports how many of the 92 translatable IDs came from the section.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io;
use std::ops::Range;
use std::path::{Path, PathBuf};

/// Name of the language file next to the executable
/// (`_r_app_getlocalepath`, `../routine/src/rapp.c:523`).
pub const LOCALE_FILE_NAME: &str = "memreduct.lng";

/// Built-in language name used for the English fallback.
pub const ENGLISH: &str = "English";

/// First C `IDS_*` number (`src/resource.h`).
pub const STRING_ID_FIRST: u16 = 1;
/// Last C `IDS_*` number (`src/resource.h`).
pub const STRING_ID_LAST: u16 = 98;
/// Number of C string IDs (`1..=98`).
pub const STRING_ID_COUNT: usize = 98;
/// Key `000`: language-file timestamp, not a user-visible label.
pub const LANGUAGE_VERSION_ID: u16 = 0;

/// `NOTIFYICONDATAW.szTip` holds 128 WCHAR including the terminating NUL,
/// so at most 127 code units are payload.
pub const TOOLTIP_MAX_UTF16_UNITS: usize = 127;
/// Alias matching the name used by [`crate::g2_icon`].
pub const TOOLTIP_MAX_UNITS: usize = TOOLTIP_MAX_UTF16_UNITS;

/// English template used when the localized `IDS_STATUS_CLEANED` template
/// is missing or unsafe. Verbatim from `src/resource.rc` and the C fallback
/// argument of `mr_format_status`.
pub const STATUS_FALLBACK_TEMPLATE: &str = "Memory was released with %s result.";

/// C `IDS_*` numbers from `src/resource.h`. The names are kept verbatim so a
/// call site can be checked against C with a plain text search.
pub mod ids {
    pub const IDS_UPDATE_NO: u16 = 1;
    pub const IDS_UPDATE_YES: u16 = 2;
    pub const IDS_FILE: u16 = 3;
    pub const IDS_SETTINGS: u16 = 4;
    pub const IDS_EXIT: u16 = 5;
    pub const IDS_LANGUAGE: u16 = 6;
    pub const IDS_HELP: u16 = 7;
    pub const IDS_WEBSITE: u16 = 8;
    pub const IDS_CHECKUPDATES: u16 = 9;
    pub const IDS_ABOUT: u16 = 10;
    pub const IDS_DONATE: u16 = 11;
    pub const IDS_TRAY_SHOW: u16 = 12;
    pub const IDS_TRAY_DISABLE: u16 = 13;
    pub const IDS_TRAY_POPUP_1: u16 = 14;
    pub const IDS_TRAY_POPUP_2: u16 = 15;
    pub const IDS_TRAY_POPUP_3: u16 = 16;
    pub const IDS_CLEAN: u16 = 17;
    pub const IDS_GROUP_1: u16 = 18;
    pub const IDS_GROUP_2: u16 = 19;
    pub const IDS_GROUP_3: u16 = 20;
    pub const IDS_ITEM_1: u16 = 21;
    pub const IDS_ITEM_2: u16 = 22;
    pub const IDS_ITEM_3: u16 = 23;
    pub const IDS_SETTINGS_GENERAL: u16 = 24;
    pub const IDS_SETTINGS_MEMORY: u16 = 25;
    pub const IDS_SETTINGS_APPEARANCE: u16 = 26;
    pub const IDS_SETTINGS_TRAY: u16 = 27;
    pub const IDS_CLOSE: u16 = 28;
    pub const IDS_TITLE_1: u16 = 29;
    pub const IDS_TITLE_2: u16 = 30;
    pub const IDS_TITLE_3: u16 = 31;
    pub const IDS_TITLE_4: u16 = 32;
    pub const IDS_TITLE_5: u16 = 33;
    pub const IDS_TITLE_6: u16 = 34;
    pub const IDS_TITLE_7: u16 = 35;
    pub const IDS_TITLE_8: u16 = 36;
    pub const IDS_TITLE_9: u16 = 37;
    pub const IDS_ALWAYSONTOP_CHK: u16 = 38;
    pub const IDS_LOADONSTARTUP_CHK: u16 = 39;
    pub const IDS_STARTMINIMIZED_CHK: u16 = 40;
    pub const IDS_REDUCTCONFIRMATION_CHK: u16 = 41;
    pub const IDS_SKIPUACWARNING_CHK: u16 = 42;
    pub const IDS_CHECKUPDATES_CHK: u16 = 43;
    pub const IDS_LANGUAGE_HINT: u16 = 44;
    pub const IDS_WORKINGSET_CHK: u16 = 45;
    pub const IDS_SYSTEMWORKINGSET_CHK: u16 = 46;
    pub const IDS_STANDBYLISTPRIORITY0_CHK: u16 = 47;
    pub const IDS_STANDBYLIST_CHK: u16 = 48;
    pub const IDS_MODIFIEDLIST_CHK: u16 = 49;
    pub const IDS_COMBINEMEMORYLISTS_CHK: u16 = 50;
    pub const IDS_AUTOREDUCTENABLE_CHK: u16 = 51;
    pub const IDS_AUTOREDUCTINTERVALENABLE_CHK: u16 = 52;
    pub const IDS_HOTKEY_CLEAN_CHK: u16 = 53;
    pub const IDS_TRAYUSETRANSPARENCY_CHK: u16 = 54;
    pub const IDS_TRAYSHOWBORDER_CHK: u16 = 55;
    pub const IDS_TRAYROUNDCORNERS_CHK: u16 = 56;
    pub const IDS_TRAYCHANGEBG_CHK: u16 = 57;
    pub const IDS_TRAYUSEANTIALIASING_CHK: u16 = 58;
    pub const IDS_FONT_HINT: u16 = 59;
    pub const IDS_COLOR_TEXT_HINT: u16 = 60;
    pub const IDS_COLOR_BACKGROUND_HINT: u16 = 61;
    pub const IDS_COLOR_WARNING_HINT: u16 = 62;
    pub const IDS_COLOR_DANGER_HINT: u16 = 63;
    pub const IDS_TRAYLEVELWARNING_HINT: u16 = 64;
    pub const IDS_TRAYLEVELDANGER_HINT: u16 = 65;
    pub const IDS_TRAYACTIONSC_HINT: u16 = 66;
    pub const IDS_TRAYACTIONMC_HINT: u16 = 67;
    pub const IDS_TRAY_ACTION_1: u16 = 68;
    pub const IDS_TRAY_ACTION_2: u16 = 69;
    pub const IDS_TRAY_ACTION_3: u16 = 70;
    pub const IDS_SHOW_CLEAN_RESULT_CHK: u16 = 71;
    pub const IDS_QUESTION: u16 = 72;
    pub const IDS_QUESTION_WARNING: u16 = 73;
    pub const IDS_QUESTION_FLAG_CHK: u16 = 74;
    pub const IDS_STATUS_CLEANED: u16 = 75;
    pub const IDS_STATUS_NOPRIVILEGES: u16 = 76;
    pub const IDS_UPDATE_DOWNLOAD: u16 = 77;
    pub const IDS_UPDATE_DONE: u16 = 78;
    pub const IDS_UPDATE_ERROR: u16 = 79;
    pub const IDS_UPDATE_INIT: u16 = 80;
    pub const IDS_UPDATE_INSTALL: u16 = 81;
    pub const IDS_RESET: u16 = 82;
    pub const IDS_QUESTION_RESET: u16 = 83;
    pub const IDS_NOTIFICATIONSOUND_CHK: u16 = 84;
    pub const IDS_TITLE_ADVANCED: u16 = 85;
    pub const IDS_VIEW: u16 = 86;
    pub const IDS_USEDARKTHEME: u16 = 87;
    pub const IDS_UPDATE_SPEED: u16 = 88;
    pub const IDS_ALLOWSTANDBYLISTCLEANUP_CHK: u16 = 89;
    pub const IDS_LOGRESULTS_CHK: u16 = 90;
    pub const IDS_MEMREGION_WORKINGSET: u16 = 91;
    pub const IDS_MEMREGION_SYSTEMFILECACHE: u16 = 92;
    pub const IDS_MEMREGION_MODIFIEDFILECACHE: u16 = 93;
    pub const IDS_MEMREGION_MODIFIEDLIST: u16 = 94;
    pub const IDS_MEMREGION_STANDBYLIST: u16 = 95;
    pub const IDS_MEMREGION_STANDBYLISTPRIORITY0: u16 = 96;
    pub const IDS_MEMREGION_REGISTRYCACHE: u16 = 97;
    pub const IDS_MEMREGION_COMBINEMEMORYLISTS: u16 = 98;
}

/// English strings from `src/resource.rc`, indexed by `id - 1` (IDs
/// `1..=98`). Entries for the six legacy IDs 45..=50 are empty because C has
/// no English string for them either. [`english_string`] turns an empty slot
/// into `None`.
pub const ENGLISH_STRINGS: [&str; STRING_ID_COUNT] = [
    "No updates available.",
    "Update available, download and install them?",
    "File",
    "Settings",
    "Exit",
    "Language",
    "Help",
    "Website",
    "Check for updates",
    "About",
    "Give thanks!",
    "Show/Hide",
    "Disable",
    "Clean areas",
    "Clean when above",
    "Clean every",
    "Clean memory",
    "Physical memory",
    "Pagefile",
    "System working set",
    "Usage",
    "Available",
    "Total available",
    "General",
    "Memory cleaning",
    "Appearance",
    "Tray icon",
    "Close",
    "General configuration",
    "Language",
    "Memory regions to be cleaned",
    "Memory management",
    "Hotkeys (global)",
    "Style",
    "Color indication",
    "Mouse control",
    "Balloon tips",
    "Always on top",
    "Load on system startup",
    "Start minimized",
    "Confirm memory cleaning start",
    "Skip \"User Account Control\" prompt warning",
    "Periodically check for updates (recommended)",
    "Select language:",
    "",
    "",
    "",
    "",
    "",
    "",
    "Clean when above: (%)",
    "Clean every: (min.)",
    "Clean memory:",
    "Use transparent background",
    "Show border",
    "Round corners",
    "Change background color (instead text and border)",
    "Use antialiasing",
    "Font:",
    "Text color",
    "Background color",
    "\"Warning level\" color",
    "\"Danger level\" color",
    "\"Warning level\" started at: (%)",
    "\"Danger level\" started at: (%)",
    "Single click:",
    "Middle click:",
    "Show/Hide",
    "Clean memory",
    "Open task manager",
    "Show memory cleaning results",
    "Are you sure you want to clean the memory?",
    "Switching-on \"Standby list\" and \"Modified page list\" may freeze your computer for almost a minute or so, are you sure to enable this option?",
    "Do not ask again",
    "Memory was released with %s result.",
    "Required administrator privileges, please run program as administrator!",
    "Downloading update...",
    "Downloading update finished.",
    "Update server connection error.",
    "Checking for new releases...",
    "Update available, do you want to install them?",
    "Reset",
    "Are you really sure you want to reset all application settings?",
    "Enable notifications sound",
    "Advanced",
    "View",
    "Use dark theme",
    "Speed",
    "Allow \"Standby lists\" and \"Modified page list\" cleanup on autoreduct",
    "Log cleaning results into a debug log",
    "Working set",
    "System file cache",
    "Modified file cache",
    "Modified page list",
    "Standby list",
    "Standby list (without priority)",
    "Registry cache",
    "Combine memory lists",
];

/// English text for a C `IDS_*` number; `None` for an unknown ID or one of
/// the six legacy IDs without an English resource string.
#[must_use]
pub fn english_string(id: u16) -> Option<&'static str> {
    let index = usize::from(id.checked_sub(STRING_ID_FIRST)?);
    let text = ENGLISH_STRINGS.get(index)?;
    (!text.is_empty()).then_some(*text)
}

/// The 30 `.lng` languages: native section name, English name used by
/// `bin/i18n/*.ini` / a Windows locale name, and a BCP-47-style code.
///
/// The native names match `bin/memreduct.lng` after trimming (notably
/// `日本語`, without the trailing space present in the file).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LanguageAlias {
    pub native: &'static str,
    pub english: &'static str,
    pub code: &'static str,
}

/// Aliases for the 30 sections of the current `bin/memreduct.lng`, in file
/// order.
pub const LANGUAGE_ALIASES: [LanguageAlias; 30] = [
    LanguageAlias { native: "العربية", english: "Arabic", code: "ar" },
    LanguageAlias { native: "Български", english: "Bulgarian", code: "bg" },
    LanguageAlias { native: "Català", english: "Catalan", code: "ca" },
    LanguageAlias { native: "中文（简体）", english: "Chinese (Simplified)", code: "zh-Hans" },
    LanguageAlias { native: "中文（繁體）", english: "Chinese (Traditional)", code: "zh-Hant" },
    LanguageAlias { native: "Čeština", english: "Czech", code: "cs" },
    LanguageAlias { native: "Nederlands", english: "Dutch", code: "nl" },
    LanguageAlias { native: "Français", english: "French", code: "fr" },
    LanguageAlias { native: "Deutsch", english: "German", code: "de" },
    LanguageAlias { native: "עברית", english: "Hebrew", code: "he" },
    LanguageAlias { native: "Magyar", english: "Hungarian", code: "hu" },
    LanguageAlias { native: "Bahasa Indonesia", english: "Indonesian", code: "id" },
    LanguageAlias { native: "Italiano", english: "Italian", code: "it" },
    LanguageAlias { native: "日本語", english: "Japanese", code: "ja" },
    LanguageAlias { native: "Қазақша", english: "Kazakh", code: "kk" },
    LanguageAlias { native: "한국어", english: "Korean", code: "ko" },
    LanguageAlias { native: "فارسی", english: "Persian", code: "fa" },
    LanguageAlias { native: "Polski", english: "Polish", code: "pl" },
    LanguageAlias { native: "Português do Brasil", english: "Portuguese (Brazil)", code: "pt-BR" },
    LanguageAlias { native: "Português", english: "Portuguese", code: "pt" },
    LanguageAlias { native: "Română", english: "Romanian", code: "ro" },
    LanguageAlias { native: "Русский", english: "Russian", code: "ru" },
    LanguageAlias { native: "Српски (ћирилица)", english: "Serbian (Cyrillic)", code: "sr-Cyrl" },
    LanguageAlias { native: "Srpski (latinica)", english: "Serbian (Latin)", code: "sr-Latn" },
    LanguageAlias { native: "Slovenčina", english: "Slovak", code: "sk" },
    LanguageAlias { native: "Español", english: "Spanish", code: "es" },
    LanguageAlias { native: "Svenska", english: "Swedish", code: "sv" },
    LanguageAlias { native: "Türkçe", english: "Turkish", code: "tr" },
    LanguageAlias { native: "Українська", english: "Ukrainian", code: "uk" },
    LanguageAlias { native: "Tiếng Việt", english: "Vietnamese", code: "vi" },
];

/// Why a language file could not be read or decoded.
#[derive(Debug)]
pub enum LocaleError {
    /// Filesystem failure while reading the `.lng`.
    Io(io::Error),
    /// UTF-16BE, UTF-32 or another unsupported byte-order mark / encoding.
    UnsupportedEncoding,
    /// Invalid bytes in the detected encoding (`"UTF-8"` / `"UTF-16LE"`).
    InvalidEncoding(&'static str),
}

impl fmt::Display for LocaleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "locale file read failed: {error}"),
            Self::UnsupportedEncoding => {
                f.write_str("unsupported locale encoding (expected UTF-16LE with BOM or UTF-8)")
            }
            Self::InvalidEncoding(encoding) => write!(f, "invalid {encoding} locale text"),
        }
    }
}

impl std::error::Error for LocaleError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

/// Decode `.lng` bytes. UTF-16LE with BOM is the on-disk format; UTF-8 with
/// or without BOM is accepted for synthetic input and tests. UTF-16BE,
/// UTF-32, odd-length UTF-16LE and invalid sequences are errors.
///
/// This function only decodes; [`LocaleCatalog::parse`] parses the text.
pub fn decode_lng(bytes: &[u8]) -> Result<String, LocaleError> {
    // UTF-32LE starts with the UTF-16LE BOM, so check it first (same order as
    // config::decode_profile_bytes).
    if bytes.starts_with(&[0xFF, 0xFE, 0x00, 0x00]) || bytes.starts_with(&[0x00, 0x00, 0xFE, 0xFF]) {
        return Err(LocaleError::UnsupportedEncoding);
    }
    if let Some(data) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        if data.len() % 2 != 0 {
            return Err(LocaleError::InvalidEncoding("UTF-16LE"));
        }
        let units = data
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]));
        let mut text = String::with_capacity(data.len() / 2);
        for decoded in char::decode_utf16(units) {
            match decoded {
                Ok(ch) => text.push(ch),
                Err(_) => return Err(LocaleError::InvalidEncoding("UTF-16LE")),
            }
        }
        return Ok(text);
    }
    if bytes.starts_with(&[0xFE, 0xFF]) {
        return Err(LocaleError::UnsupportedEncoding);
    }
    let data = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    std::str::from_utf8(data)
        .map(str::to_owned)
        .map_err(|_| LocaleError::InvalidEncoding("UTF-8"))
}

/// One language section: its normalized native name and raw `id -> text`
/// entries. Values include empty strings so duplicate-key handling matches
/// C; public lookups expose only non-empty text.
#[derive(Debug, Clone, PartialEq, Eq)]
struct LanguageStrings {
    name: String,
    text: String,
    entries: Vec<(u16, Range<usize>)>,
}

impl LanguageStrings {
    // Keep a single text allocation per language. The temporary map orders
    // the IDs, so equivalent sections remain equal regardless of file order.
    fn new(name: &str, values: BTreeMap<u16, &str>) -> Self {
        let mut text = String::with_capacity(values.values().map(|value| value.len()).sum());
        let entries = values
            .into_iter()
            .map(|(id, value)| {
                let start = text.len();
                text.push_str(value);
                (id, start..text.len())
            })
            .collect();
        Self {
            name: name.to_owned(),
            text,
            entries,
        }
    }

    fn get(&self, id: u16) -> Option<&str> {
        let index = self.entries.binary_search_by_key(&id, |(key, _)| *key).ok()?;
        self.text
            .get(self.entries[index].1.clone())
            .filter(|value| !value.is_empty())
    }
}

/// Parsed `memreduct.lng`: an ordered list of language sections.
///
/// `Default` is an empty catalog; selecting from it always returns English.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LocaleCatalog {
    languages: Vec<LanguageStrings>,
}

impl LocaleCatalog {
    /// Read and parse a `.lng` file. Strictly read-only: only `fs::read` is
    /// called. For the repository file the resolved path is
    /// `<exe dir>\memreduct.lng` (see [`locale_path`]).
    pub fn load(path: &Path) -> Result<Self, LocaleError> {
        let bytes = fs::read(path).map_err(LocaleError::Io)?;
        let text = decode_lng(&bytes)?;
        Ok(Self::parse(&text))
    }

    /// Parse already-decoded `.lng` text. Malformed lines are ignored.
    #[must_use]
    pub fn parse(text: &str) -> Self {
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        let mut languages: Vec<(&str, BTreeMap<u16, &str>)> = Vec::new();
        let mut current: Option<usize> = None;

        for raw_line in text.split('\n') {
            let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with(';') || trimmed.starts_with('#') {
                continue;
            }
            if let Some(inner) = trimmed.strip_prefix('[').and_then(|rest| rest.strip_suffix(']')) {
                let name = inner.trim();
                if name.is_empty() {
                    current = None;
                    continue;
                }
                let index = match languages.iter().position(|(existing, _)| *existing == name) {
                    Some(index) => index,
                    None => {
                        languages.push((name, BTreeMap::new()));
                        languages.len() - 1
                    }
                };
                current = Some(index);
                continue;
            }
            let Some(index) = current else {
                continue; // key/value before the first section
            };
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let key = key.trim();
            if key.len() != 3 || !key.bytes().all(|byte| byte.is_ascii_digit()) {
                continue;
            }
            let Ok(id) = key.parse::<u16>() else {
                continue;
            };
            // First occurrence wins, including an empty value (C _r_parseini).
            languages[index].1.entry(id).or_insert(value);
        }

        let languages = languages
            .into_iter()
            .map(|(name, values)| LanguageStrings::new(name, values))
            .collect();
        Self { languages }
    }

    /// Number of language sections.
    #[must_use]
    pub fn language_count(&self) -> usize {
        self.languages.len()
    }

    /// Native section names in file order (trimmed; `日本語` has no trailing
    /// space). English is not listed: it is built in.
    pub fn language_names(&self) -> impl Iterator<Item = &str> + '_ {
        self.languages.iter().map(|language| language.name.as_str())
    }

    /// Exact (case-insensitive) section-name lookup.
    #[must_use]
    pub fn has_language(&self, name: &str) -> bool {
        self.language_index(name).is_some()
    }

    /// Look up the raw text of one ID in one language section. Empty values
    /// are treated as absent (C stores them as NULL), so this returns `None`
    /// for both. `id == 0` returns the raw timestamp when present.
    #[must_use]
    pub fn raw_string(&self, language: &str, id: u16) -> Option<&str> {
        let language = &self.languages[self.language_index(language)?];
        language.get(id)
    }

    /// The language-file timestamp from key `000` (`_r_locale_getversion`).
    /// In the current file only `Русский` has it.
    #[must_use]
    pub fn language_version(&self, language: &str) -> Option<&str> {
        self.raw_string(language, LANGUAGE_VERSION_ID)
    }

    /// Choose labels for `requested` using the documented precedence.
    /// Always succeeds: missing, empty and unknown requests return built-in
    /// English. The returned [`Labels`] owns its strings (no file or catalog
    /// borrow), so it can be stored in UI state for the process lifetime.
    #[must_use]
    pub fn select(&self, requested: Option<&str>) -> Labels {
        let Some(requested) = requested.map(str::trim).filter(|name| !name.is_empty()) else {
            return Labels::english_with(LanguageSelection::EnglishDefault);
        };
        if is_english_name(requested) {
            return Labels::english_with(LanguageSelection::EnglishRequested);
        }
        if let Some(index) = self
            .languages
            .iter()
            .position(|language| language.name == requested)
        {
            return Labels::from_section(&self.languages[index], LanguageSelection::NativeName);
        }
        let requested_lower = requested.to_lowercase();
        if let Some(index) = self
            .languages
            .iter()
            .position(|language| language.name.to_lowercase() == requested_lower)
        {
            return Labels::from_section(&self.languages[index], LanguageSelection::NativeName);
        }
        for alias in &LANGUAGE_ALIASES {
            if alias.english.eq_ignore_ascii_case(requested)
                || alias.code.eq_ignore_ascii_case(requested)
            {
                if let Some(index) = self
                    .languages
                    .iter()
                    .position(|language| language.name == alias.native)
                {
                    return Labels::from_section(
                        &self.languages[index],
                        LanguageSelection::Alias,
                    );
                }
            }
        }
        Labels::english_with(LanguageSelection::EnglishFallback)
    }

    fn language_index(&self, name: &str) -> Option<usize> {
        let name = name.trim();
        if let Some(index) = self
            .languages
            .iter()
            .position(|language| language.name == name)
        {
            return Some(index);
        }
        let lower = name.to_lowercase();
        self.languages
            .iter()
            .position(|language| language.name.to_lowercase() == lower)
    }
}

/// `true` for the built-in English names: `English`, `en`, `eng`.
fn is_english_name(name: &str) -> bool {
    name.eq_ignore_ascii_case(ENGLISH)
        || name.eq_ignore_ascii_case("en")
        || name.eq_ignore_ascii_case("eng")
}

/// How [`LocaleCatalog::select`] arrived at the returned labels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LanguageSelection {
    /// Matched a `.lng` section by its native name (exact or case-insensitive).
    NativeName,
    /// Matched a `.lng` section through its English name or code from
    /// [`LANGUAGE_ALIASES`].
    Alias,
    /// The caller explicitly requested English (`English`, `en`, `eng`).
    EnglishRequested,
    /// No language was requested (or the request was empty) — built-in English.
    EnglishDefault,
    /// The requested language is not in the catalog — built-in English.
    EnglishFallback,
}

/// Immutable, fully resolved labels for the selected language.
///
/// Every entry in `1..=98` is either a non-empty translation from the chosen
/// `.lng` section or the English string from [`ENGLISH_STRINGS`]. The six
/// legacy IDs 45..=50 and IDs outside `1..=98` are `None`. No file I/O
/// happens here; the host may keep `Labels` in UI state and replace it only
/// when the language changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Labels {
    language: String,
    selection: LanguageSelection,
    localized_count: usize,
    strings: [Option<String>; STRING_ID_COUNT],
    /// Distinguish an explicit translation equal to English from a fallback.
    #[cfg(feature = "gui")]
    threshold_localized: [bool; 2],
}

impl Default for Labels {
    fn default() -> Self {
        Self::english()
    }
}

/// Copy introduced in the Rust preview. The legacy resource numbers and their
/// translations remain in the shared catalog.
#[cfg(all(windows, feature = "gui"))]
#[derive(Clone, Copy)]
pub(crate) enum PreviewText {
    Commit,
    Unavailable,
    ReadingMemory,
    NoPagefile,
    Used,
    Of,
    Current,
    Peak,
    OfPeak,
    Elevate,
    ElevationPlan,
    ReviewPlan,
    ConfirmCleanup,
    PlanFailed,
    Details,
    CleanupResult,
    ResultSaveFailed,
    NeedsAdministrator,
    ElevationHint,
    Apply,
    EnableAutostart,
    DisableAutostart,
    AutostartConflict,
    AutostartUnavailable,
    AutostartImmediate,
    AutostartChanged,
    AutostartUpdated,
    AutostartFailed,
    SettingsSaved,
    AutoOptIn,
    RequestingElevation,
    Cleaning,
    CleanupLocked,
    CheckCleanupAccess,
    CleanupUnavailable,
    CleanupMenuFailed,
    CleanupHistoryReadFailed,
    CleanupHistoryWriteFailed,
    CleanupLogWriteFailed,
    Logs,
    DiagnosticLogging,
    DiagnosticPath,
    DiagnosticWriteFailed,
    DiagnosticFull,
    ElevationCancelled,
    ElevationFailed,
    ManualStartFailed,
    AutoStartFailed,
    ThreadStartFailed,
    MemoryAreas,
    CleanupRules,
    CleanupPause,
    RestartCleanup,
}

#[cfg(all(windows, feature = "gui"))]
impl PreviewText {
    pub(crate) fn get(self, labels: &Labels) -> &'static str {
        use PreviewText::*;
        let (english, russian) = match self {
            Commit => ("System commit", "Выделено системой"),
            Unavailable => ("Unavailable", "Нет данных"),
            ReadingMemory => ("Reading memory…", "Читаем показатели памяти…"),
            NoPagefile => ("No paging file", "Файл подкачки отсутствует"),
            Used => ("Used", "Занято"),
            Of => ("of", "из"),
            Current => ("Current", "Сейчас"),
            Peak => ("Peak", "Пик"),
            OfPeak => ("of peak", "от пика"),
            Elevate => ("Run as administrator", "Запустить от администратора"),
            ElevationPlan => (
                "Windows will ask for permission to continue.",
                "Windows запросит разрешение на продолжение.",
            ),
            ReviewPlan => (
                "Review the cleanup settings in the loaded profile.",
                "Проверьте параметры очистки в открывшемся профиле.",
            ),
            ConfirmCleanup => ("Start cleanup", "Начать очистку"),
            PlanFailed => ("Cannot display the cleanup plan", "Не удалось показать план очистки"),
            Details => ("Result", "Итог"),
            CleanupResult => ("Cleanup result", "Результат очистки"),
            ResultSaveFailed => ("Save failed", "Сбой записи"),
            NeedsAdministrator => (
                "Administrator rights are needed to clean memory.",
                "Для очистки памяти нужны права администратора.",
            ),
            ElevationHint => (
                "Windows will ask for permission to clean memory.",
                "При запуске очистки Windows запросит разрешение.",
            ),
            Apply => ("Apply", "Применить"),
            EnableAutostart => ("Enable Windows autostart", "Включить автозапуск"),
            DisableAutostart => ("Disable Windows autostart", "Выключить автозапуск"),
            AutostartConflict => ("Autostart path conflict", "Конфликт пути автозапуска"),
            AutostartUnavailable => ("Autostart unavailable", "Автозапуск недоступен"),
            AutostartImmediate => ("Autostart updates immediately", "Автозапуск меняется сразу"),
            AutostartChanged => (
                "Autostart changed. Check its current setting.",
                "Состояние автозапуска изменилось. Проверьте настройку.",
            ),
            AutostartUpdated => ("Windows autostart updated.", "Автозапуск обновлён."),
            AutostartFailed => ("Cannot change Windows autostart", "Не удалось изменить автозапуск"),
            SettingsSaved => ("Settings saved.", "Настройки сохранены."),
            AutoOptIn => (
                "Saved. Automatic cleanup requires administrator rights and --enable-preview-auto.",
                "Сохранено. Для автоочистки нужны права администратора и --enable-preview-auto.",
            ),
            RequestingElevation => ("Requesting permission…", "Запрос прав…"),
            Cleaning => ("Cleaning memory…", "Очистка памяти…"),
            CleanupLocked => (
                "Cleanup is busy in another process.",
                "Другой процесс уже очищает память.",
            ),
            CheckCleanupAccess => (
                "Check the Windows token and cleanup lock.",
                "Проверьте права в Windows и блокировку очистки.",
            ),
            CleanupUnavailable => (
                "Cleanup is unavailable in this session. Check the profile and restart Mem Reduct.",
                "Очистка недоступна. Проверьте профиль и перезапустите Mem Reduct.",
            ),
            CleanupMenuFailed => ("Cannot open the cleanup menu", "Не удалось открыть меню очистки"),
            CleanupHistoryReadFailed => ("Cannot read cleanup history", "Не удалось прочитать историю очистки"),
            CleanupHistoryWriteFailed => ("Cleanup history could not be saved", "Не удалось сохранить историю очистки"),
            CleanupLogWriteFailed => ("Cleanup log could not be written", "Не удалось записать журнал очистки"),
            Logs => ("Logs", "Журналы"),
            DiagnosticLogging => (
                "Record detailed diagnostics (up to 1 MiB)",
                "Вести подробный журнал диагностики (до 1 МиБ)",
            ),
            DiagnosticPath => ("Diagnostic log path", "Путь к журналу диагностики"),
            DiagnosticWriteFailed => ("Could not write the diagnostic log", "Не удалось записать журнал диагностики"),
            DiagnosticFull => (
                "The 1 MiB limit was reached. Move the diagnostic log",
                "Достигнут предел 1 МиБ. Перенесите журнал диагностики",
            ),
            ElevationCancelled => ("The elevation request was cancelled.", "Запуск от имени администратора отменён."),
            ElevationFailed => ("Cannot start Mem Reduct as administrator", "Не удалось запустить Mem Reduct от имени администратора"),
            ManualStartFailed => ("Cannot start cleanup", "Не удалось запустить очистку."),
            AutoStartFailed => ("Cannot start automatic cleanup", "Не удалось запустить автоочистку."),
            ThreadStartFailed => ("The worker thread could not be created.", "Не удалось создать рабочий поток."),
            MemoryAreas => ("Memory areas", "Области памяти"),
            CleanupRules => ("Cleanup rules", "Правила очистки"),
            CleanupPause => (
                "During this operation, Windows may stop responding for about a minute.",
                "Во время этой операции Windows может не отвечать около минуты.",
            ),
            RestartCleanup => (
                "Cleanup blocked. Restart Mem Reduct to restore access.",
                "Очистка заблокирована. Перезапустите Mem Reduct.",
            ),
        };
        if labels.language() == "Русский" { russian } else { english }
    }

    pub(crate) fn with_error(self, labels: &Labels, error: impl fmt::Display) -> String {
        let message = self.get(labels);
        if labels.language() == "Русский" {
            format!("{message} ({error}).")
        } else {
            format!("{message}: {error}")
        }
    }

    pub(crate) fn append_error(self, labels: &Labels, text: &mut String, error: impl fmt::Display) {
        text.push_str(&format!(" {} ({error}).", self.get(labels)));
    }
}

impl Labels {
    /// Built-in English labels (`language() == "English"`, selection
    /// `EnglishDefault`).
    #[must_use]
    pub fn english() -> Self {
        Self::english_with(LanguageSelection::EnglishDefault)
    }

    fn english_with(selection: LanguageSelection) -> Self {
        let strings = std::array::from_fn(|index| {
            english_string(STRING_ID_FIRST + index as u16).map(str::to_owned)
        });
        Self {
            language: ENGLISH.to_owned(),
            selection,
            localized_count: 0,
            strings,
            #[cfg(feature = "gui")]
            threshold_localized: [false; 2],
        }
    }

    fn from_section(language: &LanguageStrings, selection: LanguageSelection) -> Self {
        // Both the label table and the catalog iterate in ascending ID order.
        let mut localized = language
            .entries
            .iter()
            .filter(|(id, range)| {
                (STRING_ID_FIRST..=STRING_ID_LAST).contains(id) && !range.is_empty()
            })
            .peekable();
        let mut localized_count = 0;
        let strings = std::array::from_fn(|index| {
            let id = STRING_ID_FIRST + index as u16;
            localized
                .next_if(|(key, _)| *key == id)
                .map(|(_, range)| {
                    localized_count += 1;
                    &language.text[range.clone()]
                })
                .or_else(|| preview_region_translation(&language.name, id))
                .or_else(|| english_string(id))
                .map(str::to_owned)
        });
        Self {
            language: language.name.clone(),
            selection,
            localized_count,
            strings,
            #[cfg(feature = "gui")]
            threshold_localized: [
                language.get(ids::IDS_TRAY_POPUP_2).is_some(),
                language.get(ids::IDS_AUTOREDUCTENABLE_CHK).is_some(),
            ],
        }
    }

    /// Canonical name of the chosen language: a trimmed `.lng` section name,
    /// or [`ENGLISH`] for any English selection/fallback.
    #[must_use]
    pub fn language(&self) -> &str {
        &self.language
    }

    /// How the language was selected (evidence for tests/diagnostics).
    #[must_use]
    pub fn selection(&self) -> LanguageSelection {
        self.selection
    }

    /// Number of non-empty translations in `1..=98` contributed by the chosen
    /// `.lng` section. For built-in English and unknown-language fallback it
    /// is 0. Full locales report 92 in the current file; incomplete locales
    /// report less and the remaining IDs are English.
    #[must_use]
    pub fn localized_count(&self) -> usize {
        self.localized_count
    }

    /// The label for a C `IDS_*` ID, or `None` for an unknown ID or one of
    /// the six legacy IDs 45..=50.
    #[must_use]
    pub fn get(&self, id: u16) -> Option<&str> {
        let index = usize::from(id.checked_sub(STRING_ID_FIRST)?);
        self.strings.get(index)?.as_deref()
    }

    /// Convenience accessor that treats a missing label as `""` (never
    /// panics, never returns an empty string for existing English IDs).
    #[must_use]
    pub fn text(&self, id: u16) -> &str {
        self.get(id).unwrap_or("")
    }

    /// The scheduler uses >=. Keep the menu, accessible edit name and visible
    /// threshold consistent. Only replace exact labels in the original catalog.
    #[cfg(feature = "gui")]
    pub(crate) fn threshold_label(&self, id: u16) -> &str {
        let raw = self.text(id);
        let [has_menu, has_field] = self.threshold_localized;
        let source = match id {
            ids::IDS_TRAY_POPUP_2 if !has_menu => ENGLISH,
            ids::IDS_AUTOREDUCTENABLE_CHK if !has_field => ENGLISH,
            _ => self.language(),
        };
        let (menu, field, title, caption) = match source {
            "English" => ("Clean when above", "Clean when above: (%)",
                "Clean at or above", "Clean at or above: (%)"),
            "العربية" => ("نظف عندما يكون أكبر من", "تنظيف عندما تكون أكبر من: (٪)",
                "تنظيف عند بلوغ النسبة", "تنظيف عند بلوغ النسبة: (٪)"),
            "Български" => ("Почистване над", "Почистване над: (%)",
                "Почистване от", "Почистване от: (%)"),
            "Català" => ("Netejar per sobre de", "Netejar per sobre de: (%)",
                "Neteja a partir de", "Neteja a partir de: (%)"),
            "中文（繁體）" => ("清理 當超過(%)", "清理 當超過：(%)",
                "用量達到門檻時清理", "用量達到門檻時清理: (%)"),
            "Čeština" => ("Vyčistit, pokud je větší než", "Vyčistit, když je více než: (%)",
                "Vyčistit při dosažení", "Vyčistit při dosažení: (%)"),
            "Nederlands" => ("Schoon boven de", "Schoon het geheugen boven de: (%)",
                "Opschonen vanaf", "Opschonen vanaf: (%)"),
            "Français" => ("Nettoyer lorsque supérieur à", "Nettoyer lorsque supérieur à : (%)",
                "Nettoyer à partir de", "Nettoyer à partir de: (%)"),
            "Deutsch" => ("Bereinigen, wenn übervoll", "Säubern, wenn über: (%)",
                "Bereinigen ab", "Bereinigen ab: (%)"),
            "עברית" => ("נקה כשהזיכרון מעל", "(%) :נקה כאשר מלא",
                "ניקוי החל מ־", "ניקוי החל מ־: (%)"),
            "Bahasa Indonesia" => ("Bersihkan ketika lewati...", "Bersihkan ketika diatas (%)",
                "Bersihkan mulai dari", "Bersihkan mulai dari: (%)"),
            "Italiano" => ("Pulisci quando è superiore al", "Pulisci quando è superiore al: (%)",
                "Pulisci a partire da", "Pulisci a partire da: (%)"),
            "日本語" => ("自動クリーンアップ (上限到達)", "自動クリーンアップ (上限超過): (%)",
                "自動クリーンアップ (上限到達)", "自動クリーンアップ (上限到達): (%)"),
            "Polski" => ("Czyść Kiedy przekroczy", "Czyść gdy powyżej: (%)",
                "Czyść po osiągnięciu", "Czyść po osiągnięciu: (%)"),
            "Português do Brasil" => ("Limpar acima de", "Limpar quando acima de: (%)",
                "Limpar a partir de", "Limpar a partir de: (%)"),
            "Português" => ("Limpar quando superior a", "Limpar quando superior a: (%)",
                "Limpar a partir de", "Limpar a partir de: (%)"),
            "Română" => ("Curata cand este peste", "Curata cand este peste: (%)",
                "Curățare de la", "Curățare de la: (%)"),
            "Русский" => ("Очистка при заполнении", "Очистка при заполнении: (%)",
                "Очистка при загрузке от", "Очистка при загрузке от: (%)"),
            "Српски (ћирилица)" => ("Очисти када пребаци", "Очисти када пребаци: (%)",
                "Очисти када достигне", "Очисти када достигне: (%)"),
            "Srpski (latinica)" => ("Očisti kada prebaci", "Očisti kada prebaci: (%)",
                "Očisti kada dostigne", "Očisti kada dostigne: (%)"),
            "Slovenčina" => ("Vyčistiť ak je väčšie ako", "Vyčistiť pri viac ako: (%)",
                "Vyčistiť pri dosiahnutí", "Vyčistiť pri dosiahnutí: (%)"),
            "Español" => ("Limpiar por encima de", "Limpiar cuando sobrepase: (%)",
                "Limpiar a partir de", "Limpiar a partir de: (%)"),
            "Svenska" => ("Rensa vid mer än", "Rensa vid mer än: (%)",
                "Rensa från och med", "Rensa från och med: (%)"),
            "Türkçe" => ("Yukarıdayken temizle", "Şu oranın üzerine çıktığında temizle: (%)",
                "Bu orana ulaşınca temizle", "Bu orana ulaşınca temizle: (%)"),
            "Українська" => ("Очищення при заповненні", "Очищення при заповненні: (%)",
                "Очищення за навантаження від", "Очищення за навантаження від: (%)"),
            _ => return raw,
        };
        match id {
            ids::IDS_TRAY_POPUP_2 if raw == menu => title,
            ids::IDS_AUTOREDUCTENABLE_CHK if raw == field => caption,
            _ => raw,
        }
    }

    /// The dashboard and tray report the on-disk paging file, separately from
    /// system commit. A number of the original labels refer to virtual memory
    /// in general. Correct only the known strings, keeping custom translations
    /// and the underlying C catalog intact.
    #[cfg(any(feature = "gui", test))]
    pub(crate) fn pagefile_title(&self) -> &str {
        match (self.language(), self.text(ids::IDS_GROUP_2)) {
            ("English", "Pagefile") => "Pagefile on disk",
            ("Русский", "Файл подкачки") => "Файл подкачки на диске",
            ("العربية", "الذاكرة الظاهرية") => "ملف ترحيل الصفحات",
            ("Български", "Виртуална памет") => "Файл за виртуална памет",
            ("Català", "Memoria virtual") => "Fitxer de paginació",
            ("中文（简体）", "虚拟内存") => "分页文件",
            ("中文（繁體）", "虛擬記憶體") => "分頁檔",
            ("Čeština", "Virtuální paměť") => "Stránkovací soubor",
            ("Nederlands", "Virtueel gehugen") => "Wisselbestand",
            ("Français", "Mémoire virtuelle") => "Fichier d’échange",
            ("Deutsch", "Ausgelagerte Dateien") => "Auslagerungsdatei",
            ("עברית", "זיכרון וירטואלי") => "קובץ החלפה",
            ("日本語", "仮想メモリ") => "ページ ファイル",
            ("Қазақша", "Виртуалды жады") => "Беттеу файлы",
            ("한국어", "가상 메모리") => "페이징 파일",
            ("Română", "Memorie virtuala") => "Fișier de paginare",
            ("Српски (ћирилица)", "Виртуална меморија") => "Датотека страничења",
            ("Srpski (latinica)", "Virtualna memorija") => "Datoteka straničenja",
            ("Slovenčina", "Virtuálna pamäť") => "Stránkovací súbor",
            ("Español", "Memoria virtual (paginada)") => "Archivo de paginación",
            ("Tiếng Việt", "Pagefile") => "Pagefile on disk",
            (_, label) => label,
        }
    }

    /// The measured value comes from the system cache, not a process working
    /// set, reserved memory or all memory used by Windows.
    #[cfg(any(feature = "gui", test))]
    pub(crate) fn cache_title(&self) -> &str {
        match (self.language(), self.text(ids::IDS_GROUP_3)) {
            ("English", "System working set") => "System cache",
            ("Български", "Работен пакет на системата") => "Системен кеш",
            ("Català", "Conjunt de treball del sistema") => "Memòria cau del sistema",
            ("中文（简体）", "系统工作集") => "系统缓存",
            ("中文（繁體）", "系統工作集") => "系統快取",
            ("Čeština", "Systémová pracovní sada") => "Systémová mezipaměť",
            ("Nederlands", "Systeem werkset") => "Systeemcache",
            ("Deutsch", "Systemreserviert") => "Systemcache",
            ("Magyar", "A Rendszer által használt") => "Rendszergyorsítótár",
            ("Bahasa Indonesia", "System Working Set") => "Cache sistem",
            ("日本語", "システム ワーキング セット") => "システム キャッシュ",
            ("한국어", "시스템 작업 집합") => "시스템 캐시",
            ("فارسی", "تنظیمات درحال کارکرد سیستم") => "حافظهٔ نهان سیستم",
            ("Polski", "Praca systemu") => "Pamięć podręczna systemu",
            ("Português do Brasil", "Conjunto de trabalho do sistema") => "Cache do sistema",
            ("Română", "System working set") => "Cache de sistem",
            ("Српски (ћирилица)", "Системски радни сет") => "Системска кеш меморија",
            ("Srpski (latinica)", "Sistemski radni set") => "Sistemska keš memorija",
            ("Slovenčina", "Pracovná súprava systému") => "Systémová vyrovnávacia pamäť",
            ("Svenska", "Systemarbetsminne") => "Systemcache",
            ("Türkçe", "Sistem çalışma kümesi") => "Sistem önbelleği",
            ("Tiếng Việt", "System working set") => "System cache",
            (_, label) => label,
        }
    }
}

fn preview_region_translation(language: &str, id: u16) -> Option<&'static str> {
    if language != "Русский" {
        return None;
    }
    Some(match id {
        ids::IDS_MEMREGION_WORKINGSET => "Рабочие наборы процессов",
        ids::IDS_MEMREGION_SYSTEMFILECACHE => "Системный файловый кэш",
        ids::IDS_MEMREGION_MODIFIEDFILECACHE => "Кэш изменённых файлов",
        ids::IDS_MEMREGION_MODIFIEDLIST => "Изменённые страницы",
        ids::IDS_MEMREGION_STANDBYLIST => "Список ожидания",
        ids::IDS_MEMREGION_STANDBYLISTPRIORITY0 => "Список ожидания с приоритетом 0",
        ids::IDS_MEMREGION_REGISTRYCACHE => "Кэш реестра",
        ids::IDS_MEMREGION_COMBINEMEMORYLISTS => "Объединение страниц памяти",
        _ => return None,
    })
}

/// `true` iff `template` contains exactly one unescaped `%s` and every other
/// `%` is a `%%` escape. Any other conversion (`%d`, `%n`, `%1$s`, `%S`,
/// trailing `%`) makes the template unsafe. Mirrors
/// `mr_status_template_is_safe` in `src/core.c`.
#[must_use]
pub fn is_safe_status_template(template: &str) -> bool {
    let mut count = 0usize;
    let mut chars = template.chars();
    while let Some(ch) = chars.next() {
        if ch != '%' {
            continue;
        }
        match chars.next() {
            Some('%') => {}
            Some('s') => count += 1,
            _ => return false,
        }
    }
    count == 1
}

/// Render a status template without printf/`format!`: the single `%s`
/// becomes `value` literally, `%%` becomes `%`. Returns `None` if the
/// template is not safe. Percent signs in `value` are never reinterpreted.
/// There is no fixed output buffer limit (the C version has a 512 WCHAR
/// buffer; a longer safe template is rendered in full here).
#[must_use]
pub fn render_status_template(template: &str, value: &str) -> Option<String> {
    if !is_safe_status_template(template) {
        return None;
    }
    let mut output = String::with_capacity(template.len() + value.len());
    let mut chars = template.chars();
    while let Some(ch) = chars.next() {
        if ch != '%' {
            output.push(ch);
            continue;
        }
        match chars.next() {
            Some('%') => output.push('%'),
            Some('s') => output.push_str(value),
            // Unreachable after the safety check; keep the function total.
            _ => return None,
        }
    }
    Some(output)
}

/// Format the localized cleanup status using `labels` for
/// `IDS_STATUS_CLEANED`.
///
/// If the localized template is missing or unsafe (for example the Arabic
/// string in the current file has no ASCII `%s`), the English
/// [`STATUS_FALLBACK_TEMPLATE`] is used. If even that failed, the raw value
/// is returned. No localized text is ever passed to `format!`/printf.
#[must_use]
pub fn format_status(labels: &Labels, value: &str) -> String {
    if let Some(rendered) = labels
        .get(ids::IDS_STATUS_CLEANED)
        .and_then(|template| render_status_template(template, value))
    {
        return rendered;
    }
    render_status_template(STATUS_FALLBACK_TEMPLATE, value).unwrap_or_else(|| value.to_owned())
}

/// Longest valid UTF-8 prefix of `text` whose UTF-16 encoding is at most
/// `max_units` code units. Characters are added whole, so a surrogate pair
/// (a non-BMP character, 2 units) is never split: if it does not fit, it is
/// dropped. The result is always a valid `&str` (and therefore valid UTF-16).
///
/// This counts UTF-16 code units, not Unicode scalar values or grapheme
/// clusters: a combining sequence or ZWJ emoji may be cut between its parts.
#[must_use]
pub fn utf16_prefix(text: &str, max_units: usize) -> &str {
    let mut used = 0usize;
    for (index, ch) in text.char_indices() {
        let units = ch.len_utf16();
        if used + units > max_units {
            return &text[..index];
        }
        used += units;
    }
    text
}

/// [`utf16_prefix`] with the tooltip limit 127. The returned text still has
/// to be encoded; use [`tooltip_units`] for the shell payload.
#[must_use]
pub fn truncate_tooltip(text: &str) -> &str {
    utf16_prefix(text, TOOLTIP_MAX_UTF16_UNITS)
}

/// UTF-16 code units of a tooltip payload: at most 127 units, **without** a
/// terminating NUL (the host appends the NUL when copying into
/// `NOTIFYICONDATAW.szTip`). Never splits a surrogate pair.
#[must_use]
pub fn tooltip_units(text: &str) -> Vec<u16> {
    truncate_tooltip(text).encode_utf16().collect()
}

/// Path of the language file next to the executable
/// (`_r_app_getlocalepath`): `<exe_dir>\memreduct.lng`.
#[must_use]
pub fn locale_path(exe_dir: impl AsRef<Path>) -> PathBuf {
    exe_dir.as_ref().join(LOCALE_FILE_NAME)
}

/// Default `AutoreductValue` (`src/main.h:24`).
pub const DEFAULT_AUTOREDUCT_VALUE: u8 = 90;
/// Default `AutoreductIntervalValue` (`src/main.h:25`), minutes.
pub const DEFAULT_AUTOREDUCT_INTERVAL_VALUE: u16 = 30;
/// Default `TrayLevelWarning` (`src/main.h:31`).
pub const DEFAULT_TRAY_LEVEL_WARNING: u8 = 70;
/// Default `TrayLevelDanger` (`src/main.h:30`).
pub const DEFAULT_TRAY_LEVEL_DANGER: u8 = 90;
/// Default `CheckUpdatesPeriod`, hours (`APP_UPDATE_PERIOD`; 0 disables).
pub const DEFAULT_CHECK_UPDATES_PERIOD: u32 = 6;

/// Action of a tray click (`TrayActionDc` / `TrayActionMc`). Values match
/// the C combobox params 0..=2 and [`ids::IDS_TRAY_ACTION_1`]..=
/// [`ids::IDS_TRAY_ACTION_3`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum TrayAction {
    /// Show/Hide the main window (C 0; `IDS_TRAY_ACTION_1`).
    ShowHide = 0,
    /// Clean memory (C 1; `IDS_TRAY_ACTION_2`).
    Clean = 1,
    /// Open Task Manager (C 2; `IDS_TRAY_ACTION_3`).
    TaskManager = 2,
}

impl TrayAction {
    /// Parse a raw C setting value. C does not validate this key; G2 treats
    /// any value outside 0..=2 as invalid (the caller keeps the default).
    #[must_use]
    pub fn from_raw(raw: u32) -> Option<Self> {
        match raw {
            0 => Some(Self::ShowHide),
            1 => Some(Self::Clean),
            2 => Some(Self::TaskManager),
            _ => None,
        }
    }

    /// The matching localized label ID (`IDS_TRAY_ACTION_1..3`).
    #[must_use]
    pub fn label_id(self) -> u16 {
        ids::IDS_TRAY_ACTION_1 + self as u16
    }
}

/// A tray font in the C profile format, independent of the current DPI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayFont {
    pub face: String,
    pub points: u32,
    pub weight: u32,
}

impl TrayFont {
    pub fn from_profile(value: &str) -> Option<Self> {
        let (face, metrics) = value.split_once(';')?;
        let (points, weight) = metrics.split_once(';')?;
        let face = face.trim();
        let points = points.trim().parse().ok()?;
        let weight = weight.trim().parse().ok()?;
        if face.is_empty()
            || face.encode_utf16().count() > 31
            || face.contains(['\r', '\n', '\0'])
            || !(1..=99).contains(&points)
            || weight > 1000
        {
            return None;
        }
        Some(Self { face: face.to_owned(), points, weight })
    }

    pub fn profile_value(&self) -> String {
        format!("{};{};{}", self.face, self.points, self.weight)
    }

    pub fn to_icon_font(&self, dpi: u32) -> crate::g2_icon::FontKey {
        let height = (u64::from(self.points) * u64::from(dpi) + 36) / 72;
        crate::g2_icon::FontKey {
            face: self.face.clone(),
            height: -(height.clamp(1, i32::MAX as u64) as i32),
            weight: self.weight,
        }
    }
}

/// C HOTKEY_CLASS encoding of Ctrl+F1.
pub const DEFAULT_HOTKEY_CLEAN: u16 = 0x0270;

/// Rust preview only. Independent of the legacy cleanup-results log.
pub(crate) const KEY_DIAGNOSTIC_LOGGING: &str = "DiagnosticLogging";

/// Typed G2 settings snapshot.
///
/// Only keys needed by the G2 slice are represented. Each field is already
/// clamped to its C range; no raw string and no status is stored.
///
/// | field | key in `[memreduct]` | default | normalization |
/// |---|---|---|---|
/// | `language` | `Language` | `None` (→ English) | trimmed; empty → `None` |
/// | `autoreduct_enable` | `AutoreductEnable` | `false` | bool |
/// | `autoreduct_value` | `AutoreductValue` | 90 | clamp 0..=100, percent |
/// | `autoreduct_interval_enable` | `AutoreductIntervalEnable` | `false` | bool |
/// | `autoreduct_interval_value` | `AutoreductIntervalValue` | 30 | clamp 1..=1440, minutes |
/// | `always_on_top` | `AlwaysOnTop` | `false` | bool |
/// | `is_start_minimized` | `IsStartMinimized` | `false` | bool |
/// | `is_show_reduct_confirmation` | `IsShowReductConfirmation` | `false` | bool |
/// | `is_notifications_sound` | `IsNotificationsSound` | `true` | bool |
/// | `balloon_clean_results` | `BalloonCleanResults` | `false` | bool |
/// | `log_clean_results` | `LogCleanResults` | `false` | bool |
/// | `diagnostic_logging` | `DiagnosticLogging` (Rust only) | `false` | explicit 1/0 or true/false |
/// | `tray_level_warning` | `TrayLevelWarning` | 70 | clamp 0..=100, percent |
/// | `tray_level_danger` | `TrayLevelDanger` | 90 | clamp 0..=100, percent |
/// | `tray_action_dc` | `TrayActionDc` | `ShowHide` | 0..=2, invalid keeps default |
/// | `tray_action_mc` | `TrayActionMc` | `Clean` | 0..=2, invalid keeps default |
/// | `check_updates_period` | `CheckUpdatesPeriod` | 6 | hours; 0 disables; no upper clamp |
///
/// `AutoreductIntervalValue` (auto-clean interval in **minutes**) and
/// `CheckUpdatesPeriod` (update-check period in **hours**) are separate
/// concepts and separate fields. `check_updates_period` is retained for INI
/// parity; the updater itself is outside this G2 slice. The UI refresh
/// cadence in `reports/g2-ui-design.md` is not an INI setting and is not
/// represented here.
///
/// Rust Desktop makes manual confirmation and result notifications opt-in.
/// Explicit profile values still take precedence. Windows handles elevation
/// independently of the application's confirmation setting.
///
/// The cleanup mask preserves unknown bits and shares its profile parser with
/// [`crate::config::ConfigRead`]. Hotkeys use the C HOTKEY_CLASS encoding.
/// Tray colors use Win32 COLORREF and the font uses the C profile format.
///
/// [`G2Settings::from_pairs`] is a pure value parser, not an INI reader: the
/// caller supplies `(key, value)` pairs (keys case-insensitive, values
/// trimmed). Absent, empty or invalid values leave the current value (the
/// default when constructing). This is a deliberate G2 safety choice and
/// differs from C for a present malformed numeric, where
/// `_r_config_getulong` yields 0 before clamping. A valid out-of-range
/// number is clamped for the four C-clamped fields, as in C.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct G2Settings {
    pub language: Option<String>,
    pub autoreduct_enable: bool,
    pub autoreduct_value: u8,
    pub autoreduct_interval_enable: bool,
    pub autoreduct_interval_value: u16,
    pub always_on_top: bool,
    pub is_start_minimized: bool,
    pub is_show_reduct_confirmation: bool,
    pub is_notifications_sound: bool,
    pub balloon_clean_results: bool,
    pub log_clean_results: bool,
    pub diagnostic_logging: bool,
    pub tray_level_warning: u8,
    pub tray_level_danger: u8,
    pub tray_action_dc: TrayAction,
    pub tray_action_mc: TrayAction,
    pub check_updates_period: u32,
    pub reduct_mask: u32,
    pub allow_standby_list_cleanup: bool,
    pub hotkey_clean_enable: bool,
    pub hotkey_clean_value: u16,
    pub tray_use_transparency: bool,
    pub tray_show_border: bool,
    pub tray_round_corners: bool,
    pub tray_change_bg: bool,
    pub tray_use_antialiasing: bool,
    pub tray_color_text: u32,
    pub tray_color_bg: u32,
    pub tray_color_warning: u32,
    pub tray_color_danger: u32,
    pub tray_font: Option<TrayFont>,
}

impl Default for G2Settings {
    fn default() -> Self {
        Self {
            language: None,
            autoreduct_enable: false,
            autoreduct_value: DEFAULT_AUTOREDUCT_VALUE,
            autoreduct_interval_enable: false,
            autoreduct_interval_value: DEFAULT_AUTOREDUCT_INTERVAL_VALUE,
            always_on_top: false,
            is_start_minimized: false,
            is_show_reduct_confirmation: false,
            is_notifications_sound: true,
            balloon_clean_results: false,
            log_clean_results: false,
            diagnostic_logging: false,
            tray_level_warning: DEFAULT_TRAY_LEVEL_WARNING,
            tray_level_danger: DEFAULT_TRAY_LEVEL_DANGER,
            tray_action_dc: TrayAction::ShowHide,
            tray_action_mc: TrayAction::Clean,
            check_updates_period: DEFAULT_CHECK_UPDATES_PERIOD,
            reduct_mask: crate::mask::DEFAULT,
            allow_standby_list_cleanup: false,
            hotkey_clean_enable: false,
            hotkey_clean_value: DEFAULT_HOTKEY_CLEAN,
            tray_use_transparency: false,
            tray_show_border: false,
            tray_round_corners: false,
            tray_change_bg: true,
            tray_use_antialiasing: false,
            tray_color_text: crate::g2_icon::TRAY_COLOR_TEXT,
            tray_color_bg: crate::g2_icon::TRAY_COLOR_BG,
            tray_color_warning: crate::g2_icon::TRAY_COLOR_WARNING,
            tray_color_danger: crate::g2_icon::TRAY_COLOR_DANGER,
            tray_font: None,
        }
    }
}

impl G2Settings {
    /// Build settings from default values plus decoded `(key, value)` pairs.
    /// See the type-level documentation for the exact policy.
    #[must_use]
    pub fn from_pairs<I, K, V>(pairs: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<str>,
        V: AsRef<str>,
    {
        let mut settings = Self::default();
        settings.apply_pairs(pairs);
        settings
    }

    /// Apply `(key, value)` pairs on top of the current values. Unknown keys
    /// and invalid/empty values are ignored. Keys are ASCII
    /// case-insensitive; keys and values use the shared INI whitespace rules.
    pub fn apply_pairs<I, K, V>(&mut self, pairs: I)
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<str>,
        V: AsRef<str>,
    {
        for (key, value) in pairs {
            let key = crate::config::trim_profile_whitespace(key.as_ref());
            let value = crate::config::trim_profile_whitespace(value.as_ref());
            if value.is_empty() {
                if key.eq_ignore_ascii_case("Language") {
                    self.language = None;
                } else if key.eq_ignore_ascii_case("TrayFont") {
                    self.tray_font = None;
                }
                continue;
            }
            if key.eq_ignore_ascii_case("Language") {
                self.language = Some(value.to_owned());
            } else if key.eq_ignore_ascii_case("AutoreductEnable") {
                if let Some(parsed) = parse_setting_bool(value) {
                    self.autoreduct_enable = parsed;
                }
            } else if key.eq_ignore_ascii_case("AutoreductValue") {
                if let Some(parsed) = parse_setting_uint(value) {
                    self.autoreduct_value = parsed.min(100) as u8;
                }
            } else if key.eq_ignore_ascii_case("AutoreductIntervalEnable") {
                if let Some(parsed) = parse_setting_bool(value) {
                    self.autoreduct_interval_enable = parsed;
                }
            } else if key.eq_ignore_ascii_case("AutoreductIntervalValue") {
                if let Some(parsed) = parse_setting_uint(value) {
                    self.autoreduct_interval_value = parsed.clamp(1, 1_440) as u16;
                }
            } else if key.eq_ignore_ascii_case("AlwaysOnTop") {
                if let Some(parsed) = parse_setting_bool(value) {
                    self.always_on_top = parsed;
                }
            } else if key.eq_ignore_ascii_case("IsStartMinimized") {
                if let Some(parsed) = parse_setting_bool(value) {
                    self.is_start_minimized = parsed;
                }
            } else if key.eq_ignore_ascii_case("IsShowReductConfirmation") {
                if let Some(parsed) = parse_setting_bool(value) {
                    self.is_show_reduct_confirmation = parsed;
                }
            } else if key.eq_ignore_ascii_case("IsNotificationsSound") {
                if let Some(parsed) = parse_setting_bool(value) {
                    self.is_notifications_sound = parsed;
                }
            } else if key.eq_ignore_ascii_case("BalloonCleanResults") {
                if let Some(parsed) = parse_setting_bool(value) {
                    self.balloon_clean_results = parsed;
                }
            } else if key.eq_ignore_ascii_case("LogCleanResults") {
                if let Some(parsed) = parse_setting_bool(value) {
                    self.log_clean_results = parsed;
                }
            } else if key.eq_ignore_ascii_case(KEY_DIAGNOSTIC_LOGGING) {
                // Require an explicit opt-in rather than treating every
                // nonzero integer as permission to write diagnostics.
                if value == "1" || value.eq_ignore_ascii_case("true") {
                    self.diagnostic_logging = true;
                } else if value == "0" || value.eq_ignore_ascii_case("false") {
                    self.diagnostic_logging = false;
                }
            } else if key.eq_ignore_ascii_case("TrayLevelWarning") {
                if let Some(parsed) = parse_setting_uint(value) {
                    self.tray_level_warning = parsed.min(100) as u8;
                }
            } else if key.eq_ignore_ascii_case("TrayLevelDanger") {
                if let Some(parsed) = parse_setting_uint(value) {
                    self.tray_level_danger = parsed.min(100) as u8;
                }
            } else if key.eq_ignore_ascii_case("TrayActionDc") {
                if let Some(parsed) = parse_setting_uint(value).and_then(TrayAction::from_raw) {
                    self.tray_action_dc = parsed;
                }
            } else if key.eq_ignore_ascii_case("TrayActionMc") {
                if let Some(parsed) = parse_setting_uint(value).and_then(TrayAction::from_raw) {
                    self.tray_action_mc = parsed;
                }
            } else if key.eq_ignore_ascii_case("CheckUpdatesPeriod") {
                if let Some(parsed) = parse_setting_uint(value) {
                    self.check_updates_period = parsed;
                }
            } else if key.eq_ignore_ascii_case(crate::config::KEY_REDUCT_MASK2) {
                self.reduct_mask = crate::config::parse_c_ulong(value).unwrap_or(0);
            } else if key.eq_ignore_ascii_case(crate::config::KEY_ALLOW_STANDBY_LIST_CLEANUP) {
                self.allow_standby_list_cleanup = crate::config::parse_c_bool(value);
            } else if key.eq_ignore_ascii_case("HotkeyCleanEnable") {
                self.hotkey_clean_enable = crate::config::parse_c_bool(value);
            } else if key.eq_ignore_ascii_case("HotkeyClean") {
                self.hotkey_clean_value = crate::config::parse_c_ulong(value).unwrap_or(0) as u16;
            } else if key.eq_ignore_ascii_case("TrayUseTransparency") {
                self.tray_use_transparency = crate::config::parse_c_bool(value);
            } else if key.eq_ignore_ascii_case("TrayShowBorder") {
                self.tray_show_border = crate::config::parse_c_bool(value);
            } else if key.eq_ignore_ascii_case("TrayRoundCorners") {
                self.tray_round_corners = crate::config::parse_c_bool(value);
            } else if key.eq_ignore_ascii_case("TrayChangeBg") {
                self.tray_change_bg = crate::config::parse_c_bool(value);
            } else if key.eq_ignore_ascii_case("TrayUseAntialiasing") {
                self.tray_use_antialiasing = crate::config::parse_c_bool(value);
            } else if key.eq_ignore_ascii_case("TrayColorText") {
                self.tray_color_text = crate::config::parse_c_ulong(value).unwrap_or(0);
            } else if key.eq_ignore_ascii_case("TrayColorBg") {
                self.tray_color_bg = crate::config::parse_c_ulong(value).unwrap_or(0);
            } else if key.eq_ignore_ascii_case("TrayColorWarning") {
                self.tray_color_warning = crate::config::parse_c_ulong(value).unwrap_or(0);
            } else if key.eq_ignore_ascii_case("TrayColorDanger") {
                self.tray_color_danger = crate::config::parse_c_ulong(value).unwrap_or(0);
            } else if key.eq_ignore_ascii_case("TrayFont") {
                if let Some(parsed) = TrayFont::from_profile(value) {
                    self.tray_font = Some(parsed);
                }
            }
        }
    }
}

/// Optional `+`, decimal or `0x`/`0o`/`0b` prefix; no sign other than `+`.
/// Returns `None` for empty, negative, overflowing or otherwise malformed
/// text (which leaves the setting unchanged in [`G2Settings::apply_pairs`]).
fn parse_setting_uint(value: &str) -> Option<u32> {
    let value = value.strip_prefix('+').unwrap_or(value);
    let (radix, digits) = if let Some(digits) = value.strip_prefix("0x").or_else(|| value.strip_prefix("0X")) {
        (16, digits)
    } else if let Some(digits) = value.strip_prefix("0o").or_else(|| value.strip_prefix("0O")) {
        (8, digits)
    } else if let Some(digits) = value.strip_prefix("0b").or_else(|| value.strip_prefix("0B")) {
        (2, digits)
    } else {
        (10, value)
    };
    if digits.is_empty() {
        return None;
    }
    u32::from_str_radix(digits, radix).ok()
}

/// `true`/`false` (ASCII case-insensitive), or an unsigned integer where
/// zero is false and a non-zero value is true. C `_r_str_tolong` returns 0
/// for values above `LONG_MAX`, so those are false as well. Anything else is
/// invalid.
fn parse_setting_bool(value: &str) -> Option<bool> {
    if value.eq_ignore_ascii_case("true") {
        return Some(true);
    }
    if value.eq_ignore_ascii_case("false") {
        return Some(false);
    }
    parse_setting_uint(value).map(|number| number != 0 && number <= i32::MAX as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn real_lng_path() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("bin")
            .join(LOCALE_FILE_NAME)
    }

    fn real_catalog() -> LocaleCatalog {
        LocaleCatalog::load(&real_lng_path()).expect("repository bin/memreduct.lng must load")
    }

    #[cfg(all(windows, feature = "gui"))]
    #[test]
    fn preview_cleanup_errors_keep_history_and_log_diagnostics_literal() {
        let catalog = real_catalog();
        let error = "0x00000005 %s";
        for language in ["ru", "English", "Türkçe", "missing"] {
            let labels = catalog.select(Some(language));
            let read = PreviewText::CleanupHistoryReadFailed.with_error(&labels, error);
            let mut result = String::from("NTSTATUS 0xC0000022.");
            PreviewText::CleanupHistoryWriteFailed.append_error(&labels, &mut result, error);
            PreviewText::CleanupLogWriteFailed.append_error(&labels, &mut result, error);
            if language == "ru" {
                assert_eq!(read, "Не удалось прочитать историю очистки (0x00000005 %s).");
                assert_eq!(result, "NTSTATUS 0xC0000022. Не удалось сохранить историю очистки (0x00000005 %s). Не удалось записать журнал очистки (0x00000005 %s).");
            } else {
                assert_eq!(read, "Cannot read cleanup history: 0x00000005 %s");
                assert_eq!(result, "NTSTATUS 0xC0000022. Cleanup history could not be saved (0x00000005 %s). Cleanup log could not be written (0x00000005 %s).");
            }
        }
    }

    fn utf16le_with_bom(text: &str) -> Vec<u8> {
        let mut bytes = vec![0xFF, 0xFE];
        for unit in text.encode_utf16() {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        bytes
    }

    // ------------------------------------------------------------------
    // Real bin/memreduct.lng (read-only)
    // ------------------------------------------------------------------

    #[test]
    fn real_lng_has_30_trimmed_native_languages_and_aliases() {
        let catalog = real_catalog();
        let names: Vec<&str> = catalog.language_names().collect();
        assert_eq!(catalog.language_count(), 30);
        assert_eq!(names.len(), 30);
        assert_eq!(names.first().copied(), Some("العربية"));
        assert!(names.contains(&"日本語"), "the trailing space in [日本語 ] must be trimmed");
        assert!(!names.contains(&"English"), "English is built in, not a .lng section");
        assert!(names.iter().all(|name| *name == name.trim()));
        for alias in &LANGUAGE_ALIASES {
            assert!(names.contains(&alias.native), "alias for missing section {}", alias.native);
        }
        assert!(catalog.has_language("Русский"));
        assert!(!catalog.has_language("Russian"), "has_language is section-only; aliases live in select()");
    }

    #[test]
    fn real_lng_content_ids_match_the_english_table_exactly() {
        let catalog = real_catalog();
        for id in STRING_ID_FIRST..=STRING_ID_LAST {
            let has_translation = catalog
                .language_names()
                .any(|language| catalog.raw_string(language, id).is_some());
            assert_eq!(
                has_translation,
                english_string(id).is_some(),
                "translation/English presence differs for ID {id}"
            );
        }
        let missing: Vec<u16> = (STRING_ID_FIRST..=STRING_ID_LAST)
            .filter(|id| english_string(*id).is_none())
            .collect();
        assert_eq!(missing, vec![45, 46, 47, 48, 49, 50]);
        assert_eq!(
            (STRING_ID_FIRST..=STRING_ID_LAST)
                .filter(|id| english_string(*id).is_some())
                .count(),
            92
        );
    }

    #[test]
    fn real_lng_version_is_exposed_only_where_present() {
        let catalog = real_catalog();
        let version = catalog
            .language_version("Русский")
            .expect("Russian section carries key 000 in the current file");
        assert!(!version.is_empty());
        assert!(version.bytes().all(|byte| byte.is_ascii_digit()));
        assert_eq!(catalog.language_version("Deutsch"), None);
        assert_eq!(catalog.raw_string("Русский", LANGUAGE_VERSION_ID), Some(version));
        assert_eq!(catalog.raw_string("Русский", 0), Some(version));
    }

    #[test]
    fn real_lng_main_languages_resolve_and_incomplete_locales_use_english_per_id() {
        let catalog = real_catalog();

        let russian = catalog.select(Some("Русский"));
        assert_eq!(russian.language(), "Русский");
        assert_eq!(russian.selection(), LanguageSelection::NativeName);
        assert_eq!(russian.localized_count(), 84);
        assert_eq!(russian.get(ids::IDS_UPDATE_NO), Some("Нет доступных обновлений."));
        assert_eq!(russian.get(ids::IDS_CLEAN), Some("Очистить память"));
        assert_eq!(russian.get(ids::IDS_GROUP_1), Some("Физическая память"));
        assert_eq!(russian.get(ids::IDS_VIEW), Some("Вид"));
        assert_eq!(russian.get(ids::IDS_STATUS_CLEANED), Some("Очистка памяти выполнена с результатом %s."));

        let german = catalog.select(Some("Deutsch"));
        assert_eq!(german.selection(), LanguageSelection::NativeName);
        assert_eq!(german.localized_count(), 77);
        assert_eq!(german.get(ids::IDS_CLEAN), Some("Speicher reinigen"));
        assert_eq!(german.get(ids::IDS_VIEW), Some("View"), "086 is empty in German");
        assert_eq!(catalog.raw_string("Deutsch", ids::IDS_VIEW), None);
        assert_eq!(german.text(ids::IDS_VIEW), "View");

        let japanese = catalog.select(Some("日本語"));
        assert_eq!(japanese.selection(), LanguageSelection::NativeName);
        assert_eq!(japanese.get(ids::IDS_CLEAN), Some("メモリ クリーンアップ"));
        assert_eq!(japanese.get(ids::IDS_GROUP_1), Some("物理メモリ"));

        for full in ["Türkçe", "中文（简体）", "한국어"] {
            let labels = catalog.select(Some(full));
            assert_eq!(labels.localized_count(), 92, "{full} is a full locale");
            assert_eq!(
                (STRING_ID_FIRST..=STRING_ID_LAST)
                    .filter(|id| labels.get(*id).is_some())
                    .count(),
                92,
                "{full} must expose all 92 translatable IDs"
            );
        }
    }

    #[test]
    fn preview_readings_distinguish_pagefile_and_cache_without_changing_user_labels() {
        let catalog = real_catalog();
        let mut corrections = [0; 2];
        for language in catalog.language_names().chain([ENGLISH]) {
            let labels = catalog.select(Some(language));
            corrections[0] += usize::from(labels.pagefile_title() != labels.text(ids::IDS_GROUP_2));
            corrections[1] += usize::from(labels.cache_title() != labels.text(ids::IDS_GROUP_3));
            assert_ne!(labels.pagefile_title(), labels.cache_title());
            assert!(!labels.pagefile_title().is_empty() && !labels.cache_title().is_empty());
        }
        assert_eq!(corrections, [21, 22]);
        for (language, pagefile, cache) in [
            ("en", "Pagefile on disk", "System cache"),
            ("ru", "Файл подкачки на диске", "Системный кэш"),
            ("ro", "Fișier de paginare", "Cache de sistem"),
            ("ar", "ملف ترحيل الصفحات", "ذاكرة التخزين المؤقت للنظام"),
            ("tr", "Sayfa dosyası", "Sistem önbelleği"),
        ] {
            let labels = catalog.select(Some(language));
            assert_eq!(labels.pagefile_title(), pagefile);
            assert_eq!(labels.cache_title(), cache);
        }
        let custom = LocaleCatalog::parse("[Română]\n019=My pages\n020=My cache\n");
        let labels = custom.select(Some("ro"));
        assert_eq!(labels.pagefile_title(), "My pages");
        assert_eq!(labels.cache_title(), "My cache");
        assert_eq!(catalog.select(Some("ro")).text(ids::IDS_GROUP_2), "Memorie virtuala");
    }

    #[test]
    fn real_lng_aliases_resolve_native_english_names_and_codes() {
        let catalog = real_catalog();
        for alias in &LANGUAGE_ALIASES {
            let by_native = catalog.select(Some(alias.native));
            assert_eq!(by_native.language(), alias.native);
            assert_eq!(by_native.selection(), LanguageSelection::NativeName);

            let by_english = catalog.select(Some(alias.english));
            assert_eq!(by_english.language(), alias.native, "English name {}", alias.english);
            // Only "Bahasa Indonesia" is identical to its native section name.
            let expected = if alias.english == alias.native {
                LanguageSelection::NativeName
            } else {
                LanguageSelection::Alias
            };
            assert_eq!(by_english.selection(), expected, "English name {}", alias.english);

            let by_code = catalog.select(Some(alias.code));
            assert_eq!(by_code.language(), alias.native, "code {}", alias.code);
            assert_eq!(by_code.selection(), LanguageSelection::Alias, "code {}", alias.code);
        }

        let russian = catalog.select(Some("Russian"));
        assert_eq!(russian.language(), "Русский");
        assert_eq!(russian.get(ids::IDS_CLEAN), Some("Очистить память"));
        assert_eq!(catalog.select(Some("russian")).language(), "Русский");
        assert_eq!(catalog.select(Some("ru")).language(), "Русский");
        assert_eq!(catalog.select(Some("RU")).language(), "Русский");
        assert_eq!(catalog.select(Some("русский")).selection(), LanguageSelection::NativeName);
        assert_eq!(catalog.select(Some("РУССКИЙ")).language(), "Русский");
        assert_eq!(catalog.select(Some("zh-Hant")).language(), "中文（繁體）");
        assert_eq!(catalog.select(Some("pt-BR")).language(), "Português do Brasil");
        assert_eq!(catalog.select(Some("pt")).language(), "Português");
    }

    #[test]
    fn real_lng_english_requests_empty_requests_and_unknown_languages_fall_back() {
        let catalog = real_catalog();
        for request in ["English", "english", "EN", "en", "eng", "Eng"] {
            let labels = catalog.select(Some(request));
            assert_eq!(labels.language(), ENGLISH, "request {request}");
            assert_eq!(labels.selection(), LanguageSelection::EnglishRequested, "request {request}");
            assert_eq!(labels.localized_count(), 0);
            assert_eq!(labels.get(ids::IDS_CLEAN), Some("Clean memory"));
        }
        for request in [None, Some(""), Some("   "), Some("\t\r\n")] {
            let labels = catalog.select(request);
            assert_eq!(labels, Labels::english());
            assert_eq!(labels.language(), ENGLISH);
            assert_eq!(labels.selection(), LanguageSelection::EnglishDefault);
        }
        for request in ["Klingon", "xx", "Deutsch (old)", "русский язык"] {
            let labels = catalog.select(Some(request));
            assert_eq!(labels.language(), ENGLISH, "request {request}");
            assert_eq!(labels.selection(), LanguageSelection::EnglishFallback, "request {request}");
            assert_eq!(labels.localized_count(), 0);
            assert_eq!(labels.get(ids::IDS_CLEAN), Some("Clean memory"));
            assert_eq!(labels.get(ids::IDS_STATUS_CLEANED), Some(STATUS_FALLBACK_TEMPLATE));
        }
    }

    #[test]
    fn real_lng_legacy_and_unknown_ids_have_no_label() {
        let catalog = real_catalog();
        let russian = catalog.select(Some("Русский"));
        for id in 45..=50 {
            assert_eq!(english_string(id), None);
            assert_eq!(russian.get(id), None, "legacy ID {id}");
            assert_eq!(russian.text(id), "");
            assert_eq!(Labels::english().get(id), None);
            for language in catalog.language_names() {
                assert_eq!(catalog.raw_string(language, id), None, "{language} ID {id}");
            }
        }
        for id in [0, 99, 999, u16::MAX] {
            assert_eq!(russian.get(id), None);
            assert_eq!(russian.text(id), "");
            assert_eq!(english_string(id), None);
        }
    }

    #[test]
    fn real_lng_arabic_status_template_is_unsafe_and_falls_back_to_english() {
        let catalog = real_catalog();
        let arabic = catalog.select(Some("العربية"));
        let template = arabic.get(ids::IDS_STATUS_CLEANED).unwrap();
        assert_eq!(template, "تم تنظيف الذاكرة: تم تحرير٪ s.");
        assert!(!template.contains("%s"));
        assert!(!is_safe_status_template(template));
        assert_eq!(
            format_status(&arabic, "12 МБ"),
            "Memory was released with 12 МБ result."
        );

        let russian = catalog.select(Some("Русский"));
        assert_eq!(
            format_status(&russian, "12 МБ"),
            "Очистка памяти выполнена с результатом 12 МБ."
        );
        let turkish = catalog.select(Some("Türkçe"));
        assert_eq!(
            format_status(&turkish, "12 MB"),
            "Bellek, 12 MB sonucu ile serbest bırakıldı."
        );
        let english = Labels::english();
        assert_eq!(
            format_status(&english, "7 MB"),
            "Memory was released with 7 MB result."
        );
    }

    #[test]
    fn loading_the_real_lng_does_not_modify_it() {
        let path = real_lng_path();
        let before = fs::read(&path).expect("read repository .lng");
        let catalog = real_catalog();
        assert_eq!(catalog.language_count(), 30);
        let after = fs::read(&path).expect("read repository .lng again");
        assert_eq!(before, after, "LocaleCatalog::load must be read-only");
    }

    // ------------------------------------------------------------------
    // Synthetic parsing / language selection
    // ------------------------------------------------------------------

    #[test]
    fn parse_keeps_the_first_key_and_falls_back_for_empty_values() {
        let catalog = LocaleCatalog::parse(
            "[Test]\n017=First clean\n086=\n051=Clean above\n017=Second clean\n",
        );
        assert_eq!(catalog.language_count(), 1);
        assert_eq!(catalog.raw_string("Test", ids::IDS_CLEAN), Some("First clean"));
        assert_eq!(catalog.raw_string("Test", ids::IDS_VIEW), None);
        assert_eq!(catalog.raw_string("Test", ids::IDS_AUTOREDUCTENABLE_CHK), Some("Clean above"));

        let labels = catalog.select(Some("Test"));
        assert_eq!(labels.language(), "Test");
        assert_eq!(labels.selection(), LanguageSelection::NativeName);
        assert_eq!(labels.localized_count(), 2, "086 is empty and does not count");
        assert_eq!(labels.get(ids::IDS_CLEAN), Some("First clean"));
        assert_eq!(labels.get(ids::IDS_VIEW), Some("View"));
        assert_eq!(labels.get(ids::IDS_UPDATE_NO), Some("No updates available."));
    }

    #[cfg(feature = "gui")]
    #[test]
    fn threshold_wording_tracks_fallback_separately_for_each_id() {
        let menu = ids::IDS_TRAY_POPUP_2;
        let field = ids::IDS_AUTOREDUCTENABLE_CHK;
        let catalog = LocaleCatalog::parse(
            "[Русский]\n015=Clean when above\n[Test]\n015=\n051=Clean when above: (%)\n\
             [Custom]\n015=My rule\n051=\n[Other]\n051=My label\n",
        );
        let ru = catalog.select(Some("ru"));
        let test = catalog.select(Some("Test"));
        for labels in [&ru, &test] {
            assert_eq!(labels.text(menu), "Clean when above");
            assert_eq!(labels.text(field), "Clean when above: (%)");
        }
        assert_eq!(ru.threshold_label(menu), "Clean when above");
        assert_eq!(ru.threshold_label(field), "Clean at or above: (%)");
        assert_eq!(test.threshold_label(menu), "Clean at or above");
        assert_eq!(test.threshold_label(field), "Clean when above: (%)");
        let custom = catalog.select(Some("Custom"));
        assert_eq!(custom.threshold_label(menu), "My rule");
        assert_eq!(custom.threshold_label(field), "Clean at or above: (%)");
        let other = catalog.select(Some("Other"));
        assert_eq!(other.threshold_label(menu), "Clean at or above");
        assert_eq!(other.threshold_label(field), "My label");

        let shipped = real_catalog();
        for name in shipped.language_names() {
            let labels = shipped.select(Some(name));
            for id in [menu, field] {
                assert_eq!(Some(labels.text(id)), shipped.raw_string(name, id), "{name} {id}");
            }
        }
    }

    #[test]
    fn parse_merges_duplicate_sections_with_first_key_wins() {
        let catalog = LocaleCatalog::parse(
            "[Test]\n017=First\n[Test]\n017=Second\n002=Second section\n",
        );
        assert_eq!(catalog.language_count(), 1);
        let labels = catalog.select(Some("Test"));
        assert_eq!(labels.get(ids::IDS_CLEAN), Some("First"));
        assert_eq!(labels.get(ids::IDS_UPDATE_YES), Some("Second section"));
        assert_eq!(labels.localized_count(), 2);
    }

    #[test]
    fn unsorted_unicode_entries_keep_first_values_and_catalog_equality() {
        let catalog = LocaleCatalog::parse(
            "[Test]\n999=末尾🌎\n086=\n017=  Привет=мир  \n[Test]\n086=ignored\n000=42\n001=آغاز\n",
        );
        let sorted = LocaleCatalog::parse(
            "[Test]\n000=42\n001=آغاز\n017=  Привет=мир  \n086=\n999=末尾🌎\n",
        );
        assert_eq!(catalog, sorted);
        assert_eq!(catalog.language_version("Test"), Some("42"));
        assert_eq!(catalog.raw_string("Test", 1), Some("آغاز"));
        assert_eq!(catalog.raw_string("Test", 17), Some("  Привет=мир  "));
        assert_eq!(catalog.raw_string("Test", 86), None);
        assert_eq!(catalog.raw_string("Test", 999), Some("末尾🌎"));
        let labels = catalog.select(Some("Test"));
        assert_eq!(labels.localized_count(), 2);
        assert_eq!(labels.get(86), english_string(86));
        assert_eq!(labels.get(999), None);
    }

    #[test]
    fn parse_trims_sections_and_keys_but_keeps_value_text() {
        let catalog = LocaleCatalog::parse(
            "  ; comment\r\n[  Test Name  ]\r\n  017  =  spaced value  \r\n# hash comment\r\n",
        );
        assert_eq!(catalog.language_names().collect::<Vec<_>>(), vec!["Test Name"]);
        assert_eq!(catalog.raw_string("Test Name", ids::IDS_CLEAN), Some("  spaced value  "));
        assert_eq!(catalog.select(Some("Test Name")).get(ids::IDS_CLEAN), Some("  spaced value  "));
        assert_eq!(catalog.select(None).get(ids::IDS_CLEAN), Some("Clean memory"));
    }

    #[test]
    fn parse_ignores_malformed_lines_and_keys_before_a_section() {
        let catalog = LocaleCatalog::parse(
            "017=Before any section\n1=one digit\n[Test]\n0177=four digits\n-017=minus\nABC=letters\n099=extra\n017=valid\n017 no equals\n=== \n",
        );
        assert_eq!(catalog.language_count(), 1);
        assert_eq!(catalog.raw_string("Test", ids::IDS_CLEAN), Some("valid"));
        assert_eq!(catalog.raw_string("Test", 1), None);
        assert_eq!(catalog.raw_string("Test", 177), None);
        assert_eq!(catalog.raw_string("Test", 99), Some("extra"));
        assert_eq!(catalog.select(Some("Test")).get(99), None);
    }

    #[test]
    fn parse_accepts_a_bom_character_and_utf8_text() {
        let catalog = LocaleCatalog::parse("\u{feff}[Test]\n017=BOM clean\n");
        assert_eq!(catalog.language_count(), 1);
        assert_eq!(catalog.select(Some("Test")).get(ids::IDS_CLEAN), Some("BOM clean"));
        assert_eq!(LocaleCatalog::default().select(Some("Test")).language(), ENGLISH);
        assert_eq!(LocaleCatalog::default().language_count(), 0);
    }

    #[test]
    fn decode_reads_utf16le_with_bom_and_utf8() {
        let text = "[Тест]\n017=Привет\n";
        assert_eq!(decode_lng(&utf16le_with_bom(text)).unwrap(), text);
        assert_eq!(decode_lng(text.as_bytes()).unwrap(), text);
        let mut utf8_bom = vec![0xEF, 0xBB, 0xBF];
        utf8_bom.extend_from_slice(text.as_bytes());
        assert_eq!(decode_lng(&utf8_bom).unwrap(), text);
        assert_eq!(decode_lng(&[0xFF, 0xFE]).unwrap(), "");
        assert_eq!(decode_lng(&[]).unwrap(), "");
    }

    #[test]
    fn decode_rejects_unsupported_encodings_and_invalid_text() {
        assert!(matches!(
            decode_lng(&[0xFE, 0xFF, 0x00, 0x41]),
            Err(LocaleError::UnsupportedEncoding)
        ));
        assert!(matches!(
            decode_lng(&[0xFF, 0xFE, 0x00, 0x00, 0x41, 0x00, 0x00, 0x00]),
            Err(LocaleError::UnsupportedEncoding)
        ));
        assert!(matches!(
            decode_lng(&[0x00, 0x00, 0xFE, 0xFF, 0x00, 0x00, 0x00, 0x41]),
            Err(LocaleError::UnsupportedEncoding)
        ));
        assert!(matches!(
            decode_lng(&[0xFF, 0xFE, 0x41]),
            Err(LocaleError::InvalidEncoding("UTF-16LE"))
        ));
        assert!(matches!(
            decode_lng(&[0xFF, 0xFE, 0x00, 0xD8]),
            Err(LocaleError::InvalidEncoding("UTF-16LE"))
        ));
        assert!(matches!(
            decode_lng(&[0x41, 0xFF]),
            Err(LocaleError::InvalidEncoding("UTF-8"))
        ));
    }

    #[test]
    fn load_missing_file_is_an_io_error() {
        let path = std::env::temp_dir().join(format!(
            "memreduct-g2-locale-missing-{}.lng",
            std::process::id()
        ));
        assert!(!path.exists());
        let error = LocaleCatalog::load(&path).unwrap_err();
        assert!(matches!(error, LocaleError::Io(_)), "unexpected error: {error}");
    }

    #[test]
    fn locale_path_is_the_exe_directory_plus_memreduct_lng() {
        let dir = Path::new("some-exe-dir");
        assert_eq!(locale_path(dir), dir.join("memreduct.lng"));
        assert_eq!(
            locale_path(dir).file_name().and_then(|name| name.to_str()),
            Some("memreduct.lng")
        );
    }

    // ------------------------------------------------------------------
    // Safe status formatting
    // ------------------------------------------------------------------

    #[test]
    fn status_template_accepts_only_one_placeholder_and_double_percent_escapes() {
        for safe in ["%s", "X %s Y", "100%% %s", "%% %s %%", "%s%%"] {
            assert!(is_safe_status_template(safe), "must be safe: {safe:?}");
            assert!(render_status_template(safe, "v").is_some(), "must render: {safe:?}");
        }
        for unsafe_template in [
            "%s %s", "%d", "%n", "%S", "%1$s", "%", "%%", "%%s", "plain", "% s", "%c",
            "%s%",
        ] {
            assert!(!is_safe_status_template(unsafe_template), "must be unsafe: {unsafe_template:?}");
            assert_eq!(render_status_template(unsafe_template, "v"), None, "{unsafe_template:?}");
        }
    }

    #[test]
    fn render_status_template_is_literal_and_does_not_reinterpret_the_value() {
        assert_eq!(render_status_template("X %s Y", "42%"), Some("X 42% Y".to_owned()));
        assert_eq!(render_status_template("100%% %s", "x"), Some("100% x".to_owned()));
        assert_eq!(render_status_template("%s%%", "%"), Some("%%".to_owned()));
        assert_eq!(render_status_template("%s", "a%s"), Some("a%s".to_owned()));
        assert_eq!(render_status_template("%s", "%n %d"), Some("%n %d".to_owned()));
        assert_eq!(render_status_template("«%s»", ""), Some("«»".to_owned()));
    }

    #[test]
    fn format_status_rejects_localized_malicious_templates() {
        for template in [
            "%s %s", "%d", "%n", "%S", "%1$s", "%", "%%", "no placeholder", "%s%",
        ] {
            let text = format!("[Evil]\n075={template}\n");
            let catalog = LocaleCatalog::parse(&text);
            let labels = catalog.select(Some("Evil"));
            assert_eq!(labels.get(ids::IDS_STATUS_CLEANED), Some(template));
            assert_eq!(
                format_status(&labels, "42 MB"),
                "Memory was released with 42 MB result.",
                "unsafe localized template {template:?}"
            );
        }
    }

    #[test]
    fn format_status_uses_a_safe_localized_template_and_inserts_the_value_literally() {
        let catalog = LocaleCatalog::parse("[Test]\n075=Evil %% got %s bytes\n");
        let labels = catalog.select(Some("Test"));
        assert_eq!(format_status(&labels, "%s"), "Evil % got %s bytes");

        let catalog = LocaleCatalog::parse("[Test]\n075=%s saved %%\n");
        let labels = catalog.select(Some("Test"));
        assert_eq!(format_status(&labels, ""), " saved %");
    }

    // ------------------------------------------------------------------
    // UTF-16 tooltip truncation
    // ------------------------------------------------------------------

    #[test]
    fn utf16_prefix_never_splits_a_surrogate_pair() {
        let emoji = "😀"; // two UTF-16 code units, one Rust char
        assert_eq!(utf16_prefix(emoji, 0), "");
        assert_eq!(utf16_prefix(emoji, 1), "");
        assert_eq!(utf16_prefix(emoji, 2), emoji);
        assert_eq!(utf16_prefix(emoji, 3), emoji);

        let text = format!("{}😀", "x".repeat(126));
        let cut = utf16_prefix(&text, 127);
        assert_eq!(cut, "x".repeat(126));
        assert_eq!(cut.encode_utf16().count(), 126);
        assert_eq!(cut.chars().count(), 126);
        let units: Vec<u16> = cut.encode_utf16().collect();
        assert!(String::from_utf16(&units).is_ok());

        let fits = format!("{}😀", "x".repeat(125));
        assert_eq!(utf16_prefix(&fits, 127), fits);
        assert_eq!(utf16_prefix(&fits, 127).encode_utf16().count(), 127);

        assert_eq!(utf16_prefix("x😀", 2), "x");
        assert_eq!(utf16_prefix("x😀", 3), "x😀");
        assert_eq!(utf16_prefix("abc", 100), "abc");
    }

    #[test]
    fn tooltip_is_at_most_127_utf16_units_without_a_nul_and_is_valid_utf16() {
        let long = "a".repeat(500);
        assert_eq!(truncate_tooltip(&long).len(), TOOLTIP_MAX_UTF16_UNITS);
        let units = tooltip_units(&long);
        assert_eq!(units.len(), 127);
        assert!(units.iter().all(|unit| *unit != 0), "the NUL terminator is the host's job");
        assert_eq!(String::from_utf16(&units).unwrap(), "a".repeat(127));

        let emojis = "😀".repeat(64); // 128 UTF-16 units
        let cut = truncate_tooltip(&emojis);
        assert_eq!(cut.encode_utf16().count(), 126);
        assert_eq!(cut.chars().count(), 63);
        let units = tooltip_units(&emojis);
        assert_eq!(units.len(), 126);
        assert!(String::from_utf16(&units).is_ok());

        let exact = format!("{}😀", "x".repeat(125));
        assert_eq!(truncate_tooltip(&exact), exact);
        assert_eq!(tooltip_units(&exact).len(), 127);
        assert!(tooltip_units("").is_empty());
    }

    // ------------------------------------------------------------------
    // G2Settings
    // ------------------------------------------------------------------

    #[test]
    #[cfg(all(windows, feature = "gui"))]
    fn elevation_and_cleanup_have_distinct_progress_labels() {
        let catalog = real_catalog();
        for (labels, action, pending, running) in [
            (Labels::english(), "Clean memory", "Requesting permission…", "Cleaning memory…"),
            (catalog.select(Some("ru")), "Очистить память", "Запрос прав…", "Очистка памяти…"),
            (catalog.select(Some("de")), "Speicher reinigen", "Requesting permission…", "Cleaning memory…"),
        ] {
            assert_eq!(labels.text(ids::IDS_CLEAN), action);
            assert_eq!(PreviewText::RequestingElevation.get(&labels), pending);
            assert_eq!(PreviewText::Cleaning.get(&labels), running);
        }
    }

    #[test]
    fn desktop_defaults_leave_manual_confirmation_and_result_notifications_off() {
        let settings = G2Settings::default();
        assert_eq!(settings.language, None);
        assert!(!settings.autoreduct_enable);
        assert_eq!(settings.autoreduct_value, 90);
        assert!(!settings.autoreduct_interval_enable);
        assert_eq!(settings.autoreduct_interval_value, 30);
        assert!(!settings.always_on_top);
        assert!(!settings.is_start_minimized);
        assert!(!settings.is_show_reduct_confirmation);
        assert!(settings.is_notifications_sound);
        assert!(!settings.balloon_clean_results);
        assert!(!settings.log_clean_results);
        assert!(!settings.diagnostic_logging);
        assert_eq!(settings.tray_level_warning, 70);
        assert_eq!(settings.tray_level_danger, 90);
        assert_eq!(settings.tray_action_dc, TrayAction::ShowHide);
        assert_eq!(settings.tray_action_mc, TrayAction::Clean);
        assert_eq!(settings.check_updates_period, 6);
        assert_eq!(
            settings,
            G2Settings::from_pairs(std::iter::empty::<(&str, &str)>())
        );
        let _ = DEFAULT_AUTOREDUCT_VALUE;
        let _ = DEFAULT_AUTOREDUCT_INTERVAL_VALUE;
        let _ = DEFAULT_TRAY_LEVEL_WARNING;
        let _ = DEFAULT_TRAY_LEVEL_DANGER;
        let _ = DEFAULT_CHECK_UPDATES_PERIOD;
    }

    #[test]
    fn settings_from_pairs_maps_keys_and_clamps_values() {
        let settings = G2Settings::from_pairs([
            ("Language", " Русский "),
            ("AutoreductEnable", "TRUE"),
            ("AutoreductValue", "150"),
            ("AutoreductIntervalEnable", "1"),
            ("AutoreductIntervalValue", "0"),
            ("AlwaysOnTop", "1"),
            ("IsStartMinimized", "TRUE"),
            ("IsShowReductConfirmation", "false"),
            ("IsNotificationsSound", "0"),
            ("BalloonCleanResults", "false"),
            ("LogCleanResults", "1"),
            ("TrayLevelWarning", "1000"),
            ("TrayLevelDanger", "0"),
            ("TrayActionDc", "2"),
            ("TrayActionMc", "0"),
            ("CheckUpdatesPeriod", "48"),
        ]);
        assert_eq!(settings.language.as_deref(), Some("Русский"));
        assert!(settings.autoreduct_enable);
        assert_eq!(settings.autoreduct_value, 100, "150 clamps to 100");
        assert!(settings.autoreduct_interval_enable);
        assert_eq!(settings.autoreduct_interval_value, 1, "0 clamps to the minimum 1 minute");
        assert!(settings.always_on_top);
        assert!(settings.is_start_minimized);
        assert!(!settings.is_show_reduct_confirmation);
        assert!(!settings.is_notifications_sound);
        assert!(!settings.balloon_clean_results);
        assert!(settings.log_clean_results);
        assert_eq!(settings.tray_level_warning, 100);
        assert_eq!(settings.tray_level_danger, 0);
        assert_eq!(settings.tray_action_dc, TrayAction::TaskManager);
        assert_eq!(settings.tray_action_mc, TrayAction::ShowHide);
        assert_eq!(settings.check_updates_period, 48, "no upper clamp is applied to update-check hours");

        let settings = G2Settings::from_pairs([
            ("AutoreductValue", "0"),
            ("AutoreductIntervalValue", "9999"),
            ("TrayLevelWarning", "0"),
            ("TrayLevelDanger", "101"),
        ]);
        assert_eq!(settings.autoreduct_value, 0);
        assert_eq!(settings.autoreduct_interval_value, 1_440);
        assert_eq!(settings.tray_level_warning, 0);
        assert_eq!(settings.tray_level_danger, 100);
    }

    #[test]
    fn settings_invalid_or_empty_values_keep_the_current_value() {
        let baseline = G2Settings::default();
        let settings = G2Settings::from_pairs([
            ("AutoreductValue", "abc"),
            ("AutoreductIntervalValue", "-5"),
            ("AutoreductEnable", "yes"),
            ("TrayLevelDanger", ""),
            ("TrayActionDc", "3"),
            ("TrayActionMc", "4294967296"),
            ("CheckUpdatesPeriod", "-1"),
            ("UnknownKey", "1"),
            ("Language", "   "),
        ]);
        assert_eq!(settings, baseline);
    }

    #[test]
    fn settings_apply_pairs_is_case_insensitive_ordered_and_language_empty_resets() {
        let mut settings = G2Settings::default();
        settings.apply_pairs([("autoreductvalue", "120"), ("AUTOREDUCTVALUE", "40")]);
        assert_eq!(settings.autoreduct_value, 40, "later pairs override earlier valid pairs");
        settings.apply_pairs([("AutoReductValue", "bogus")]);
        assert_eq!(settings.autoreduct_value, 40, "invalid value keeps the current value");
        settings.apply_pairs([("checkupdatesperiod", "0")]);
        assert_eq!(settings.check_updates_period, 0, "0 disables update checks");
        settings.apply_pairs([("Language", "Deutsch")]);
        assert_eq!(settings.language.as_deref(), Some("Deutsch"));
        settings.apply_pairs([("language", "")]);
        assert_eq!(settings.language, None);

        let settings = G2Settings::from_pairs([
            ("AutoreductValue", "0x64"),
            ("AutoreductIntervalValue", "+60"),
            ("TrayLevelWarning", "0b1000"),
        ]);
        assert_eq!(settings.autoreduct_value, 100);
        assert_eq!(settings.autoreduct_interval_value, 60);
        assert_eq!(settings.tray_level_warning, 8);
    }

    #[test]
    fn tray_action_values_and_label_ids_match_c() {
        assert_eq!(TrayAction::from_raw(0), Some(TrayAction::ShowHide));
        assert_eq!(TrayAction::from_raw(1), Some(TrayAction::Clean));
        assert_eq!(TrayAction::from_raw(2), Some(TrayAction::TaskManager));
        assert_eq!(TrayAction::from_raw(3), None);
        assert_eq!(TrayAction::ShowHide.label_id(), ids::IDS_TRAY_ACTION_1);
        assert_eq!(TrayAction::Clean.label_id(), ids::IDS_TRAY_ACTION_2);
        assert_eq!(TrayAction::TaskManager.label_id(), ids::IDS_TRAY_ACTION_3);
    }

    #[test]
    fn settings_language_feeds_locale_selection() {
        let catalog = real_catalog();
        let settings = G2Settings::from_pairs([("Language", "Russian")]);
        let labels = catalog.select(settings.language.as_deref());
        assert_eq!(labels.language(), "Русский");
        assert_eq!(labels.selection(), LanguageSelection::Alias);
        assert_eq!(labels.get(ids::IDS_CLEAN), Some("Очистить память"));

        let english = G2Settings::from_pairs([("Language", "English")]);
        let labels = catalog.select(english.language.as_deref());
        assert_eq!(labels.language(), ENGLISH);
        assert_eq!(labels.selection(), LanguageSelection::EnglishRequested);
        assert_eq!(labels.get(ids::IDS_CLEAN), Some("Clean memory"));
    }
}
