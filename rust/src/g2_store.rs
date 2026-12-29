//! G2 persistence primitives: `StatisticLastReduct` and safe INI updates.
//!
//! The caller supplies the path. The smoke host opts into writing only for
//! an explicit TEMP profile. Tests use TEMP files.
//!
//! # C evidence
//!
//! * `src/main.c:731-738`: after a cleanup, C calls
//!   `_r_config_setlong64(L"StatisticLastReduct", _r_unixtime_now())` after
//!   each completed attempt, including CLI and failure. The smoke host
//!   asks [`write_statistic_last_reduct`] to write after full success.
//! * `src/main.c:943-955`: both auto triggers read
//!   `_r_config_getlong64(L"StatisticLastReduct", 0)` and subtract it from
//!   `_r_unixtime_now()`. The value is a signed C `LONG64` in Unix seconds.
//! * `../routine/src/rapp.c:1037-1064`: `_r_config_getlong64_ex` substitutes
//!   the default (`0` here) for a missing/empty value, then parses with
//!   `_r_str_tolong64`; malformed input yields `0`.
//! * `../routine/src/rapp.c:1369-1640`: setters format booleans as
//!   `true`/`false` and integers as decimal text, then
//!   `_r_config_setstring_ex` calls `WritePrivateProfileStringW` for section
//!   `memreduct` and the key. A write failure is not checked by C.
//! * `../routine/src/routine.c:8049-8200`: the integer parser accepts an
//!   optional sign and `0x`/`0o`/`0b`/`0t`/`0q`/`0w`/`0r` bases; any bad
//!   character makes the result invalid (C's getter returns 0), and the
//!   unsigned accumulation wraps before the signed conversion.
//!
//! # Reading the statistic
//!
//! [`read_statistic_last_reduct`] returns `Err(ProfileError)` for a missing/
//! unreadable/undecodable file (explicit, unlike C which silently sees 0).
//! A readable file always returns a [`StatisticRead`] with an explicit
//! [`StatisticStatus`]: `FromProfile`, `Missing`, `Empty` or `Invalid`.
//! `Missing`, `Empty` and `Invalid` carry `unix_seconds == 0`, matching C's
//! default/parse fallback; `raw` keeps the trimmed value for evidence.
//!
//! # Writer contract
//!
//! [`write_values`] writes one or several keys of `[memreduct]` in one atomic
//! replacement. It is a C-compatible *semantic* writer, not a byte-for-byte
//! clone of `WritePrivateProfileStringW`: it intentionally preserves original
//! line endings even for inserted lines, handles UTF-8 BOM correctly, checks
//! write errors, and never writes the profile in place.
//!
//! * Only the first section named `[memreduct]` (ASCII case-insensitive,
//!   spaces inside brackets trimmed) is modified. Other sections and comments
//!   are kept verbatim. A missing section is appended at end of file; a
//!   missing file is created (`[memreduct]` then the keys, CRLF).
//! * An existing key is matched ASCII case-insensitively inside that first
//!   section; its first duplicate is updated in place (key spelling and
//!   spacing before `=` are preserved, everything after `=` is replaced).
//!   Later duplicate lines and later duplicate `[memreduct]` sections are left
//!   untouched, just as C's writer leaves them. If the first section has no
//!   such key but a later duplicate section does, a new key is inserted at the
//!   end of the first section (observed C behaviour); the reader's
//!   first-occurrence rule then returns the new value.
//! * Missing keys are appended at the end of the first `[memreduct]` section
//!   (after its comments/blank lines, before the next section header or EOF),
//!   in the order supplied. An empty update list is a pure no-op and does not
//!   even create a missing file.
//! * A repeated key inside one update list is applied sequentially, as
//!   consecutive C setter calls: the last supplied value wins. A value equal
//!   to the first existing occurrence's value after trimming INI whitespace is a
//!   no-op and keeps the original line formatting exactly.
//! * There is no delete operation. An empty value writes `Key=` (the reader
//!   then treats it as missing); C's NULL-value deletion is not exposed.
//! * Existing line endings (`\r\n`, `\n`, `\r`) are preserved per line.
//!   Inserted lines use the first ending found in the file, or CRLF for a new
//!   file/one with no line ending. Updating the last line without a final
//!   newline keeps it without one; appending a missing section/key adds the
//!   one line break needed to start a new line. This is more conservative
//!   than C, which uses CRLF for new lines even in LF files.
//! * Read UTF-8 with or without BOM and UTF-16LE with BOM. On Windows, an
//!   unmarked non-UTF-8 file can also be decoded in the system ANSI code page.
//!   UTF-16BE, UTF-32 and malformed marked files fail. On a content change,
//!   write ASCII without a BOM or Unicode as UTF-16LE with BOM so the C app's
//!   Win32 profile reader can read it. An input BOM also selects UTF-16LE.
//!   Empty updates, unchanged content and byte-copy imports retain the input.
//! * Keys/values are validated before any file is read or written: empty/
//!   padded/control/`=`-containing keys and values with CR/LF/NUL are
//!   rejected. Values are written verbatim (including spaces); the readers
//!   trim them. No key or value is ever interpreted or executed.
//! * New content is flushed with `sync_all` in a fresh temporary file next
//!   to the profile. A new profile is published without overwriting an
//!   existing file. On Windows, `ReplaceFileW` preserves the old file's DACL
//!   and named streams and keeps a backup until the call succeeds. On a
//!   documented partial replacement, recovery restores the old file by name
//!   or leaves the backup and reports its path. Staging is cleaned up where
//!   possible. Directory entries are not explicitly flushed.
//!
//! Writers using this module serialize each target through a nonblocking
//! sibling lock file. Other processes that write the INI directly do not
//! participate in this lock.

use std::ffi::OsString;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::config::{
    ConfigSection, ProfileError, CONFIG_SECTION, decode_profile_bytes, parse_config_section,
    profile_section_name, read_profile_bytes, read_profile_file, trim_profile_whitespace,
};
use crate::g2_coordinator::AcceptedCompletion;
use crate::status::{AttemptOutcome, AutoHistory, AutoHistoryExpiry, MonoMillis};
pub use crate::status::PersistedAutoHistory;

/// C key and section for the persisted last-success timestamp.
pub const STATISTIC_LAST_REDUCT_KEY: &str = "StatisticLastReduct";
/// Section used by C's default (no explicit section) config setters.
pub const CONFIG_SECTION_NAME: &str = CONFIG_SECTION;
const AUTO_HISTORY_KEY: &str = "RustPreviewAutoHistory";
// Six failures reach the 15 minute ceiling with the desktop's 30 s base delay.
const AUTO_FAILURE_HISTORY_LEN: usize = 6;

static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

// ---------------------------------------------------------------------------
// StatisticLastReduct
// ---------------------------------------------------------------------------

/// How a readable profile supplied `StatisticLastReduct`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatisticStatus {
    /// A valid C `LONG64` value was present (possibly negative or non-decimal
    /// base; C accepts all of those as LONG64).
    FromProfile,
    /// There is no `[memreduct]` section or no such key. C uses 0.
    Missing,
    /// The key exists but its trimmed value is empty. C uses 0.
    Empty,
    /// The key exists with a non-empty value that is not a valid C integer
    /// literal. C's `_r_str_tolong64` returns 0.
    Invalid,
}

/// Result of reading `StatisticLastReduct` from a readable profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatisticRead {
    /// Unix seconds. Always 0 for `Missing`, `Empty` and `Invalid`.
    pub unix_seconds: i64,
    /// Explicit reason/value status; see [`StatisticStatus`].
    pub status: StatisticStatus,
    /// Trimmed raw value when the key exists (`Some("")` for `Empty`).
    pub raw: Option<String>,
    /// Whether any `[memreduct]` section was present in the readable text.
    pub section_present: bool,
}

/// Read `StatisticLastReduct` from an explicit profile path, read-only.
///
/// `Err` is only an I/O or encoding failure (`ProfileError::NotFound`,
/// `Io`, `UnsupportedEncoding`, `InvalidEncoding`). In C an unreadable profile
/// behaves like 0; the host can map an error to its desired default while
/// still seeing the explicit failure. Missing section/key/value are not
/// errors: they yield `Missing`/`Empty`, `0`, exactly C's default.
///
/// Parsing mirrors C's `_r_str_tolong64` / `_r_str_tointeger64` (see the
/// module docs): optional sign, base prefixes, decimal otherwise, ASCII
/// digits only, unsigned wrapping then signed conversion. Leading/trailing
/// whitespace is removed by the shared INI parser before parsing.
pub fn read_statistic_last_reduct(path: &Path) -> Result<StatisticRead, ProfileError> {
    read_desktop_cleanup_history(path).map(|(statistic, _)| statistic)
}

fn config_value<'a>(section: &'a ConfigSection, key: &str) -> Option<&'a str> {
    section.entries.iter().find(|(name, _)| name.eq_ignore_ascii_case(key))
        .map(|(_, value)| value.as_str())
}

fn statistic_from_section(section: &ConfigSection) -> StatisticRead {
    let Some(value) = config_value(section, STATISTIC_LAST_REDUCT_KEY) else {
        return StatisticRead {
            unix_seconds: 0,
            status: StatisticStatus::Missing,
            raw: None,
            section_present: section.section_present,
        };
    };

    if value.is_empty() {
        return StatisticRead {
            unix_seconds: 0,
            status: StatisticStatus::Empty,
            raw: Some(String::new()),
            section_present: section.section_present,
        };
    }

    match parse_c_integer64(value) {
        Some(unix_seconds) => StatisticRead {
            unix_seconds,
            status: StatisticStatus::FromProfile,
            raw: Some(value.to_owned()),
            section_present: section.section_present,
        },
        None => StatisticRead {
            unix_seconds: 0,
            status: StatisticStatus::Invalid,
            raw: Some(value.to_owned()),
            section_present: section.section_present,
        },
    }
}

/// C `_r_str_tointeger64` for base 0 (see `routine.c:8102-8200`): optional
/// sign, optional base prefix, then ASCII digits; accumulation is wrapping
/// `u64`, then cast to `i64` and negated with wrapping. Any non-digit of the
/// chosen base (or any whitespace inside the text) makes it invalid.
///
/// This is the same algorithm as the private `config::parse_c_integer64`; it
/// is repeated here because G2 settings are not `G2Settings` fields.
fn parse_c_integer64(text: &str) -> Option<i64> {
    parse_integer64(text, false)
}

// Keep C's wrapping conversions for its compatibility readers. Starting a
// real scheduled job requires a nonnegative timestamp with at least one
// digit. Overflow must not turn a corrupt timestamp into a zero seed.
fn parse_integer64(text: &str, strict_timestamp: bool) -> Option<i64> {
    let bytes = text.as_bytes();
    let mut index = 0;
    let mut negative = false;
    if matches!(bytes.first(), Some(b'-') | Some(b'+')) {
        negative = bytes[0] == b'-';
        index = 1;
    }

    let mut base: u32 = 10;
    let rest = &text[index..];
    if rest.len() >= 2 && rest.as_bytes()[0] == b'0' {
        base = match rest.as_bytes()[1].to_ascii_lowercase() {
            b'x' => 16,
            b'o' => 8,
            b'b' => 2,
            b't' => 3,
            b'q' => 4,
            b'w' => 12,
            b'r' => 32,
            _ => 10,
        };
        if base != 10 {
            index += 2;
        }
    }

    if strict_timestamp && (negative || index == bytes.len()) {
        return None;
    }
    let mut result: u64 = 0;
    for &byte in &bytes[index..] {
        let digit = match byte {
            b'0'..=b'9' => u32::from(byte - b'0'),
            b'A'..=b'Z' => u32::from(byte - b'A') + 10,
            b'a'..=b'z' => u32::from(byte - b'a') + 10,
            _ => return None,
        };
        if digit >= base {
            return None;
        }
        result = if strict_timestamp {
            result.checked_mul(u64::from(base))?.checked_add(u64::from(digit))?
        } else {
            result.wrapping_mul(u64::from(base)).wrapping_add(u64::from(digit))
        };
    }

    if strict_timestamp {
        return i64::try_from(result).ok();
    }
    Some(if negative {
        (result as i64).wrapping_neg()
    } else {
        result as i64
    })
}

// ---------------------------------------------------------------------------
// Writer
// ---------------------------------------------------------------------------

/// Outcome of one [`write_values`] / [`write_value`] call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct IniWriteOutcome {
    /// The target bytes changed and were atomically replaced. `false` also
    /// covers a semantic no-op and an empty update list (no temp file made).
    pub changed: bool,
    /// The target did not exist and was created by this call.
    pub created_file: bool,
    /// A new `[memreduct]` section was appended (a new file counts too).
    pub created_section: bool,
}

/// Errors from the writer (and validation errors before any I/O).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreError {
    /// Reading/decoding the existing target failed, or its encoding is not
    /// supported for rewriting (same `ProfileError` as the readers).
    Profile(ProfileError),
    /// A filesystem operation failed. If the previous file could not be
    /// put back after a partial replacement, the message includes its path.
    Io { kind: ErrorKind, message: String },
    /// Rejected key; nothing was read or written.
    InvalidKey { key: String, reason: &'static str },
    /// Rejected input or stored scheduling value; nothing was written.
    InvalidValue { key: String, reason: &'static str },
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Profile(error) => write!(f, "profile read/encoding error: {error}"),
            Self::Io { kind, message } => write!(f, "profile write failed ({kind:?}): {message}"),
            Self::InvalidKey { key, reason } => write!(f, "invalid INI key {key:?}: {reason}"),
            Self::InvalidValue { key, reason } => {
                write!(f, "invalid INI value for {key:?}: {reason}")
            }
        }
    }
}

impl std::error::Error for StoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Profile(error) => Some(error),
            _ => None,
        }
    }
}

impl From<ProfileError> for StoreError {
    fn from(error: ProfileError) -> Self {
        Self::Profile(error)
    }
}

impl From<io::Error> for StoreError {
    fn from(error: io::Error) -> Self {
        Self::Io {
            kind: error.kind(),
            message: error.to_string(),
        }
    }
}

fn validate_key(key: &str) -> Result<(), StoreError> {
    let reason = if key.is_empty() {
        Some("key is empty")
    } else if key != key.trim() {
        Some("key has leading or trailing whitespace")
    } else if key.chars().any(char::is_control) {
        Some("key contains a control character")
    } else if key.contains('=') {
        Some("key contains '='")
    } else if key.starts_with(';') || key.starts_with('#') || key.starts_with('[') {
        Some("key would be parsed as a comment or section header")
    } else {
        None
    };
    match reason {
        Some(reason) => Err(StoreError::InvalidKey {
            key: key.to_owned(),
            reason,
        }),
        None => Ok(()),
    }
}

fn validate_value(key: &str, value: &str) -> Result<(), StoreError> {
    if value.chars().any(|ch| matches!(ch, '\r' | '\n' | '\0')) {
        return Err(StoreError::InvalidValue {
            key: key.to_owned(),
            reason: "value contains CR, LF or NUL",
        });
    }
    Ok(())
}

/// Write one `[memreduct]` key. Equivalent to
/// `write_values(path, [(key, value)])`.
pub fn write_value(path: &Path, key: &str, value: &str) -> Result<IniWriteOutcome, StoreError> {
    write_values(path, [(key, value)])
}

/// Write one or several `[memreduct]` keys in a single safe file replacement.
///
/// Keys/values are validated and the complete new text is built in memory
/// before anything is written. Existing unknown sections/keys/comments are
/// preserved, as are lines inside the first `[memreduct]` section that are
/// not the targeted first occurrence of a key. See the module docs for the
/// duplicate, insertion, encoding and line-ending policy and for the atomic
/// temp-file mechanism.
pub fn write_values<I, K, V>(path: &Path, values: I) -> Result<IniWriteOutcome, StoreError>
where
    I: IntoIterator<Item = (K, V)>,
    K: AsRef<str>,
    V: AsRef<str>,
{
    let mut updates: Vec<(String, String)> = Vec::new();
    for (key, value) in values {
        let key = key.as_ref();
        let value = value.as_ref();
        validate_key(key)?;
        validate_value(key, value)?;
        updates.push((key.to_owned(), value.to_owned()));
    }
    if updates.is_empty() {
        return Ok(IniWriteOutcome::default());
    }
    update_profile(path, |_| Ok(updates))
}

fn update_profile(
    path: &Path,
    updates: impl FnOnce(&str) -> Result<Vec<(String, String)>, StoreError>,
) -> Result<IniWriteOutcome, StoreError> {
    let _lock = lock_profile(path)?;
    let original = match read_for_update(path) {
        Ok(bytes) => Some(bytes),
        Err(error) if error.kind() == ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    let (encoding, text) = match &original {
        Some(bytes) => decode_for_update(bytes)?,
        None => (TextEncoding::Utf8, String::new()),
    };
    let updates = updates(&text)?;
    if updates.is_empty() {
        return Ok(IniWriteOutcome::default());
    }
    let existed = original.is_some();
    let mut lines = split_lines(&text);
    let eol = primary_eol(&lines);
    let mut created_section = false;
    for (key, value) in &updates {
        if apply_update(&mut lines, key, value, eol) == Applied::AppendedSection {
            created_section = true;
        }
    }

    let output_text = join_lines(&lines);
    if existed && output_text == text {
        return Ok(IniWriteOutcome {
            changed: false,
            created_file: false,
            created_section,
        });
    }

    let encoding = if output_text.is_ascii() { encoding } else { TextEncoding::Utf16LeBom };
    let publication = if existed { Publication::Replace } else { Publication::New };
    write_atomic(path, &encode_text(encoding, &output_text), publication)?;
    Ok(IniWriteOutcome {
        changed: true,
        created_file: !existed,
        created_section,
    })
}

/// Validate a source profile, then publish an exact byte copy at a new path.
/// The destination's parent directory must exist. An existing destination
/// and the source are both left intact.
pub fn import_profile_copy(source: &Path, destination: &Path) -> Result<(), StoreError> {
    let bytes = read_profile_bytes(source)?;
    let (_, text) = decode_for_update(&bytes)?;
    publish_import(destination, &bytes, &text)
}

/// Copy a known unmarked C profile, decoding it in the installed system
/// locale's ANSI code page even if the bytes also form valid UTF-8.
#[cfg(all(windows, any(feature = "gui", test)))]
pub(crate) fn import_ansi_profile(source: &Path, destination: &Path) -> Result<(), StoreError> {
    let bytes = read_profile_bytes(source)?;
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) || bytes.starts_with(&[0xFF, 0xFE])
        || bytes.starts_with(&[0xFE, 0xFF]) || bytes.starts_with(&[0x00, 0x00, 0xFE, 0xFF])
    {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "Expected an ANSI INI without a BOM.").into());
    }
    let text = crate::win::decode_legacy_ansi(&bytes).ok_or(ProfileError::InvalidEncoding("ANSI"))?;
    publish_import(destination, &encode_text(TextEncoding::Utf16LeBom, &text), &text)
}

fn publish_import(destination: &Path, bytes: &[u8], text: &str) -> Result<(), StoreError> {
    if text.contains('\0') || !parse_config_section(text).section_present {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "Expected an INI with a [memreduct] section.").into());
    }
    let _lock = lock_profile(destination)?;
    write_atomic(destination, bytes, Publication::New)
}

/// Write Unix seconds to `StatisticLastReduct` as C's decimal `LONG64`.
///
/// The caller decides whether a cleanup counts as a success and chooses the
/// timestamp; this function has no cleanup report and never reads the clock.
/// C writes the timestamp after a completed cleanup attempt, even on failure.
/// The G2 smoke host writes on full success. This is C-compatible in the stored
/// key, section, decimal representation and signed value range.
pub fn write_statistic_last_reduct(
    path: &Path,
    unix_seconds: i64,
) -> Result<IniWriteOutcome, StoreError> {
    let value = unix_seconds.to_string();
    write_value(path, STATISTIC_LAST_REDUCT_KEY, &value)
}

/// Read the optional, versioned Rust preview cleanup history. Missing or
/// malformed history leaves the legacy statistic usable on its own.
pub fn read_auto_history(path: &Path) -> Result<Option<PersistedAutoHistory>, ProfileError> {
    read_desktop_cleanup_history(path).map(|(_, history)| history)
}

/// Read the legacy statistic and Rust preview history from one INI snapshot.
pub fn read_desktop_cleanup_history(
    path: &Path,
) -> Result<(StatisticRead, Option<PersistedAutoHistory>), ProfileError> {
    let text = read_profile_file(path)?;
    let section = parse_config_section(&text);
    let history = stored_auto_history(&section).map(|stored| stored.scheduler_history());
    Ok((statistic_from_section(&section), history))
}

/// A malformed value cannot mean "first run" for interval or retry decisions.
/// The compatibility readers above deliberately keep their original defaults.
#[cfg(any(test, feature = "gui"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HistoryProblem {
    Unreadable,
    InvalidStatistic,
    InvalidAutoHistory,
}

#[cfg(any(test, feature = "gui"))]
pub(crate) type StartupHistory = Result<(Option<u64>, Option<PersistedAutoHistory>), HistoryProblem>;

/// Decode the section already captured by the settings reader. Only a
/// missing profile is a first run. Other read errors block scheduling.
#[cfg(any(test, feature = "gui"))]
pub(crate) fn scheduling_history(section: Result<&ConfigSection, &ProfileError>) -> StartupHistory {
    let section = match section {
        Err(ProfileError::NotFound) => return Ok((None, None)),
        Err(_) => return Err(HistoryProblem::Unreadable),
        Ok(section) => section,
    };
    let (seed, history) = scheduling_values(section).map_err(|key| match key {
        STATISTIC_LAST_REDUCT_KEY => HistoryProblem::InvalidStatistic,
        _ => HistoryProblem::InvalidAutoHistory,
    })?;
    Ok((seed, history.map(|stored| stored.scheduler_history())))
}

// Use the same validation at startup and when merging a completion under the
// write lock. Missing keys are allowed, corrupt or newer history must survive.
fn scheduling_values(
    section: &ConfigSection,
) -> Result<(Option<u64>, Option<StoredAutoHistory>), &'static str> {
    let seed = config_value(section, STATISTIC_LAST_REDUCT_KEY)
        .map(|raw| parse_integer64(raw, true).map(|s| s as u64).ok_or(STATISTIC_LAST_REDUCT_KEY))
        .transpose()?;
    let history = if config_value(section, AUTO_HISTORY_KEY).is_some() {
        Some(stored_auto_history(section).ok_or(AUTO_HISTORY_KEY)?)
    } else {
        None
    };
    Ok((seed, history))
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct StoredAutoHistory {
    clock_epoch: u64,
    auto_finished: Option<u64>,
    external_finished: Option<u64>,
    strict_success: Option<u64>,
    // A future success after a wall-clock rollback still seeds a bounded
    // interval. Its replacement time is only a cooldown anchor.
    rebased_success: bool,
    expired_auto_through: Option<u64>,
    failures: FailureHistory,
    previous_clock: Option<PreviousClockFailures>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct OpaqueFailures {
    newest: u64,
    count: u32,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct FailureHistory {
    opaque: Option<OpaqueFailures>,
    // Distinct recorded failures, newest first. Zero marks unused slots.
    recent: [u64; AUTO_FAILURE_HISTORY_LEN],
}

impl FailureHistory {
    fn count(&self) -> u32 {
        let exact = self.recent.partition_point(|&failure| failure > 0) as u32;
        exact.saturating_add(self.opaque.map_or(0, |opaque| opaque.count))
    }

    fn remember(&mut self, timestamp: u64) {
        let Some(index) = self.recent.iter().position(|&failure| failure <= timestamp)
        else { return; };
        if self.recent[index] != timestamp {
            self.recent[index..].rotate_right(1);
            self.recent[index] = timestamp;
        }
    }

    fn trim_through(&mut self, timestamp: u64) {
        let after = self.recent.partition_point(|&failure| failure > timestamp);
        self.recent[after..].fill(0);
        self.opaque = self.opaque.filter(|opaque| opaque.newest > timestamp);
    }

    fn encode(&self) -> String {
        let count = self.recent.partition_point(|&failure| failure > 0);
        let failures = self.recent[..count].iter().map(u64::to_string).collect::<Vec<_>>().join(",");
        format!(
            "{}:{}:{count}:{failures}",
            self.opaque.map_or(0, |opaque| opaque.newest),
            self.opaque.map_or(0, |opaque| opaque.count),
        )
    }

    fn decode(parts: &mut std::str::Split<'_, char>) -> Option<Self> {
        let newest: u64 = parts.next()?.parse().ok()?;
        let opaque_count: u32 = parts.next()?.parse().ok()?;
        if (newest == 0) != (opaque_count == 0) {
            return None;
        }
        let count: usize = parts.next()?.parse().ok()?;
        let entries = parts.next()?;
        let mut history = Self {
            opaque: (opaque_count > 0).then_some(OpaqueFailures { newest, count: opaque_count }),
            ..Self::default()
        };
        if !entries.is_empty() {
            let mut previous = None;
            for (index, field) in entries.split(',').enumerate() {
                let timestamp: u64 = field.parse().ok()?;
                if timestamp == 0 || previous.is_some_and(|last| timestamp >= last) {
                    return None;
                }
                *history.recent.get_mut(index)? = timestamp;
                previous = Some(timestamp);
            }
        }
        (count == history.recent.partition_point(|&failure| failure > 0)).then_some(history)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct PreviousClockFailures {
    epoch: u64,
    // The old failures still affect cooldown on the current clock. Keep
    // their timestamps in the old epoch for late startup expiry reports.
    cooldown_anchor: u64,
    failures: FailureHistory,
}

impl StoredAutoHistory {
    fn scheduler_history(&self) -> PersistedAutoHistory {
        PersistedAutoHistory {
            auto_finished_unix_ms: self.auto_cooldown_anchor(),
            external_finished_unix_ms: self.external_finished,
            strict_success_unix_ms: self.strict_success,
            consecutive_failures: self.failure_count(),
            clock_epoch: self.clock_epoch,
        }
    }

    fn auto_cooldown_anchor(&self) -> Option<u64> {
        self.auto_finished.max(self.previous_clock.map(|previous| previous.cooldown_anchor))
    }

    fn failure_count(&self) -> u32 {
        self.failures.count().saturating_add(self.previous_failure_count())
    }

    fn previous_failure_count(&self) -> u32 {
        self.previous_clock.map_or(0, |previous| {
            // The old history may already include the first observed
            // auto failure. Coalesce one whichever source rebased it.
            previous.failures.count().saturating_sub(u32::from(self.failures.recent[0] != 0))
        })
    }

    fn expire_previous_clock(&mut self, expiry: AutoHistoryExpiry) {
        if let Some(previous) = &mut self.previous_clock && previous.epoch == expiry.clock_epoch {
            previous.failures.trim_through(expiry.through_unix_ms);
            if previous.failures.count() == 0 {
                self.previous_clock = None;
            }
        }
    }

    fn trim_expired_failures(&mut self, timestamp: u64) {
        self.failures.trim_through(timestamp);
        self.previous_clock = self.previous_clock.filter(|previous| previous.cooldown_anchor > timestamp);
    }

    fn rebase_failure_history(&mut self, timestamp: u64) {
        let anchor = self.auto_cooldown_anchor().map_or(timestamp, |last| last.min(timestamp));
        // Carry only failures recorded on the clock we are leaving. Folding
        // in an older clock would hide which startup expiry can remove them.
        let failures = self.failures;
        self.previous_clock = (failures.count() > 0).then_some(PreviousClockFailures {
            epoch: self.clock_epoch,
            cooldown_anchor: anchor,
            failures,
        });
        self.failures = FailureHistory::default();
        self.expired_auto_through = None;
        self.clock_epoch = self.clock_epoch.wrapping_add(1);
    }

    fn failure_cutoff(&self) -> u64 {
        self.exact_success().max(self.expired_auto_through).unwrap_or(0)
    }

    fn exact_success(&self) -> Option<u64> {
        if self.rebased_success { None } else { self.strict_success }
    }

    fn record_completion(
        &mut self,
        timestamp: u64,
        wall_now: u64,
        is_auto: bool,
        is_success: bool,
        startup_expiry: Option<AutoHistoryExpiry>,
    ) -> bool {
        if self.exact_success().is_some_and(|last| timestamp < last && last <= wall_now) {
            return false;
        }
        let auto_rebases = self.auto_cooldown_anchor().is_some_and(|last| last > wall_now);
        let success_rebases = self.strict_success.is_some_and(|last| last > wall_now);
        let external_rebases = self.external_finished.is_some_and(|last| last > wall_now);
        let rebasing = auto_rebases || success_rebases || external_rebases;
        if let Some(expiry) = startup_expiry {
            self.expire_previous_clock(expiry);
        }
        if rebasing {
            // Apply the expiry to the old timeline before copying its
            // cooldown. Other reports from this process can still carry
            // that expiry, so identify the new timeline in the shared INI.
            if let Some(expiry) = startup_expiry.filter(|expiry| expiry.clock_epoch == self.clock_epoch) {
                self.trim_expired_failures(expiry.through_unix_ms);
            }
            self.rebase_failure_history(timestamp);
            self.auto_finished = None;
            self.external_finished = None;
        } else if let Some(previous) = &mut self.previous_clock {
            previous.cooldown_anchor = previous.cooldown_anchor.min(timestamp);
            if self.expired_auto_through.is_some_and(|last| previous.cooldown_anchor <= last) {
                self.previous_clock = None;
            }
        }

        if success_rebases {
            self.strict_success = Some(timestamp);
            self.rebased_success = true;
        } else if self.rebased_success {
            self.strict_success = self.strict_success.map(|last| last.min(timestamp));
        }
        let after_success = self.exact_success().is_none_or(|last| timestamp > last);
        let records_success = is_success && after_success;
        if records_success {
            self.strict_success = Some(timestamp);
            self.rebased_success = false;
            // An aggregate from older INIs has no individual timestamps.
            // Once the success moves forward, retain only the known later failures.
            self.failures.opaque = None;
            self.previous_clock = None;
            self.auto_finished = self.auto_finished.filter(|&last| last >= timestamp);
            self.external_finished = self.external_finished.filter(|&last| last >= timestamp);
            self.expired_auto_through = self.expired_auto_through.filter(|&last| last > timestamp);
            self.failures.trim_through(timestamp);
        }
        let anchor = if is_auto { &mut self.auto_finished } else { &mut self.external_finished };
        *anchor = (*anchor).max(Some(timestamp));
        if is_auto && !is_success {
            // A live series can continue past a full backoff plus worker
            // latency. Apply age-based expiry only when a session actually
            // started with old history, and preserve newer reports from peers.
            if let Some(expiry) = startup_expiry
                && expiry.clock_epoch == self.clock_epoch
                && expiry.through_unix_ms < timestamp
                && expiry.through_unix_ms > self.failure_cutoff()
            {
                let expired = expiry.through_unix_ms;
                self.expired_auto_through = Some(expired);
                self.trim_expired_failures(expired);
            }
            if timestamp > self.failure_cutoff() {
                self.failures.remember(timestamp);
            }
        }
        records_success
    }

    fn encode(&self) -> String {
        let previous = self.previous_clock.unwrap_or(PreviousClockFailures {
            epoch: 0,
            cooldown_anchor: 0,
            failures: FailureHistory::default(),
        });
        format!(
            "3:{}:{}:{}:{}:{}:{}:{}:{}:{}:{}",
            self.auto_finished.unwrap_or(0),
            self.external_finished.unwrap_or(0),
            self.strict_success.unwrap_or(0),
            u8::from(self.rebased_success),
            self.expired_auto_through.unwrap_or(0),
            self.clock_epoch,
            self.failures.encode(),
            previous.epoch,
            previous.cooldown_anchor,
            previous.failures.encode(),
        )
    }
}

fn stored_auto_history(section: &ConfigSection) -> Option<StoredAutoHistory> {
    let value = config_value(section, AUTO_HISTORY_KEY)?;
    let mut parts = value.split(':');
    let version = parts.next()?;
    let auto: u64 = parts.next()?.parse().ok()?;
    let external: u64 = parts.next()?.parse().ok()?;
    let mut stored = StoredAutoHistory {
        auto_finished: (auto > 0).then_some(auto),
        external_finished: (external > 0).then_some(external),
        ..StoredAutoHistory::default()
    };
    match version {
        "1" | "2" => {
            let count: u32 = parts.next()?.parse().ok()?;
            let success = if version == "2" { parts.next()?.parse::<u64>().ok()? } else { 0 };
            if (auto == 0 && (external == 0 || count != 0))
                || success > auto.max(external) || (count != 0 && auto < success)
            {
                return None;
            }
            stored.strict_success = (success > 0).then_some(success);
            // v1/v2 can identify at most the newest failure. Keep the
            // unknown prefix for restart compatibility until a new success.
            let known_failure = count > 0 && auto > success;
            if known_failure {
                stored.failures.remember(auto);
            }
            let count = count - u32::from(known_failure);
            stored.failures.opaque = (count > 0).then_some(OpaqueFailures { newest: auto, count });
        }
        "3" => {
            let success: u64 = parts.next()?.parse().ok()?;
            stored.strict_success = (success > 0).then_some(success);
            stored.rebased_success = match parts.next()? {
                "0" => false,
                "1" if success > 0 => true,
                _ => return None,
            };
            let expired: u64 = parts.next()?.parse().ok()?;
            stored.expired_auto_through = (expired > 0).then_some(expired);
            stored.clock_epoch = parts.next()?.parse().ok()?;
            stored.failures = FailureHistory::decode(&mut parts)?;
            let previous_epoch: u64 = parts.next()?.parse().ok()?;
            let cooldown_anchor: u64 = parts.next()?.parse().ok()?;
            let previous_failures = FailureHistory::decode(&mut parts)?;

            let latest = auto.max(external);
            let cutoff = stored.failure_cutoff();
            if latest == 0 || success > latest || expired >= latest
                || stored.failures.opaque.is_some_and(|opaque| {
                    opaque.newest > auto || opaque.newest <= expired
                        || opaque.newest < stored.exact_success().unwrap_or(0)
                })
                || stored.failures.recent.iter().copied().take_while(|&timestamp| timestamp > 0)
                    .any(|timestamp| timestamp <= cutoff || timestamp > auto)
            {
                return None;
            }
            if cooldown_anchor == 0 {
                if previous_epoch != 0 || previous_failures.count() != 0 {
                    return None;
                }
            } else {
                if previous_epoch.wrapping_add(1) != stored.clock_epoch || cooldown_anchor <= expired
                    || cooldown_anchor > latest || previous_failures.count() == 0
                {
                    return None;
                }
                stored.previous_clock = Some(PreviousClockFailures {
                    epoch: previous_epoch,
                    cooldown_anchor,
                    failures: previous_failures,
                });
            }
        }
        _ => return None,
    }
    parts.next().is_none().then_some(stored)
}

/// Save an accepted real desktop cleanup to the isolated preview INI. A
/// strict success updates the C-compatible statistic in the same atomic
/// replacement. Failed attempts update only the Rust key. A busy lock is
/// not an attempt and leaves the file alone.
///
/// Sample the host's monotonic clock and Unix wall milliseconds together
/// under the profile lock. The completion's monotonic age accounts for time
/// spent waiting for UI delivery and saving the profile. Call only for the
/// real desktop backend.
pub fn write_auto_completion(
    path: &Path,
    completion: &AcceptedCompletion,
    clock: impl FnOnce() -> (MonoMillis, u64),
) -> Result<IniWriteOutcome, StoreError> {
    let (Some(history), Some(attempt)) = (completion.auto_history, completion.attempt_outcome) else {
        return Ok(IniWriteOutcome::default());
    };
    write_scheduled_attempt(path, history, completion.job.source.is_auto(), attempt, clock)
}

/// Merge one completed attempt into the profile, including synchronous
/// thread-start failures that cannot produce an accepted worker result.
pub(crate) fn write_scheduled_attempt(
    path: &Path,
    history: AutoHistory,
    is_auto: bool,
    attempt: AttemptOutcome,
    clock: impl FnOnce() -> (MonoMillis, u64),
) -> Result<IniWriteOutcome, StoreError> {
    update_profile(path, |text| {
        // Project the worker's finish on the wall clock observed while
        // holding the lock, even if it changed before this writer entered.
        let (now_mono_ms, wall_now) = clock();
        let Some(timestamp) = history.finish_unix_ms(is_auto, now_mono_ms, wall_now) else {
            return Ok(Vec::new());
        };
        let section = parse_config_section(text);
        let (seed, previous) = scheduling_values(&section).map_err(|key| StoreError::InvalidValue {
            key: key.to_owned(),
            reason: "stored scheduling value is invalid or unsupported",
        })?;
        let previous = previous.unwrap_or_default();
        let mut stored = previous;
        let mut updates = Vec::new();
        if stored.record_completion(
            timestamp, wall_now, is_auto, attempt == AttemptOutcome::Success, history.history_expiry(),
        ) {
            let unix_seconds = timestamp / 1_000;
            let previous_seconds = seed.unwrap_or(0);
            if previous_seconds > wall_now / 1_000 || unix_seconds >= previous_seconds {
                updates.push((STATISTIC_LAST_REDUCT_KEY.to_owned(), unix_seconds.to_string()));
            }
        }
        if stored != previous {
            updates.push((AUTO_HISTORY_KEY.to_owned(), stored.encode()));
        }
        Ok(updates)
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TextEncoding {
    Utf8,
    Utf16LeBom,
}

fn decode_for_update(bytes: &[u8]) -> Result<(TextEncoding, String), ProfileError> {
    // The C app's Win32 profile reader expects UTF-16LE for marked files.
    let encoding = if bytes.starts_with(&[0xFF, 0xFE]) || bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        TextEncoding::Utf16LeBom
    } else {
        TextEncoding::Utf8
    };
    match decode_profile_bytes(bytes) {
        Ok(text) => Ok((encoding, text)),
        #[cfg(windows)]
        Err(ProfileError::InvalidEncoding("UTF-8"))
            if encoding == TextEncoding::Utf8 && !bytes.contains(&0) =>
        {
            crate::win::decode_legacy_ansi(bytes)
                .map(|text| (TextEncoding::Utf16LeBom, text))
                .ok_or(ProfileError::InvalidEncoding("ANSI"))
        }
        Err(error) => Err(error),
    }
}

#[cfg(windows)]
#[allow(unsafe_code)]
mod windows_file {
    use std::ffi::c_void;
    use std::fs::{self, Metadata, OpenOptions};
    use std::io::{self, Read};
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use std::path::{Component, Path, Prefix};
    use std::ptr;

    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const ERROR_UNABLE_TO_MOVE_REPLACEMENT_2: i32 = 1177;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn MoveFileW(existing: *const u16, destination: *const u16) -> i32;
        fn ReplaceFileW(
            replaced: *const u16,
            replacement: *const u16,
            backup: *const u16,
            flags: u32,
            exclude: *mut c_void,
            reserved: *mut c_void,
        ) -> i32;
    }

    fn path_wide(path: &Path) -> io::Result<Vec<u16>> {
        let absolute = std::path::absolute(path)?;
        let mut units: Vec<_> = absolute.as_os_str().encode_wide().collect();
        if units.contains(&0) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"));
        }
        // Use the extended spelling before long DOS or UNC paths reach the
        // legacy path limit, even on hosts without the long-path setting.
        if units.len() >= 248 && let Some(Component::Prefix(prefix)) = absolute.components().next() {
            let extended = match prefix.kind() {
                Prefix::Disk(_) => Some((r"\\?\", 0)),
                Prefix::UNC(_, _) => Some((r"\\?\UNC\", 2)),
                _ => None,
            };
            if let Some((head, skip)) = extended {
                units = head.encode_utf16().chain(units[skip..].iter().copied()).collect();
            }
        }
        units.push(0);
        Ok(units)
    }

    fn require_regular_profile(metadata: &Metadata) -> io::Result<()> {
        if !metadata.is_file() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "expected a regular profile file"));
        }
        Ok(())
    }

    pub fn read_for_update(path: &Path) -> io::Result<Vec<u8>> {
        let mut file = OpenOptions::new().read(true).custom_flags(FILE_FLAG_OPEN_REPARSE_POINT).open(path)?;
        require_regular_profile(&file.metadata()?)?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        Ok(bytes)
    }

    pub fn publish_new(existing: &Path, destination: &Path) -> io::Result<()> {
        let existing = path_wide(existing)?;
        let destination = path_wide(destination)?;
        // SAFETY: both paths are NUL-terminated UTF-16 buffers that live
        // through the synchronous call. MoveFileW fails if destination exists.
        if unsafe { MoveFileW(existing.as_ptr(), destination.as_ptr()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub fn publish_replacement(source: &Path, path: &Path, backup: &Path) -> io::Result<()> {
        require_regular_profile(&fs::symlink_metadata(path)?)?;
        let path_units = path_wide(path)?;
        let source_units = path_wide(source)?;
        let backup_units = path_wide(backup)?;
        // ReplaceFileW overwrites a supplied backup. Reserve the name before
        // the call so an existing file can never serve as our placeholder.
        drop(OpenOptions::new().write(true).create_new(true).open(backup)?);
        // SAFETY: all paths are NUL-terminated buffers that remain live for
        // the call. Both temporary files are reserved beside the profile.
        // Zero flags require metadata merge.
        let result = unsafe {
            ReplaceFileW(path_units.as_ptr(), source_units.as_ptr(), backup_units.as_ptr(),
                0, ptr::null_mut(), ptr::null_mut())
        };
        if result != 0 {
            let _ = fs::remove_file(backup);
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(ERROR_UNABLE_TO_MOVE_REPLACEMENT_2) {
            return Err(recover_partial_replace(error, path, backup));
        }
        // The documented remaining errors keep the old name. Only discard
        // an empty regular placeholder while the profile still exists.
        if let Ok(metadata) = fs::symlink_metadata(backup) {
            if metadata.len() == 0 && require_regular_profile(&metadata).is_ok()
                && fs::symlink_metadata(path).is_ok_and(|original| require_regular_profile(&original).is_ok())
            {
                let _ = fs::remove_file(backup);
            } else {
                return Err(io::Error::new(error.kind(), format!(
                    "{error}; retained replacement backup at {}", backup.display(),
                )));
            }
        }
        Err(error)
    }

    pub(super) fn recover_partial_replace(error: io::Error, path: &Path, backup: &Path) -> io::Error {
        // In this case Windows has moved the old file to the backup name.
        // Restore without clobbering a destination that has reappeared.
        if error.raw_os_error() == Some(ERROR_UNABLE_TO_MOVE_REPLACEMENT_2)
            && let Err(restore_error) = publish_new(backup, path)
        {
            return io::Error::new(error.kind(), format!(
                "{error}; could not restore the previous profile from {}: {restore_error}", backup.display(),
            ));
        }
        error
    }
}

fn encode_text(encoding: TextEncoding, text: &str) -> Vec<u8> {
    match encoding {
        TextEncoding::Utf8 => text.as_bytes().to_vec(),
        TextEncoding::Utf16LeBom => {
            let mut bytes = vec![0xFF, 0xFE];
            for unit in text.encode_utf16() {
                bytes.extend_from_slice(&unit.to_le_bytes());
            }
            bytes
        }
    }
}

struct Line {
    text: String,
    ending: String,
}

/// Split decoded text into physical lines, keeping each exact terminator.
fn split_lines(text: &str) -> Vec<Line> {
    let bytes = text.as_bytes();
    let mut lines = Vec::new();
    let mut start = 0;
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'\r' => {
                let end = if index + 1 < bytes.len() && bytes[index + 1] == b'\n' {
                    index + 2
                } else {
                    index + 1
                };
                lines.push(Line {
                    text: text[start..index].to_owned(),
                    ending: text[index..end].to_owned(),
                });
                index = end;
                start = end;
            }
            b'\n' => {
                lines.push(Line {
                    text: text[start..index].to_owned(),
                    ending: "\n".to_owned(),
                });
                index += 1;
                start = index;
            }
            _ => index += 1,
        }
    }
    if start < text.len() {
        lines.push(Line {
            text: text[start..].to_owned(),
            ending: String::new(),
        });
    }
    lines
}

fn join_lines(lines: &[Line]) -> String {
    let capacity: usize = lines
        .iter()
        .map(|line| line.text.len() + line.ending.len())
        .sum();
    let mut output = String::with_capacity(capacity);
    for line in lines {
        output.push_str(&line.text);
        output.push_str(&line.ending);
    }
    output
}

/// EOL for newly inserted lines: the first line ending in the file, or CRLF.
fn primary_eol(lines: &[Line]) -> &'static str {
    for line in lines {
        match line.ending.as_str() {
            "\r\n" => return "\r\n",
            "\n" => return "\n",
            "\r" => return "\r",
            _ => {}
        }
    }
    "\r\n"
}

fn trimmed_is_comment(trimmed: &str) -> bool {
    trimmed.starts_with(';') || trimmed.starts_with('#')
}

/// A section-ish line in the dialect of `config::parse_config_section`: any
/// trimmed line starting with `[` ends the previous section.
fn is_section_line(text: &str) -> bool {
    let trimmed = trim_profile_whitespace(text);
    !trimmed.is_empty() && !trimmed_is_comment(trimmed) && trimmed.starts_with('[')
}

fn is_target_section(text: &str) -> bool {
    profile_section_name(text).is_some_and(|name| name.eq_ignore_ascii_case(CONFIG_SECTION))
}

fn first_target_section(lines: &[Line]) -> Option<usize> {
    lines.iter().position(|line| is_target_section(&line.text))
}

/// Index of the next section header after `header`, or `lines.len()`.
fn section_end(lines: &[Line], header: usize) -> usize {
    lines
        .iter()
        .enumerate()
        .skip(header + 1)
        .find(|(_, line)| is_section_line(&line.text))
        .map(|(index, _)| index)
        .unwrap_or(lines.len())
}

/// If a non-comment key line in the first target section matches `key`,
/// return the byte index of its first `=`.
fn matching_key_equals(text: &str, key: &str) -> Option<usize> {
    let trimmed = trim_profile_whitespace(text);
    if trimmed.is_empty() || trimmed_is_comment(trimmed) || is_section_line(text) {
        return None;
    }
    let equals = text.find('=')?;
    if trim_profile_whitespace(&text[..equals]).eq_ignore_ascii_case(key) {
        Some(equals)
    } else {
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Applied {
    Updated,
    Inserted,
    Unchanged,
    AppendedSection,
}

/// Apply one validated update to the in-memory lines.
fn apply_update(lines: &mut Vec<Line>, key: &str, value: &str, eol: &'static str) -> Applied {
    let Some(header) = first_target_section(lines) else {
        ensure_last_line_has_ending(lines, eol);
        lines.push(Line {
            text: format!("[{CONFIG_SECTION}]"),
            ending: eol.to_owned(),
        });
        lines.push(Line {
            text: format!("{key}={value}"),
            ending: eol.to_owned(),
        });
        return Applied::AppendedSection;
    };

    let end = section_end(lines, header);
    for line in &mut lines[header + 1..end] {
        let Some(equals) = matching_key_equals(&line.text, key) else {
            continue;
        };
        let old_value = trim_profile_whitespace(&line.text[equals + 1..]);
        if old_value == value {
            return Applied::Unchanged;
        }
        // Keep indentation, key spelling and spacing before '=' exactly;
        // replace everything after '=' with the new value.
        line.text = format!("{}{value}", &line.text[..=equals]);
        return Applied::Updated;
    }

    if end == lines.len() {
        ensure_last_line_has_ending(lines, eol);
    }
    lines.insert(
        end,
        Line {
            text: format!("{key}={value}"),
            ending: eol.to_owned(),
        },
    );
    Applied::Inserted
}

/// Appending requires a line boundary. Existing endings are otherwise kept
/// byte-for-byte; only a missing final ending is supplied when inserting.
fn ensure_last_line_has_ending(lines: &mut [Line], eol: &'static str) {
    if let Some(last) = lines.last_mut() {
        if last.ending.is_empty() {
            last.ending = eol.to_owned();
        }
    }
}

enum Publication {
    Replace,
    New,
}

fn sibling_path(path: &Path, suffix: &str) -> Result<std::path::PathBuf, StoreError> {
    let Some(file_name) = path.file_name() else {
        return Err(StoreError::Io {
            kind: ErrorKind::InvalidInput,
            message: "profile path has no file name".to_owned(),
        });
    };
    let mut name = OsString::from(".");
    name.push(file_name);
    name.push(suffix);
    Ok(path.with_file_name(name))
}

struct ProfileLock {
    _file: fs::File,
    #[cfg(not(windows))]
    path: std::path::PathBuf,
}

#[cfg(not(windows))]
impl Drop for ProfileLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn lock_profile(path: &Path) -> Result<ProfileLock, StoreError> {
    let path = sibling_path(path, ".write.lock")?;
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x0400_0000;
        options.share_mode(0).custom_flags(FILE_FLAG_DELETE_ON_CLOSE);
    }
    let file = options.open(&path).map_err(|error| StoreError::Io {
        kind: error.kind(),
        message: format!("could not acquire the profile write lock: {error}"),
    })?;
    Ok(ProfileLock {
        _file: file,
        #[cfg(not(windows))]
        path,
    })
}

#[cfg(not(windows))]
fn publish_new(temp: &Path, destination: &Path) -> io::Result<()> {
    fs::hard_link(temp, destination)?;
    let _ = fs::remove_file(temp);
    Ok(())
}

#[cfg(windows)]
use windows_file::{publish_new, publish_replacement, read_for_update};

#[cfg(not(windows))]
fn read_for_update(path: &Path) -> io::Result<Vec<u8>> {
    fs::read(path)
}

#[cfg(not(windows))]
fn publish_replacement(source: &Path, path: &Path, _backup: &Path) -> io::Result<()> {
    fs::rename(source, path)
}

fn write_atomic(path: &Path, bytes: &[u8], publication: Publication) -> Result<(), StoreError> {
    let suffix = format!(
        ".{}.{}.tmp",
        std::process::id(),
        NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
    );
    let pending = sibling_path(path, &suffix)?;
    let backup = sibling_path(path, &format!("{suffix}.previous"))?;
    let mut file = OpenOptions::new().write(true).create_new(true).open(&pending)?;
    let write_result = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    let result = write_result.and_then(|()| match publication {
        Publication::Replace => publish_replacement(&pending, path, &backup),
        Publication::New => publish_new(&pending, path),
    });
    if result.is_err() {
        let _ = fs::remove_file(&pending);
    }
    result.map_err(StoreError::from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::g2_coordinator::{
        ActiveJob, AutoEvaluation, CompletionResult, Coordinator, JobOutcome, ManualRequestResult,
        StartFailure,
    };
    use crate::g2_timer::TimerDeadlines;
    use crate::plan::{
        CleanReport, CleanupRequest, CleanupSource, FakeBackend, STATUS_UNSUCCESSFUL, execute,
    };
    use crate::status::AutoPolicy;
    use std::path::PathBuf;
    use std::sync::atomic::AtomicU64 as TestAtomicU64;

    static NEXT_TEST_TEMP: TestAtomicU64 = TestAtomicU64::new(0);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "memreduct-g2-store-test-{}-{}-{}",
                std::process::id(),
                tag,
                NEXT_TEST_TEMP.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).unwrap();
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }

        fn file(&self, name: &str) -> PathBuf {
            self.path.join(name)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            if self.path.starts_with(std::env::temp_dir()) {
                let _ = fs::remove_dir_all(&self.path);
            }
        }
    }

    fn write_file(path: &Path, bytes: &[u8]) {
        fs::write(path, bytes).unwrap();
    }

    fn utf16le_with_bom(text: &str) -> Vec<u8> {
        encode_text(TextEncoding::Utf16LeBom, text)
    }

    fn only_file_in(dir: &TempDir) -> Vec<String> {
        let read_names = || {
            let mut names: Vec<String> = fs::read_dir(dir.path())
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        };
        #[cfg(windows)]
        {
            use std::time::{Duration, Instant};

            // After a successful DeleteFileW, this host can briefly expose
            // the backup under an uppercased name with a trailing ".tmp".
            // Wait only on this writer's transient name and keep every entry
            // in the result if the directory does not settle.
            let writer_id = format!(".{}.", std::process::id());
            let is_transient_backup = |name: &str| {
                name.strip_suffix(".TMP.PREVIOUS.tmp")
                    .and_then(|stem| stem.rsplit_once(writer_id.as_str()))
                    .is_some_and(|(profile, seq)| {
                        profile.starts_with('.') && profile.len() > 1 && seq.parse::<u64>().is_ok()
                    })
            };
            let deadline = Instant::now() + Duration::from_secs(2);
            let mut names = read_names();
            while names.iter().any(|name| is_transient_backup(name)) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
                names = read_names();
            }
            names
        }
        #[cfg(not(windows))]
        read_names()
    }

    fn finished_auto_report(report: CleanReport) -> CompletionResult {
        let policy = AutoPolicy::from_config(false, 90, true, 30);
        let mut coordinator = Coordinator::new(policy);
        let mut launch = |_: &ActiveJob| Ok(());
        let AutoEvaluation::Started { job } = coordinator.evaluate_auto(10, None, &mut launch)
        else {
            panic!("expected an automatic attempt");
        };
        coordinator.complete(JobOutcome::from_report(job.id, report, 20), 20, None, &mut launch)
    }

    #[test]
    fn failures_before_cleanup_persist_backoff_without_updating_c_statistic() {
        let dir = TempDir::new("auto-start-failures");
        let profile = dir.file("memreduct.ini");
        let wall = 1_766_560_000_000;
        let last_success = (wall / 1_000 - 7_200) as i64;
        write_statistic_last_reduct(&profile, last_success).unwrap();
        let policy = AutoPolicy::from_config(false, 90, true, 30);
        let mut coordinator = Coordinator::new(policy);
        let mut launch = |_: &ActiveJob| Ok(());
        let AutoEvaluation::Started { job } = coordinator.evaluate_auto(10, None, &mut launch)
        else { panic!("expected a worker start"); };
        let failed = coordinator.complete(
            JobOutcome::not_started(job.id, StartFailure::Other, 20), 20, None, &mut launch,
        );
        let completion = failed.accepted().unwrap();
        assert!(completion.report.is_none());
        assert!(write_auto_completion(&profile, completion, || (20, wall)).unwrap().changed);

        let history = read_auto_history(&profile).unwrap();
        let mut restarted = Coordinator::with_persisted_history(policy, 0, wall + 1_000, None, history);
        assert_eq!(restarted.scheduler().pause_remaining_ms(0), 29_000);
        let mut fail_launch = |_: &ActiveJob| Err(StartFailure::ThreadStart);
        assert!(matches!(
            restarted.evaluate_auto(30_000, None, &mut fail_launch),
            AutoEvaluation::StartFailed { reason: StartFailure::ThreadStart, .. },
        ));
        let history = restarted.scheduler().completion_history();
        assert!(write_scheduled_attempt(
            &profile, history, true, AttemptOutcome::Failure, || (30_000, wall + 31_000),
        ).unwrap().changed);
        let (statistic, history) = read_desktop_cleanup_history(&profile).unwrap();
        assert_eq!(statistic.unix_seconds, last_success);
        let restarted = Coordinator::with_persisted_history(policy, 0, wall + 31_000, None, history);
        assert_eq!(restarted.scheduler().consecutive_failures(), 2);
        assert_eq!(restarted.scheduler().pause_remaining_ms(0), policy.retry_delay_ms(2));
    }

    #[test]
    fn delayed_completions_keep_the_newer_cooldown_and_strict_success() {
        let dir = TempDir::new("auto-write-order");
        let profile = dir.file("memreduct.ini");
        let wall = 1_766_560_000_000;
        let plan = CleanupRequest::new(crate::mask::DEFAULT, CleanupSource::Auto).plan();
        let success = execute(&plan, &mut FakeBackend::all_success());
        let older = finished_auto_report(success.clone());
        let newer = finished_auto_report(success);

        assert!(write_auto_completion(
            &profile, newer.accepted().unwrap(), || (20, wall + 5_000),
        ).unwrap().changed);
        let newer_file = fs::read(&profile).unwrap();
        // The earlier completion enters the transaction 4.1 s later, after
        // the other writer released the sibling lock.
        assert!(!write_auto_completion(
            &profile, older.accepted().unwrap(), || (4_120, wall + 5_100),
        ).unwrap().changed);
        assert_eq!(fs::read(&profile).unwrap(), newer_file);

        let failure = execute(&plan, &mut FakeBackend::all_fail(STATUS_UNSUCCESSFUL));
        let mut manual = Coordinator::new(AutoPolicy::default());
        let mut launch = |_: &ActiveJob| Ok(());
        let ManualRequestResult::Started { job } = manual.request_manual(10, &mut launch)
        else { panic!("expected a manual attempt"); };
        let plan = CleanupRequest::new(crate::mask::DEFAULT, CleanupSource::Manual).plan();
        let manual_success = execute(&plan, &mut FakeBackend::all_success());
        let late_success = manual.complete(
            JobOutcome::from_report(job.id, manual_success, 20), 20, None, &mut launch,
        );
        let latest_failure = finished_auto_report(failure);
        write_auto_completion(
            &profile, latest_failure.accepted().unwrap(), || (20, wall + 7_000),
        ).unwrap();
        write_auto_completion(
            &profile, late_success.accepted().unwrap(), || (1_120, wall + 7_100),
        ).unwrap();
        let (statistic, history) = read_desktop_cleanup_history(&profile).unwrap();
        assert_eq!(statistic.unix_seconds, ((wall + 6_000) / 1_000) as i64);
        let history = history.unwrap();
        assert_eq!(history.auto_finished_unix_ms, Some(wall + 7_000));
        assert_eq!(history.external_finished_unix_ms, Some(wall + 6_000));
        assert_eq!(history.consecutive_failures, 1);
        assert_eq!(only_file_in(&dir), vec!["memreduct.ini"]);
    }

    #[test]
    fn distinct_in_order_failures_merge_across_sessions_and_duplicates_are_noops() {
        let dir = TempDir::new("auto-write-sessions");
        let profile = dir.file("memreduct.ini");
        let wall = 1_766_560_000_000;
        write_value(&profile, AUTO_HISTORY_KEY, &format!("1:{wall}:0:2")).unwrap();
        let history = read_auto_history(&profile).unwrap();
        let policy = AutoPolicy::from_config(false, 90, true, 30);
        let plan = CleanupRequest::new(crate::mask::DEFAULT, CleanupSource::Auto).plan();

        let complete_failure = |start| {
            let mut session = Coordinator::with_persisted_history(
                policy, 1_000, wall + 60_000, None, history,
            );
            let mut launch = |_: &ActiveJob| Ok(());
            let AutoEvaluation::Started { job } = session.evaluate_auto(start, None, &mut launch)
            else { panic!("expected an automatic attempt"); };
            let failure = execute(&plan, &mut FakeBackend::all_fail(STATUS_UNSUCCESSFUL));
            let result = session.complete(
                JobOutcome::from_report(job.id, failure, start + 5), start + 5, None, &mut launch,
            );
            assert_eq!(session.scheduler().consecutive_failures(), 3);
            result
        };
        let first = complete_failure(1_000);
        let second = complete_failure(2_000);
        let save = |result: &CompletionResult| {
            write_auto_completion(&profile, result.accepted().unwrap(), || (2_100, wall + 61_100))
                .unwrap().changed
        };
        assert!(save(&first));
        assert!(save(&second));
        let stored = read_auto_history(&profile).unwrap().unwrap();
        assert_eq!(stored.consecutive_failures, 4);
        assert_eq!(stored.auto_finished_unix_ms, Some(wall + 61_005));

        let bytes = fs::read(&profile).unwrap();
        assert!(!save(&first));
        assert!(!save(&second));
        assert_eq!(fs::read(&profile).unwrap(), bytes);
    }

    #[test]
    fn another_sessions_success_stops_a_stale_failure_streak_from_returning() {
        let dir = TempDir::new("auto-write-sessions-reset");
        let profile = dir.file("memreduct.ini");
        let wall = 1_766_560_000_000;
        write_value(&profile, AUTO_HISTORY_KEY, &format!("2:{wall}:0:2:{}", wall - 3_600_000))
            .unwrap();
        let policy = AutoPolicy::from_config(false, 90, true, 30);
        let mut second_session = Coordinator::with_persisted_history(
            policy, 1_000, wall + 60_000, None, read_auto_history(&profile).unwrap(),
        );
        let plan = CleanupRequest::new(crate::mask::DEFAULT, CleanupSource::Auto).plan();
        let success = finished_auto_report(execute(&plan, &mut FakeBackend::all_success()));
        write_auto_completion(&profile, success.accepted().unwrap(), || (20, wall + 65_000))
            .unwrap();

        let mut launch = |_: &ActiveJob| Ok(());
        let AutoEvaluation::Started { job } = second_session.evaluate_auto(71_000, None, &mut launch)
        else { panic!("expected an automatic attempt in the second session"); };
        let failure = execute(&plan, &mut FakeBackend::all_fail(STATUS_UNSUCCESSFUL));
        let result = second_session.complete(
            JobOutcome::from_report(job.id, failure, 71_005), 71_005, None, &mut launch,
        );
        assert_eq!(second_session.scheduler().consecutive_failures(), 3);
        write_auto_completion(&profile, result.accepted().unwrap(), || (71_005, wall + 130_005))
            .unwrap();

        let history = read_auto_history(&profile).unwrap();
        let restarted = Coordinator::with_persisted_history(
            policy, 0, wall + 130_005, None, history,
        );
        assert_eq!(restarted.scheduler().consecutive_failures(), 1);
        assert_eq!(restarted.scheduler().pause_remaining_ms(0), 30_000);
    }

    #[test]
    fn delayed_success_clears_the_legacy_streak_and_keeps_a_newer_failure() {
        let dir = TempDir::new("auto-write-sessions-delayed-reset");
        let profile = dir.file("memreduct.ini");
        let wall = 1_766_560_000_000;
        write_value(&profile, AUTO_HISTORY_KEY, &format!("2:{wall}:0:2:{}", wall - 3_600_000))
            .unwrap();
        let plan = CleanupRequest::new(crate::mask::DEFAULT, CleanupSource::Auto).plan();
        let failure = finished_auto_report(execute(&plan, &mut FakeBackend::all_fail(STATUS_UNSUCCESSFUL)));
        let success = finished_auto_report(execute(&plan, &mut FakeBackend::all_success()));

        write_auto_completion(&profile, failure.accepted().unwrap(), || (20, wall + 120_000))
            .unwrap();
        // The success finished between the legacy streak and this failure.
        // Its UI finished saving only after the other session's failure.
        write_auto_completion(&profile, success.accepted().unwrap(), || (61_020, wall + 121_000))
            .unwrap();

        let (statistic, history) = read_desktop_cleanup_history(&profile).unwrap();
        let history = history.unwrap();
        assert_eq!(statistic.unix_seconds, ((wall + 60_000) / 1_000) as i64);
        assert_eq!(history.auto_finished_unix_ms, Some(wall + 120_000));
        assert_eq!(history.consecutive_failures, 1);
        let restarted = Coordinator::with_persisted_history(
            AutoPolicy::default(), 0, wall + 121_000, None, Some(history),
        );
        assert_eq!(restarted.scheduler().pause_remaining_ms(0), 29_000);
    }

    #[test]
    fn same_clock_delivery_order_keeps_only_failures_after_the_last_success() {
        let dir = TempDir::new("auto-write-permutations");
        let wall = 1_766_560_000_000;
        let policy = AutoPolicy::default();
        let plan = CleanupRequest::new(crate::mask::DEFAULT, CleanupSource::Auto).plan();
        let failure = finished_auto_report(execute(&plan, &mut FakeBackend::all_fail(STATUS_UNSUCCESSFUL)));
        let success = finished_auto_report(execute(&plan, &mut FakeBackend::all_success()));
        let reports = [
            (&failure, wall),
            (&success, wall + 60_000),
            (&failure, wall + 120_000),
            (&failure, wall + 180_000),
        ];
        let wall_now = wall + 181_000;
        for order in [[0, 1, 2, 3], [3, 2, 1, 0], [1, 3, 0, 2], [3, 0, 2, 1]] {
            let profile = dir.file(&format!("order-{order:?}.ini"));
            for index in order {
                let (result, finished_at) = reports[index];
                write_auto_completion(&profile, result.accepted().unwrap(), || {
                    (20 + wall_now - finished_at, wall_now)
                }).unwrap();
            }
            let text = read_profile_file(&profile).unwrap();
            let stored = stored_auto_history(&parse_config_section(&text)).unwrap();
            assert_eq!(stored.strict_success, Some(wall + 60_000), "{order:?}");
            assert_eq!(stored.auto_finished, Some(wall + 180_000), "{order:?}");
            assert_eq!(&stored.failures.recent[..2], &[wall + 180_000, wall + 120_000], "{order:?}");
            assert!(stored.failures.recent[2..].iter().all(|&timestamp| timestamp == 0));
            let (statistic, history) = read_desktop_cleanup_history(&profile).unwrap();
            assert_eq!(statistic.unix_seconds, ((wall + 60_000) / 1_000) as i64, "{order:?}");
            let restarted = Coordinator::with_persisted_history(policy, 1, wall_now, None, history);
            assert_eq!(restarted.scheduler().consecutive_failures(), 2, "{order:?}");
            assert_eq!(restarted.scheduler().pause_remaining_ms(1), 59_000, "{order:?}");
        }
    }

    #[test]
    fn legacy_streak_retains_its_latest_known_failure_across_a_delayed_success() {
        let dir = TempDir::new("auto-legacy-order");
        let wall = 1_766_560_000_000;
        let plan = CleanupRequest::new(crate::mask::DEFAULT, CleanupSource::Auto).plan();
        let failure = finished_auto_report(execute(&plan, &mut FakeBackend::all_fail(STATUS_UNSUCCESSFUL)));
        let success = finished_auto_report(execute(&plan, &mut FakeBackend::all_success()));
        let reports = [(&success, wall - 30_000), (&failure, wall + 60_000)];
        for order in [[0, 1], [1, 0]] {
            let profile = dir.file(&format!("legacy-{order:?}.ini"));
            write_value(&profile, AUTO_HISTORY_KEY, &format!("2:{wall}:0:3:{}", wall - 60_000))
                .unwrap();
            assert_eq!(read_auto_history(&profile).unwrap().unwrap().consecutive_failures, 3);
            for index in order {
                let (report, finished_at) = reports[index];
                write_auto_completion(&profile, report.accepted().unwrap(), || {
                    (20 + wall + 61_000 - finished_at, wall + 61_000)
                }).unwrap();
            }
            assert_eq!(read_auto_history(&profile).unwrap().unwrap().consecutive_failures, 2);
        }
    }

    #[test]
    fn older_failure_is_counted_and_a_success_can_trim_a_full_history() {
        let mut stored = StoredAutoHistory::default();
        let wall = 10_000_000;
        let now = wall + 1_600_000;
        stored.record_completion(wall, now, true, false, None);
        stored.record_completion(now, now, true, false, None);
        assert_eq!(stored.failure_count(), 2);
        stored.record_completion(wall + 800_000, now, true, false, None);
        assert_eq!(stored.failure_count(), 3);

        for second in 1..=8 {
            stored.record_completion(now + second * 1_000, now + 8_000, true, false, None);
        }
        let policy = AutoPolicy::default();
        let capacity = AUTO_FAILURE_HISTORY_LEN as u32;
        assert_eq!(stored.failure_count(), capacity);
        assert!(policy.retry_delay_ms(capacity - 1) < policy.max_backoff_ms);
        assert_eq!(policy.retry_delay_ms(capacity), policy.max_backoff_ms);
        assert_eq!(stored.failures.recent[0], now + 8_000);
        assert_eq!(stored.failures.recent[AUTO_FAILURE_HISTORY_LEN - 1], now + 3_000);

        stored.record_completion(now + 7_000, now + 8_000, false, true, None);
        assert_eq!(stored.failure_count(), 1, "success wins the identical millisecond");
        assert_eq!(stored.auto_finished, Some(now + 8_000));
    }

    #[test]
    fn full_backoff_plus_worker_time_keeps_the_capped_streak_on_restart() {
        let dir = TempDir::new("auto-long-running-streak");
        let profile = dir.file("memreduct.ini");
        let wall = 1_766_560_000_000;
        let policy = AutoPolicy::from_config(false, 90, true, 30);
        let plan = CleanupRequest::new(crate::mask::DEFAULT, CleanupSource::Auto).plan();
        let report = execute(&plan, &mut FakeBackend::all_fail(STATUS_UNSUCCESSFUL));
        let mut coordinator = Coordinator::new(policy);
        let mut launch = |_: &ActiveJob| Ok(());
        let mut finished = 0;
        for failures in 0..=AUTO_FAILURE_HISTORY_LEN as u32 {
            let start = finished + policy.retry_delay_ms(failures);
            let AutoEvaluation::Started { job } = coordinator.evaluate_auto(start, None, &mut launch)
            else { panic!("expected retry after the full backoff"); };
            finished = start + 5;
            let result = coordinator.complete(
                JobOutcome::from_report(job.id, report.clone(), finished), finished, None, &mut launch,
            );
            write_auto_completion(&profile, result.accepted().unwrap(), || (finished, wall + finished))
                .unwrap();
        }
        assert_eq!(coordinator.scheduler().consecutive_failures(), 7);
        let history = read_auto_history(&profile).unwrap();
        let restarted = Coordinator::with_persisted_history(policy, 0, wall + finished, None, history);
        assert_eq!(restarted.scheduler().consecutive_failures(), 6);
        assert_eq!(restarted.scheduler().pause_remaining_ms(0), policy.max_backoff_ms);
    }

    #[test]
    fn expired_startup_history_cannot_overwrite_a_newer_peer_failure() {
        let dir = TempDir::new("auto-expired-on-startup");
        let profile = dir.file("memreduct.ini");
        let wall = 1_766_560_000_000;
        let policy = AutoPolicy::from_config(false, 90, true, 30);
        let plan = CleanupRequest::new(crate::mask::DEFAULT, CleanupSource::Auto).plan();
        let report = execute(&plan, &mut FakeBackend::all_fail(STATUS_UNSUCCESSFUL));
        let peer = finished_auto_report(report.clone());
        write_auto_completion(&profile, peer.accepted().unwrap(), || (20, wall))
            .unwrap();
        let startup_wall = wall + policy.max_backoff_ms + 1;
        let mut restarted = Coordinator::with_persisted_history(
            policy, 1_000, startup_wall, None, read_auto_history(&profile).unwrap(),
        );
        assert_eq!(restarted.scheduler().consecutive_failures(), 0);

        write_auto_completion(&profile, peer.accepted().unwrap(), || (20, startup_wall + 1_000))
            .unwrap();
        let mut launch = |_: &ActiveJob| Ok(());
        let AutoEvaluation::Started { job } = restarted.evaluate_auto(2_000, None, &mut launch)
        else { panic!("expected a new failure streak"); };
        let result = restarted.complete(
            JobOutcome::from_report(job.id, report, 2_010), 2_010, None, &mut launch,
        );
        write_auto_completion(&profile, result.accepted().unwrap(), || (2_010, startup_wall + 1_010))
            .unwrap();
        assert_eq!(read_auto_history(&profile).unwrap().unwrap().consecutive_failures, 2);

        let before = fs::read(&profile).unwrap();
        assert!(!write_auto_completion(&profile, peer.accepted().unwrap(), || {
            (20 + startup_wall + 1_020 - wall, startup_wall + 1_020)
        }).unwrap().changed);
        assert_eq!(fs::read(&profile).unwrap(), before);
    }

    #[test]
    fn expired_history_stays_expired_after_clock_rollback_and_catch_up() {
        let dir = TempDir::new("auto-expired-rollback");
        let profile = dir.file("memreduct.ini");
        let wall = 1_766_560_000_000;
        write_value(&profile, AUTO_HISTORY_KEY, &format!("1:{wall}:0:3")).unwrap();
        let policy = AutoPolicy::from_config(false, 90, true, 30);
        let mut coordinator = Coordinator::with_persisted_history(
            policy, 1_000, wall + policy.max_backoff_ms + 1, None,
            read_auto_history(&profile).unwrap(),
        );
        assert_eq!(coordinator.scheduler().consecutive_failures(), 0);
        let plan = CleanupRequest::new(crate::mask::DEFAULT, CleanupSource::Auto).plan();
        let report = execute(&plan, &mut FakeBackend::all_fail(STATUS_UNSUCCESSFUL));
        let mut launch = |_: &ActiveJob| Ok(());

        for (start, finished_wall, expected_count) in [
            (1_000, wall - 10_000, 1),
            (31_005, wall + 20_005, 2),
        ] {
            let AutoEvaluation::Started { job } = coordinator.evaluate_auto(start, None, &mut launch)
            else { panic!("expected retry in the new clock epoch"); };
            let finished = start + 5;
            let result = coordinator.complete(
                JobOutcome::from_report(job.id, report.clone(), finished), finished, None, &mut launch,
            );
            write_auto_completion(&profile, result.accepted().unwrap(), || (finished, finished_wall))
                .unwrap();
            let history = read_auto_history(&profile).unwrap();
            let restarted = Coordinator::with_persisted_history(policy, 0, finished_wall, None, history);
            assert_eq!(restarted.scheduler().consecutive_failures(), expected_count);
            assert_eq!(restarted.scheduler().pause_remaining_ms(0), policy.retry_delay_ms(expected_count));
        }
    }

    #[test]
    fn an_expiry_from_an_older_clock_epoch_cannot_invalidate_merged_history() {
        let mut starting = StoredAutoHistory::default();
        starting.record_completion(100_000, 100_000, true, false, None);
        starting.record_completion(200_000, 200_000, true, false, None);
        let expiry = AutoHistoryExpiry { clock_epoch: 0, through_unix_ms: 100_000 };
        let reports = [(110_000, true, Some(expiry)), (95_000, false, None)];

        for order in [[0, 1], [1, 0]] {
            let mut stored = starting;
            for index in order {
                let (timestamp, is_auto, startup_expiry) = reports[index];
                stored.record_completion(timestamp, 120_000, is_auto, false, startup_expiry);
            }
            let text = format!("[memreduct]\n{AUTO_HISTORY_KEY}={}\n", stored.encode());
            let decoded = stored_auto_history(&parse_config_section(&text)).expect("valid rebased history");
            assert_eq!(decoded.clock_epoch, 1);
            assert_eq!(decoded.expired_auto_through, None);
            assert_eq!(decoded.failure_count(), 1, "{order:?}");
            assert_eq!(decoded.auto_cooldown_anchor(), Some(110_000));
            let previous = decoded.previous_clock.expect("retained the newer pre-rollback failure");
            assert_eq!(previous.failures.count(), 1);
            assert_eq!(previous.failures.recent[0], 200_000);
        }
    }

    #[test]
    fn late_startup_expiry_drops_the_old_clock_streak_but_not_current_failures() {
        let wall = 1_766_560_000_000;
        let text = format!("[memreduct]\n{AUTO_HISTORY_KEY}=1:{wall}:0:3\n");
        let starting = stored_auto_history(&parse_config_section(&text)).unwrap();
        let expiry = AutoHistoryExpiry { clock_epoch: 0, through_unix_ms: wall };
        let reports = [(wall - 10_000, true, Some(expiry)), (wall - 15_000, false, None)];
        for order in [[0, 1], [1, 0]] {
            let mut stored = starting;
            for index in order {
                let (timestamp, is_auto, startup_expiry) = reports[index];
                stored.record_completion(timestamp, wall - 5_000, is_auto, false, startup_expiry);
            }
            let text = format!("[memreduct]\n{AUTO_HISTORY_KEY}={}\n", stored.encode());
            let decoded = stored_auto_history(&parse_config_section(&text)).expect("valid rebased history");
            assert_eq!(decoded.clock_epoch, 1);
            assert_eq!(decoded.auto_cooldown_anchor(), Some(wall - 10_000));
            assert!(decoded.previous_clock.is_none());
            assert_eq!(decoded.failure_count(), 1, "{order:?}");
        }
    }

    #[test]
    fn late_expiry_from_two_clock_epochs_ago_cannot_change_backoff() {
        let text = format!("[memreduct]\n{AUTO_HISTORY_KEY}=1:2000000:0:3\n");
        let mut starting = stored_auto_history(&parse_config_section(&text)).unwrap();
        starting.record_completion(1_900_000, 1_900_000, true, false, None);
        assert_eq!(starting.failure_count(), 3);

        let expiry = AutoHistoryExpiry { clock_epoch: 0, through_unix_ms: 2_000_000 };
        let reports = [(1_800_000, true, Some(expiry)), (1_805_000, false, None)];
        for order in [[0, 1], [1, 0]] {
            let mut stored = starting;
            for index in order {
                let (timestamp, is_auto, startup_expiry) = reports[index];
                stored.record_completion(timestamp, 1_806_000, is_auto, false, startup_expiry);
                let text = format!("[memreduct]\n{AUTO_HISTORY_KEY}={}\n", stored.encode());
                stored = stored_auto_history(&parse_config_section(&text)).unwrap();
            }
            assert_eq!(stored.failure_count(), 1, "{order:?}");
            let policy = AutoPolicy::from_config(false, 90, true, 30);
            let restarted = Coordinator::with_persisted_history(
                policy, 0, 1_806_000, None, Some(stored.scheduler_history()),
            );
            assert_eq!(restarted.scheduler().pause_remaining_ms(0), 29_000, "{order:?}");
        }
    }

    #[test]
    fn a_second_clock_rollback_keeps_the_failures_on_the_preceding_clock() {
        let text = format!("[memreduct]\n{AUTO_HISTORY_KEY}=1:2000000:0:3\n");
        let mut stored = stored_auto_history(&parse_config_section(&text)).unwrap();
        stored.record_completion(1_900_000, 1_900_000, true, false, None);
        stored.record_completion(1_960_000, 1_960_000, true, false, None);
        assert_eq!(stored.failure_count(), 4);

        stored.record_completion(1_800_000, 1_800_000, false, false, None);
        assert_eq!(stored.clock_epoch, 2);
        assert_eq!(stored.failure_count(), 2);
        let previous = stored.previous_clock.unwrap();
        assert_eq!(&previous.failures.recent[..2], &[1_960_000, 1_900_000]);
    }

    #[test]
    fn a_second_clock_rollback_keeps_the_expired_cooldown_retired() {
        let dir = TempDir::new("auto-second-rollback");
        let profile = dir.file("memreduct.ini");
        let wall = 1_766_560_000_000;
        write_value(&profile, AUTO_HISTORY_KEY, &format!("1:{wall}:0:3")).unwrap();
        let policy = AutoPolicy::from_config(false, 90, true, 30);
        let plan = CleanupRequest::new(crate::mask::DEFAULT, CleanupSource::Auto).plan();
        let report = execute(&plan, &mut FakeBackend::all_fail(STATUS_UNSUCCESSFUL));
        let first = finished_auto_report(report.clone());
        let first_wall = wall - 100_000;
        write_auto_completion(&profile, first.accepted().unwrap(), || (20, first_wall)).unwrap();
        let history = read_auto_history(&profile).unwrap().unwrap();
        assert_eq!(history.clock_epoch, 1);
        assert_eq!(history.consecutive_failures, 3);

        let mut restarted = Coordinator::with_persisted_history(
            policy, 1_000, first_wall + policy.max_backoff_ms + 1, None, Some(history),
        );
        assert_eq!(restarted.scheduler().consecutive_failures(), 0);
        let mut launch = |_: &ActiveJob| Ok(());
        let AutoEvaluation::Started { job } = restarted.evaluate_auto(2_000, None, &mut launch)
        else { panic!("expected an automatic attempt after startup expiry"); };
        let second = restarted.complete(
            JobOutcome::from_report(job.id, report, 2_010), 2_010, None, &mut launch,
        );
        write_auto_completion(&profile, second.accepted().unwrap(), || (2_010, wall - 200_000))
            .unwrap();
        let history = read_auto_history(&profile).unwrap().unwrap();
        assert_eq!(history.clock_epoch, 2);
        assert_eq!(history.consecutive_failures, 1);
    }

    #[test]
    fn a_delayed_failure_after_clock_rollback_leaves_room_for_the_next_success() {
        let dir = TempDir::new("auto-rollback-delayed-save");
        let profile = dir.file("memreduct.ini");
        let wall = 1_766_560_000_000;
        let future = wall + 86_400_000;
        write_values(&profile, [
            (AUTO_HISTORY_KEY, format!("2:{future}:0:2:{}", future - 100)),
            (STATISTIC_LAST_REDUCT_KEY, (future / 1_000).to_string()),
        ]).unwrap();
        let plan = CleanupRequest::new(crate::mask::DEFAULT, CleanupSource::Auto).plan();
        let failure = finished_auto_report(execute(
            &plan, &mut FakeBackend::all_fail(STATUS_UNSUCCESSFUL),
        ));
        let success = finished_auto_report(execute(&plan, &mut FakeBackend::all_success()));

        // The failure finished at +5 s and was saved at +12 s. The success
        // finished at +10 s and was saved at +13 s in the second session.
        write_auto_completion(&profile, failure.accepted().unwrap(), || (7_020, wall + 12_000))
            .unwrap();
        write_auto_completion(&profile, success.accepted().unwrap(), || (3_020, wall + 13_000))
            .unwrap();
        let (statistic, history) = read_desktop_cleanup_history(&profile).unwrap();
        let history = history.unwrap();
        assert_eq!(statistic.unix_seconds, ((wall + 10_000) / 1_000) as i64);
        assert_eq!(history.strict_success_unix_ms, Some(wall + 10_000));
        assert_eq!(history.auto_finished_unix_ms, Some(wall + 10_000));
        assert_eq!(history.consecutive_failures, 0);
    }

    #[test]
    fn synthetic_success_anchor_after_rollback_does_not_hide_a_real_success() {
        let dir = TempDir::new("auto-rollback-provisional-success");
        let profile = dir.file("memreduct.ini");
        let wall = 1_766_560_000_000;
        let future = wall + 86_400_000;
        write_values(&profile, [
            (AUTO_HISTORY_KEY, format!("2:{future}:0:2:{}", future - 100)),
            (STATISTIC_LAST_REDUCT_KEY, (future / 1_000).to_string()),
        ]).unwrap();
        let plan = CleanupRequest::new(crate::mask::DEFAULT, CleanupSource::Auto).plan();
        let failure = finished_auto_report(execute(&plan, &mut FakeBackend::all_fail(STATUS_UNSUCCESSFUL)));
        let success = finished_auto_report(execute(&plan, &mut FakeBackend::all_success()));

        write_auto_completion(&profile, failure.accepted().unwrap(), || (2_020, wall + 12_000))
            .unwrap();
        write_auto_completion(&profile, success.accepted().unwrap(), || (8_020, wall + 13_000))
            .unwrap();
        let (statistic, history) = read_desktop_cleanup_history(&profile).unwrap();
        let history = history.unwrap();
        assert_eq!(statistic.unix_seconds, ((wall + 5_000) / 1_000) as i64);
        assert_eq!(history.strict_success_unix_ms, Some(wall + 5_000));
        assert_eq!(history.auto_finished_unix_ms, Some(wall + 10_000));
        assert_eq!(history.consecutive_failures, 1);
    }

    #[test]
    fn rollback_with_manual_and_auto_failures_rebases_in_completion_order() {
        let dir = TempDir::new("auto-rollback-two-sources");
        let wall = 1_766_560_000_000;
        let future = wall + 86_400_000;
        let auto_plan = CleanupRequest::new(crate::mask::DEFAULT, CleanupSource::Auto).plan();
        let auto = finished_auto_report(execute(&auto_plan, &mut FakeBackend::all_fail(STATUS_UNSUCCESSFUL)));
        let mut coordinator = Coordinator::new(AutoPolicy::default());
        let mut launch = |_: &ActiveJob| Ok(());
        let ManualRequestResult::Started { job } = coordinator.request_manual(10, &mut launch)
        else { panic!("expected a manual attempt"); };
        let manual_plan = CleanupRequest::new(crate::mask::DEFAULT, CleanupSource::Manual).plan();
        let failed = execute(&manual_plan, &mut FakeBackend::all_fail(STATUS_UNSUCCESSFUL));
        let manual = coordinator.complete(
            JobOutcome::from_report(job.id, failed, 20), 20, None, &mut launch,
        );
        let reports = [(&manual, wall + 5_000), (&auto, wall + 10_000)];

        for order in [[0, 1], [1, 0]] {
            let profile = dir.file(&format!("rollback-{order:?}.ini"));
            write_values(&profile, [
                (AUTO_HISTORY_KEY, format!("2:{future}:{}:2:{}", future - 20, future - 100)),
                (STATISTIC_LAST_REDUCT_KEY, (future / 1_000).to_string()),
            ]).unwrap();
            for index in order {
                let (report, finished_at) = reports[index];
                write_auto_completion(&profile, report.accepted().unwrap(), || {
                    (20 + wall + 12_000 - finished_at, wall + 12_000)
                }).unwrap();
            }
            let (statistic, history) = read_desktop_cleanup_history(&profile).unwrap();
            let history = history.unwrap();
            assert_eq!(statistic.unix_seconds, (future / 1_000) as i64);
            assert_eq!(history.auto_finished_unix_ms, Some(wall + 10_000));
            assert_eq!(history.external_finished_unix_ms, Some(wall + 5_000));
            assert_eq!(history.strict_success_unix_ms, Some(wall + 5_000));
            assert_eq!(history.consecutive_failures, 2);
            let restarted = Coordinator::with_persisted_history(
                AutoPolicy::default(), 0, wall + 12_000, None, Some(history),
            );
            assert_eq!(restarted.scheduler().pause_remaining_ms(0), 58_000);
        }
    }

    #[test]
    fn observed_clock_rollback_keeps_one_bounded_cooldown_and_the_c_statistic() {
        let dir = TempDir::new("auto-write-rollback");
        let profile = dir.file("memreduct.ini");
        let wall = 1_766_560_000_000;
        let previous_wall = wall + 86_400_000;
        let saved_success = (previous_wall / 1_000 - 1) as i64;
        write_values(&profile, [
            (AUTO_HISTORY_KEY, format!("2:{previous_wall}:0:2:{}", previous_wall - 1_000)),
            (STATISTIC_LAST_REDUCT_KEY, saved_success.to_string()),
        ]).unwrap();
        let plan = CleanupRequest::new(crate::mask::DEFAULT, CleanupSource::Auto).plan();
        let failure = execute(&plan, &mut FakeBackend::all_fail(STATUS_UNSUCCESSFUL));
        let completion = finished_auto_report(failure);
        assert!(write_auto_completion(
            &profile, completion.accepted().unwrap(), || (120, wall),
        ).unwrap().changed);

        let (statistic, history) = read_desktop_cleanup_history(&profile).unwrap();
        assert_eq!(statistic.unix_seconds, saved_success);
        let history = history.unwrap();
        assert_eq!(history.auto_finished_unix_ms, Some(wall - 100));
        assert_eq!(history.consecutive_failures, 2);
        let restored = Coordinator::with_persisted_history(
            AutoPolicy::from_config(false, 90, true, 30),
            1_000,
            wall + 5_000,
            Some(saved_success as u64),
            Some(history),
        );
        assert_eq!(restored.scheduler().pause_remaining_ms(1_000), 54_900);
        assert_eq!(restored.scheduler().pause_remaining_ms(55_900), 0);
        assert_eq!(
            TimerDeadlines::from_scheduler(1_000, restored.scheduler()).next_interval_deadline_ms,
            Some(1_795_900),
        );
    }

    #[test]
    fn strict_success_after_rollback_restarts_the_interval_and_clears_backoff() {
        let dir = TempDir::new("auto-success-rollback");
        let wall = 1_766_560_000_000;
        let previous_wall = wall + 86_400_000;
        let previous_success = previous_wall - 3_600_000;
        let policy = AutoPolicy::from_config(false, 90, true, 30);
        let mut launch = |_: &ActiveJob| Ok(());

        for source in [CleanupSource::Auto, CleanupSource::Manual] {
            let profile = dir.file(if source.is_auto() { "auto.ini" } else { "manual.ini" });
            write_values(&profile, [
                (AUTO_HISTORY_KEY, format!("2:{previous_wall}:{}:2:{previous_success}", previous_wall - 1)),
                (STATISTIC_LAST_REDUCT_KEY, (previous_success / 1_000).to_string()),
            ]).unwrap();
            let (statistic, history) = read_desktop_cleanup_history(&profile).unwrap();
            let restore = |now, wall_now| Coordinator::with_persisted_history(
                policy, now, wall_now, Some(statistic.unix_seconds as u64), history,
            );

            // Before any new result, a restart on the rolled-back clock
            // restores one full interval from the old strict success.
            let mut first_restart = restore(15, wall);
            assert_eq!(first_restart.evaluate_auto(60_015, None, &mut launch), AutoEvaluation::Idle);
            assert_eq!(
                TimerDeadlines::from_scheduler(60_015, first_restart.scheduler()).next_interval_deadline_ms,
                Some(15 + policy.interval_ms),
            );

            let start = 4_000_000;
            let mut live = restore(start, previous_wall + 60_000);
            assert_eq!(live.scheduler().consecutive_failures(), 2);
            let job = if source.is_auto() {
                let AutoEvaluation::Started { job } = live.evaluate_auto(start, None, &mut launch)
                else { panic!("expected a due automatic interval"); };
                job
            } else {
                let ManualRequestResult::Started { job } = live.request_manual(start, &mut launch)
                else { panic!("expected a manual attempt"); };
                job
            };
            let plan = CleanupRequest::new(crate::mask::DEFAULT, source).plan();
            let report = execute(&plan, &mut FakeBackend::all_success());
            let finished = start + 345;
            let delivered = finished + 500;
            let result = live.complete(
                JobOutcome::from_report(job.id, report, finished), delivered, None, &mut launch,
            );
            let completion = result.accepted().unwrap();
            assert!(write_auto_completion(
                &profile, completion, || {
                    // The corrected clock is first sampled with the same
                    // profile lock that protects the merge.
                    assert!(lock_profile(&profile).is_err());
                    (delivered + 10, wall + 855)
                },
            ).unwrap().changed);
            assert_eq!(live.scheduler().consecutive_failures(), 0);
            assert_eq!(live.scheduler().pause_remaining_ms(delivered), policy.min_pause_ms - 500);
            let live_due = finished + policy.interval_ms;
            assert_eq!(live.evaluate_auto(live_due - 1, None, &mut launch), AutoEvaluation::Idle);
            assert!(matches!(live.evaluate_auto(live_due, None, &mut launch), AutoEvaluation::Started { .. }));

            let (statistic, history) = read_desktop_cleanup_history(&profile).unwrap();
            assert_eq!(statistic.unix_seconds, (wall / 1_000) as i64);
            assert_eq!(history.unwrap().strict_success_unix_ms, Some(wall + 345));

            let now = 25;
            let wall_now = wall + 1_350;
            let mut restarted = Coordinator::with_persisted_history(
                policy, now, wall_now, Some(statistic.unix_seconds as u64), history,
            );
            let success_age = wall_now - (wall + 345);
            assert_eq!(restarted.scheduler().consecutive_failures(), 0);
            assert_eq!(restarted.scheduler().pause_remaining_ms(now), policy.min_pause_ms - success_age);
            let due = now + policy.interval_ms - success_age;
            assert_eq!(TimerDeadlines::from_scheduler(now, restarted.scheduler()).next_interval_deadline_ms, Some(due));
            assert_eq!(restarted.evaluate_auto(due - 1, None, &mut launch), AutoEvaluation::Idle);
            assert!(matches!(restarted.evaluate_auto(due, None, &mut launch), AutoEvaluation::Started { .. }));

            // An earlier job finished on the old clock and reached the INI
            // lock late. Reprojecting its age places it before the success.
            let saved = fs::read(&profile).unwrap();
            let auto = CleanupRequest::new(crate::mask::DEFAULT, CleanupSource::Auto).plan();
            for mut backend in [FakeBackend::all_fail(STATUS_UNSUCCESSFUL), FakeBackend::all_success()] {
                let stale = finished_auto_report(execute(&auto, &mut backend));
                assert!(!write_auto_completion(
                    &profile, stale.accepted().unwrap(), || (2_020, wall_now),
                ).unwrap().changed);
                assert_eq!(fs::read(&profile).unwrap(), saved);
            }
        }
    }

    #[test]
    fn auto_history_round_trips_failure_backoff_and_expires_after_a_forward_jump() {
        let dir = TempDir::new("auto-restart");
        let profile = dir.file("memreduct.ini");
        let wall = 1_766_560_000_000;
        write_statistic_last_reduct(&profile, (wall / 1_000 - 3_600) as i64).unwrap();
        let saved_before = read_statistic_last_reduct(&profile).unwrap();
        let policy = AutoPolicy::from_config(false, 90, true, 30);
        let plan = CleanupRequest::new(crate::mask::DEFAULT, CleanupSource::Auto).plan();
        let failure = execute(&plan, &mut FakeBackend::all_fail(STATUS_UNSUCCESSFUL));
        let mut coordinator = Coordinator::new(policy);
        let mut launch = |_: &ActiveJob| Ok(());
        let mut fail = |coordinator: &mut Coordinator, start, wall_at_start, report| {
            let AutoEvaluation::Started { job } = coordinator.evaluate_auto(start, None, &mut launch)
            else {
                panic!("expected an automatic attempt");
            };
            // A delayed UI delivery must still persist the worker finish.
            let result = coordinator.complete(
                JobOutcome::from_report(job.id, report, start + 5),
                start + 100,
                None,
                &mut launch,
            );
            write_auto_completion(
                &profile, result.accepted().unwrap(), || (start + 100, wall_at_start + 100),
            ).unwrap();
        };
        let empty = CleanupRequest::new(0x18, CleanupSource::Auto).plan();
        let no_op = execute(&empty, &mut FakeBackend::all_success());
        fail(&mut coordinator, 0, wall, no_op);
        fail(&mut coordinator, 30_005, wall + 30_005, failure.clone());
        assert_eq!(read_statistic_last_reduct(&profile).unwrap(), saved_before);
        let history = read_auto_history(&profile).unwrap();
        let restore = |now_ms, now_wall| {
            Coordinator::with_persisted_history(
                policy, now_ms, now_wall, Some(saved_before.unix_seconds as u64), history,
            )
        };
        let mut restarted = restore(500, wall + 31_010);
        assert_eq!(restarted.scheduler().consecutive_failures(), 2);
        assert_eq!(restarted.scheduler().pause_remaining_ms(500), 59_000);
        assert_eq!(
            TimerDeadlines::from_scheduler(500, restarted.scheduler()).next_backoff_expiry_ms,
            Some(59_500),
        );
        assert_eq!(restarted.scheduler().pause_remaining_ms(59_500), 0);
        fail(&mut restarted, 59_500, wall + 90_010, failure);
        assert_eq!(read_auto_history(&profile).unwrap().unwrap().consecutive_failures, 3);

        let backwards = restore(500, wall - 100_000);
        assert_eq!(backwards.scheduler().pause_remaining_ms(500), 60_000);
        assert_eq!(backwards.scheduler().pause_remaining_ms(60_500), 0);
        let far_forward = restore(500, wall + 86_400_000);
        assert_eq!(far_forward.scheduler().consecutive_failures(), 0);
        assert_eq!(far_forward.scheduler().pause_remaining_ms(500), 0);
        assert_eq!(only_file_in(&dir), vec!["memreduct.ini"]);
    }

    #[test]
    fn external_results_keep_or_reset_auto_backoff_and_busy_leaves_the_file_untouched() {
        let dir = TempDir::new("auto-external");
        let profile = dir.file("memreduct.ini");
        let wall = 1_766_560_000_000;
        let policy = AutoPolicy::from_config(false, 90, true, 30);
        write_value(&profile, AUTO_HISTORY_KEY, &format!("1:{wall}:0:2")).unwrap();
        let mut coordinator = Coordinator::with_persisted_history(
            policy, 1_000, wall + 1_000, None, read_auto_history(&profile).unwrap(),
        );
        let mut launch = |_: &ActiveJob| Ok(());
        let plan = CleanupRequest::new(crate::mask::DEFAULT, CleanupSource::Manual).plan();

        let ManualRequestResult::Started { job } = coordinator.request_manual(1_000, &mut launch)
        else {
            panic!("expected a manual attempt");
        };
        let busy = coordinator.complete(
            JobOutcome::not_started(job.id, StartFailure::LockBusy, 1_001),
            1_001,
            None,
            &mut launch,
        );
        let before = fs::read(&profile).unwrap();
        assert!(!write_auto_completion(&profile, busy.accepted().unwrap(), || panic!("Busy must not read the clock"))
            .unwrap().changed);
        assert_eq!(fs::read(&profile).unwrap(), before);

        for (now, report, expected_failures, expected_pause) in [
            (2_000, execute(&plan, &mut FakeBackend::all_fail(STATUS_UNSUCCESSFUL)), 2, 58_000),
            (3_000, execute(&plan, &mut FakeBackend::all_success()), 0, 30_000),
        ] {
            let ManualRequestResult::Started { job } = coordinator.request_manual(now, &mut launch)
            else {
                panic!("expected a manual attempt");
            };
            let result = coordinator.complete(
                JobOutcome::from_report(job.id, report, now), now, None, &mut launch,
            );
            assert!(write_auto_completion(&profile, result.accepted().unwrap(), || (now, wall + now))
                .unwrap().changed);
            let stat = read_statistic_last_reduct(&profile).unwrap();
            if expected_failures > 0 {
                assert_eq!(stat.status, StatisticStatus::Missing);
            } else {
                assert_eq!(stat.unix_seconds, ((wall + now) / 1_000) as i64);
            }
            let restarted = Coordinator::with_persisted_history(
                policy, 5, wall + now, None, read_auto_history(&profile).unwrap(),
            );
            assert_eq!(restarted.scheduler().consecutive_failures(), expected_failures);
            assert_eq!(restarted.scheduler().pause_remaining_ms(5), expected_pause);
        }
    }

    fn startup_history(profile: &Path) -> StartupHistory {
        crate::g2_config::load_startup(&crate::config::ProfileEnvironment {
            explicit: Some(profile.to_owned()),
            ..Default::default()
        }).1
    }

    #[test]
    fn manual_results_cannot_replace_invalid_or_newer_scheduling_history() {
        let dir = TempDir::new("schedule-protect");
        let profile = dir.file("memreduct.ini");
        let mut coordinator = Coordinator::new(AutoPolicy::default());
        let mut launch = |_: &ActiveJob| Ok(());
        let plan = CleanupRequest::new(crate::mask::DEFAULT, CleanupSource::Manual).plan();
        for (now, report) in [
            (10, execute(&plan, &mut FakeBackend::all_success())),
            (20, execute(&plan, &mut FakeBackend::all_fail(STATUS_UNSUCCESSFUL))),
        ] {
            let ManualRequestResult::Started { job } = coordinator.request_manual(now, &mut launch)
            else {
                panic!("expected a manual attempt");
            };
            let result = coordinator.complete(
                JobOutcome::from_report(job.id, report, now), now, None, &mut launch,
            );
            for (key, value) in [
                (AUTO_HISTORY_KEY, "broken"),
                (AUTO_HISTORY_KEY, "9:42:0:1"),
                (STATISTIC_LAST_REDUCT_KEY, "18446744073709551616"),
                (STATISTIC_LAST_REDUCT_KEY, ""),
            ] {
                let original = format!("[memreduct]\nAutoreductIntervalEnable=1\n{key}={value}\n");
                fs::write(&profile, &original).unwrap();
                let before = startup_history(&profile).unwrap_err();
                let saved = write_auto_completion(&profile, result.accepted().unwrap(), || {
                    (now, 1_766_560_000_000 + now)
                });
                assert!(matches!(saved, Err(StoreError::InvalidValue { key: ref k, .. }) if k == key));
                assert_eq!(fs::read(&profile).unwrap(), original.as_bytes());
                assert_eq!(startup_history(&profile), Err(before));
            }
        }
        assert_eq!(only_file_in(&dir), vec!["memreduct.ini"]);
    }

    #[test]
    fn schedule_distinguishes_fresh_profiles_broken_history_and_read_failures() {
        let dir = TempDir::new("schedule-read");
        let profile = dir.file("memreduct.ini");
        assert_eq!(startup_history(&profile), Ok((None, None)));
        assert_eq!(startup_history(dir.path()), Err(HistoryProblem::Unreadable));
        fs::write(&profile, b"[memreduct]\nAutoreductIntervalEnable=1\n").unwrap();
        assert_eq!(startup_history(&profile), Ok((None, None)));
        fs::write(&profile, b"[memreduct]\nReductMask2=1\0").unwrap();
        assert_eq!(startup_history(&profile), Err(HistoryProblem::Unreadable));
        fs::write(&profile, [0xfe, 0xff, 0, 0]).unwrap();
        assert_eq!(startup_history(&profile), Err(HistoryProblem::Unreadable));

        for invalid in ["", "broken", "1:0:2:1", "3:0:0", "9:42:0:1"] {
            let original = format!("[memreduct]\nStatisticLastReduct=42\nRustPreviewAutoHistory={invalid}\n");
            fs::write(&profile, &original).unwrap();
            assert_eq!(startup_history(&profile), Err(HistoryProblem::InvalidAutoHistory));
            assert_eq!(read_auto_history(&profile).unwrap(), None);
            assert_eq!(read_statistic_last_reduct(&profile).unwrap().unix_seconds, 42);
            assert_eq!(fs::read_to_string(&profile).unwrap(), original);
        }
        for invalid in ["", "oops", "-1", "+", "0x", "9223372036854775808", "18446744073709551616"] {
            fs::write(&profile, format!("[memreduct]\nStatisticLastReduct={invalid}\n")).unwrap();
            assert_eq!(startup_history(&profile), Err(HistoryProblem::InvalidStatistic));
        }
        for (value, expected) in [("0", 0), ("+42", 42), ("0x2a", 42), ("0o52", 42)] {
            let good = format!("[memreduct]\nStatisticLastReduct={value}\nRustPreviewAutoHistory=1:60000:0:2\n");
            fs::write(&profile, good).unwrap();
            let (seed, history) = startup_history(&profile).unwrap();
            assert_eq!(seed, Some(expected));
            assert_eq!(history.unwrap().consecutive_failures, 2);
        }
    }

    #[test]
    fn old_or_malformed_history_retains_the_legacy_seed_without_inventing_a_failure() {
        let dir = TempDir::new("auto-legacy");
        let profile = dir.file("memreduct.ini");
        let wall = 1_766_560_000_000;
        let statistic = wall / 1_000 - 10;
        write_statistic_last_reduct(&profile, statistic as i64).unwrap();
        assert_eq!(read_auto_history(&profile).unwrap(), None);
        let legacy = ["", "2:4:5:6", "1:0:2:1", "1:42:0:4294967296", "1:4:5:6:7"];
        let malformed = [
            "0:0:1:0:0:0:0:0:0:", "4:0:5:0:0:0:0:0:0:", "4:0:0:1:0:0:0:0:0:",
            "4:0:0:0:0:0:5:2:0:", "4:0:2:0:0:0:0:0:1:2",
            "4:0:0:0:0:0:0:0:2:3,3", "7:0:0:0:0:0:0:0:7:7,6,5,4,3,2,1",
            "100000:0:100000:0:0:0:99000:3:0:", "100000:0:90000:0:0:0:0:0:1:",
        ];
        let values = legacy.into_iter().map(str::to_owned)
            .chain(malformed.into_iter().map(|value| format!("3:{value}:0:0:0:0:0:")));
        for value in values {
            write_value(&profile, AUTO_HISTORY_KEY, &value).unwrap();
            let history = read_auto_history(&profile).unwrap();
            assert_eq!(history, None);
            let coordinator = Coordinator::with_persisted_history(
                AutoPolicy::default(), 100_000, wall, Some(statistic), history,
            );
            assert_eq!(coordinator.scheduler().last_success_ms(), Some(90_000));
            assert_eq!(coordinator.scheduler().consecutive_failures(), 0);
            assert_eq!(coordinator.scheduler().pause_remaining_ms(100_000), 20_000);
        }
    }

    // ------------------------------------------------------------------
    // StatisticLastReduct reader
    // ------------------------------------------------------------------

    #[test]
    fn statistic_statuses_cover_missing_empty_invalid_and_valid() {
        let dir = TempDir::new("stat-status");
        let profile = dir.file("memreduct.ini");

        assert_eq!(
            read_statistic_last_reduct(&profile).unwrap_err(),
            ProfileError::NotFound
        );

        write_file(&profile, b"[other]\nOld=1\n");
        let read = read_statistic_last_reduct(&profile).unwrap();
        assert_eq!(read.unix_seconds, 0);
        assert_eq!(read.status, StatisticStatus::Missing);
        assert_eq!(read.raw, None);
        assert!(!read.section_present);

        write_file(&profile, b"[memreduct]\nLanguage=Deutsch\n");
        let read = read_statistic_last_reduct(&profile).unwrap();
        assert_eq!(read.unix_seconds, 0);
        assert_eq!(read.status, StatisticStatus::Missing);
        assert_eq!(read.raw, None);
        assert!(read.section_present);

        write_file(&profile, b"[memreduct]\nStatisticLastReduct=\n");
        let read = read_statistic_last_reduct(&profile).unwrap();
        assert_eq!(read.unix_seconds, 0);
        assert_eq!(read.status, StatisticStatus::Empty);
        assert_eq!(read.raw.as_deref(), Some(""));
        assert!(read.section_present);

        write_file(
            &profile,
            b"[memreduct]\n  StatisticLastReduct  =  1700000000  \n",
        );
        let read = read_statistic_last_reduct(&profile).unwrap();
        assert_eq!(read.unix_seconds, 1_700_000_000);
        assert_eq!(read.status, StatisticStatus::FromProfile);
        assert_eq!(read.raw.as_deref(), Some("1700000000"));
        assert!(read.section_present);

        write_file(&profile, b"[memreduct]\nStatisticLastReduct=12 apples\n");
        let read = read_statistic_last_reduct(&profile).unwrap();
        assert_eq!(read.unix_seconds, 0, "C's invalid integer result is zero");
        assert_eq!(read.status, StatisticStatus::Invalid);
        assert_eq!(read.raw.as_deref(), Some("12 apples"));

        write_file(
            &profile,
            b"[memreduct]\nStatisticLastReduct=10\nstatisticlastreduct=20\n",
        );
        let read = read_statistic_last_reduct(&profile).unwrap();
        assert_eq!(read.unix_seconds, 10, "first occurrence wins");
        assert_eq!(read.status, StatisticStatus::FromProfile);
        assert_eq!(read.raw.as_deref(), Some("10"));
    }

    #[test]
    fn statistic_reader_follows_c_integer_forms_and_signed_long_long() {
        let dir = TempDir::new("stat-forms");
        let profile = dir.file("memreduct.ini");
        for (literal, expected) in [
            ("0x10", 16),
            ("0o17", 15),
            ("0b101", 5),
            ("-5", -5),
            ("+7", 7),
            ("0xFFFFFFFFFFFFFFFF", -1),
            ("9223372036854775808", i64::MIN),
        ] {
            write_file(
                &profile,
                format!("[memreduct]\nStatisticLastReduct={literal}\n").as_bytes(),
            );
            let read = read_statistic_last_reduct(&profile).unwrap();
            assert_eq!(read.status, StatisticStatus::FromProfile, "{literal}");
            assert_eq!(read.unix_seconds, expected, "{literal}");
            assert_eq!(read.raw.as_deref(), Some(literal));
        }
    }

    #[test]
    fn statistic_reader_accepts_utf16le_and_reports_bad_encoding() {
        let dir = TempDir::new("stat-encoding");
        let profile = dir.file("memreduct.ini");
        write_file(
            &profile,
            &utf16le_with_bom("[memreduct]\nStatisticLastReduct=1700000055\n"),
        );
        let read = read_statistic_last_reduct(&profile).unwrap();
        assert_eq!(read.unix_seconds, 1_700_000_055);
        assert_eq!(read.status, StatisticStatus::FromProfile);

        write_file(&profile, &[0xFF, 0xFE, 0x5B]);
        assert_eq!(
            read_statistic_last_reduct(&profile).unwrap_err(),
            ProfileError::InvalidEncoding("UTF-16LE")
        );
        write_file(&profile, &[0xFE, 0xFF, 0x00, 0x5B]);
        assert_eq!(
            read_statistic_last_reduct(&profile).unwrap_err(),
            ProfileError::UnsupportedEncoding
        );
    }

    // ------------------------------------------------------------------
    // Writer: preservation and placement
    // ------------------------------------------------------------------

    #[test]
    fn writer_updates_one_key_and_preserves_unknown_content_comments_and_crlf() {
        let dir = TempDir::new("preserve-one");
        let profile = dir.file("memreduct.ini");
        let before = "; top comment\r\n[Other]\r\nName=Привет\r\n[other]\r\nX=1\r\n[memreduct]\r\n; note\r\nStatisticLastReduct=111\r\nLanguage=Deutsch\r\n[tail]\r\nT=2\r\n";
        write_file(&profile, before.as_bytes());

        let outcome = write_value(&profile, "StatisticLastReduct", "222").unwrap();
        assert!(outcome.changed);
        assert!(!outcome.created_file);
        assert!(!outcome.created_section);
        let after = decode_profile_bytes(&fs::read(&profile).unwrap()).unwrap();
        assert_eq!(after, before.replace("StatisticLastReduct=111", "StatisticLastReduct=222"));
        assert_eq!(read_statistic_last_reduct(&profile).unwrap().unix_seconds, 222);
        assert_eq!(only_file_in(&dir), vec!["memreduct.ini"], "no temp file left");
    }

    #[test]
    fn writer_inserts_and_updates_ascii_key_without_changing_nbsp_keys() {
        let dir = TempDir::new("nbsp-key");
        let profile = dir.file("memreduct.ini");
        let original = "[memreduct]\r\n\u{a0}IsStartMinimized=73\r\nIsStartMinimized\u{a0}=74\r\n";
        let before = encode_text(TextEncoding::Utf16LeBom, original);
        write_file(&profile, &before);

        for value in ["1", "0"] {
            let outcome = write_value(&profile, "IsStartMinimized", value).unwrap();
            assert!(outcome.changed);
            let actual = fs::read(&profile).unwrap();
            let expected = format!("{original}IsStartMinimized={value}\r\n");
            assert_eq!(actual, encode_text(TextEncoding::Utf16LeBom, &expected));
        }
    }

    #[test]
    fn writer_replaces_a_value_with_nbsp_instead_of_skipping_the_write() {
        let dir = TempDir::new("nbsp-value");
        let profile = dir.file("memreduct.ini");
        let before = "[memreduct]\r\nReductMask2=0x3B\u{a0}\r\n";
        write_file(&profile, &encode_text(TextEncoding::Utf16LeBom, before));

        assert!(write_value(&profile, "ReductMask2", "0x3B").unwrap().changed);
        let expected = "[memreduct]\r\nReductMask2=0x3B\r\n";
        assert_eq!(fs::read(&profile).unwrap(), encode_text(TextEncoding::Utf16LeBom, expected));
    }

    #[test]
    fn writer_updates_and_inserts_several_keys_in_order_with_lf() {
        let dir = TempDir::new("multi");
        let profile = dir.file("memreduct.ini");
        write_file(
            &profile,
            b"[memreduct]\nFirst=1\nSecond=2\n[Other]\nX=keep\n",
        );
        let outcome = write_values(
            &profile,
            [
                ("First", "10"),
                ("Inserted", "a=b"),
                ("Second", "20"),
                ("Last", "x"),
            ],
        )
        .unwrap();
        assert!(outcome.changed);
        assert!(!outcome.created_section);
        assert_eq!(
            fs::read_to_string(&profile).unwrap(),
            "[memreduct]\nFirst=10\nSecond=20\nInserted=a=b\nLast=x\n[Other]\nX=keep\n"
        );
        // Values with '=' are literal: everything after the first '=' is value.
        let read = parse_config_section(&fs::read_to_string(&profile).unwrap());
        assert_eq!(
            read.entries
                .iter()
                .find(|(key, _)| key == "Inserted")
                .map(|(_, value)| value.as_str()),
            Some("a=b")
        );
        // The write was one replacement: no sibling temp remains.
        assert_eq!(only_file_in(&dir), vec!["memreduct.ini"]);
    }

    #[test]
    fn writer_preserves_per_line_endings_and_missing_final_newline() {
        let dir = TempDir::new("mixed-eol");
        let profile = dir.file("memreduct.ini");
        write_file(&profile, b"[memreduct]\r\nA=1\nB=2\r\nC=3");
        let outcome = write_value(&profile, "B", "20").unwrap();
        assert!(outcome.changed);
        assert_eq!(
            fs::read(&profile).unwrap(),
            b"[memreduct]\r\nA=1\nB=20\r\nC=3",
            "in-place update keeps the last line without a final newline"
        );

        let outcome = write_value(&profile, "New", "4").unwrap();
        assert!(outcome.changed);
        assert_eq!(
            fs::read(&profile).unwrap(),
            b"[memreduct]\r\nA=1\nB=20\r\nC=3\r\nNew=4\r\n",
            "new line uses the first (CRLF) ending; mixed existing endings stay"
        );
    }

    #[test]
    fn writer_appends_a_missing_section_and_creates_a_missing_file() {
        let dir = TempDir::new("append-section");
        let profile = dir.file("existing.ini");
        write_file(&profile, b"; c\n[other]\nX=1");
        let outcome = write_value(&profile, "StatisticLastReduct", "200").unwrap();
        assert!(outcome.changed);
        assert!(!outcome.created_file);
        assert!(outcome.created_section);
        assert_eq!(
            fs::read_to_string(&profile).unwrap(),
            "; c\n[other]\nX=1\n[memreduct]\nStatisticLastReduct=200\n"
        );

        let missing = dir.file("missing.ini");
        let outcome = write_statistic_last_reduct(&missing, 123).unwrap();
        assert!(outcome.changed);
        assert!(outcome.created_file);
        assert!(outcome.created_section);
        assert_eq!(
            fs::read(&missing).unwrap(),
            b"[memreduct]\r\nStatisticLastReduct=123\r\n",
            "new file is UTF-8 (no BOM) with CRLF"
        );
        let read = read_statistic_last_reduct(&missing).unwrap();
        assert_eq!(read.unix_seconds, 123);
        assert_eq!(read.status, StatisticStatus::FromProfile);
    }

    #[test]
    fn writer_preserves_unicode_text_in_a_c_compatible_encoding() {
        let dir = TempDir::new("encodings");
        let text = "[memreduct]\r\n; комментарий\r\nName=Привет\nStatisticLastReduct=1\r\n[Other]\r\nK=значение\r\n";
        let ascii = "[memreduct]\r\nStatisticLastReduct=1\r\n";
        let mut utf8_bom = vec![0xEF, 0xBB, 0xBF];
        utf8_bom.extend_from_slice(ascii.as_bytes());
        for (name, original, expected_text) in [
            ("utf8.ini", text.as_bytes().to_vec(), text),
            ("utf8-bom.ini", utf8_bom, ascii),
            ("utf16.ini", utf16le_with_bom(text), text),
        ] {
            let profile = dir.file(name);
            write_file(&profile, &original);
            assert!(!write_value(&profile, "StatisticLastReduct", "1").unwrap().changed);
            assert_eq!(fs::read(&profile).unwrap(), original, "{name}");
            assert!(write_value(&profile, "StatisticLastReduct", "2").unwrap().changed);
            let after = fs::read(&profile).unwrap();
            assert_eq!(after, utf16le_with_bom(&expected_text.replace("StatisticLastReduct=1", "StatisticLastReduct=2")), "{name}");
            assert_eq!(read_statistic_last_reduct(&profile).unwrap().unix_seconds, 2);
        }

        let missing = dir.file("new-unicode.ini");
        assert!(write_value(&missing, "Language", "Русский").unwrap().created_file);
        assert_eq!(
            fs::read(&missing).unwrap(),
            utf16le_with_bom("[memreduct]\r\nLanguage=Русский\r\n")
        );
    }

    #[test]
    fn nul_profiles_are_rejected_without_writing_or_importing() {
        let dir = TempDir::new("profile-nul");
        let source = dir.file("source.ini");
        let destination = dir.file("preview.ini");
        let nul = "[memreduct]\nReductMask2=1\0\n";
        for (original, encoding) in [
            (utf16le_with_bom("[memreduct]\nReductMask2=1\n")[2..].to_vec(), "UTF-8"),
            (nul.as_bytes().to_vec(), "UTF-8"),
            (utf16le_with_bom(nul), "UTF-16LE"),
        ] {
            write_file(&source, &original);
            let problem = ProfileError::InvalidEncoding(encoding);
            assert_eq!(read_profile_file(&source), Err(problem.clone()));
            let error = StoreError::Profile(problem);
            assert_eq!(write_value(&source, "AlwaysOnTop", "1"), Err(error.clone()));
            assert_eq!(import_profile_copy(&source, &destination), Err(error));
            assert_eq!(fs::read(&source).unwrap(), original);
            assert_eq!(only_file_in(&dir), vec!["source.ini"]);
        }
    }

    #[test]
    fn import_validates_source_and_publishes_an_exact_copy_once() {
        let dir = TempDir::new("import");
        let source = dir.file("source.ini");
        let destination = dir.file("preview.ini");
        let original = utf16le_with_bom("; keep\r\n[memreduct]\r\nAlwaysOnTop=0\n[Other]\r\nK=first");
        write_file(&source, &original);
        import_profile_copy(&source, &destination).unwrap();
        assert_eq!(fs::read(&destination).unwrap(), original);

        write_file(&source, b"[memreduct]\nAlwaysOnTop=1\n");
        assert!(matches!(
            import_profile_copy(&source, &destination),
            Err(StoreError::Io { kind: ErrorKind::AlreadyExists, .. })
        ));
        assert_eq!(fs::read(&destination).unwrap(), original);

        write_file(&source, &[0xFE, 0xFF, 0x00, 0x5B]);
        let invalid_destination = dir.file("invalid.ini");
        assert_eq!(
            import_profile_copy(&source, &invalid_destination),
            Err(StoreError::Profile(ProfileError::UnsupportedEncoding))
        );
        assert!(!invalid_destination.exists());
        assert_eq!(only_file_in(&dir), vec!["preview.ini", "source.ini"]);
    }

    #[cfg(windows)]
    #[test]
    fn explicit_ansi_import_preserves_text_even_when_the_bytes_are_valid_utf8() {
        let legacy = b"[memreduct]\r\nLanguage=English\r\n[Other]\r\nName=\xc2\xa9\r\n";
        let Some(expected) = crate::win::decode_legacy_ansi(legacy) else { return; };
        let dir = TempDir::new("explicit-ansi");
        let source = dir.file("source.ini");
        let destination = dir.file("preview.ini");
        write_file(&source, legacy);

        import_ansi_profile(&source, &destination).unwrap();
        assert_eq!(fs::read(&source).unwrap(), legacy);
        assert_eq!(fs::read(&destination).unwrap(), utf16le_with_bom(&expected));
        assert!(matches!(
            import_ansi_profile(&source, &destination),
            Err(StoreError::Io { kind: ErrorKind::AlreadyExists, .. }),
        ));

        let marked = dir.file("already-unicode.ini");
        write_file(&marked, &utf16le_with_bom(&expected));
        let invalid = dir.file("invalid-import.ini");
        assert!(matches!(
            import_ansi_profile(&marked, &invalid),
            Err(StoreError::Io { kind: ErrorKind::InvalidData, .. }),
        ));
        assert!(!invalid.exists());
    }

    #[test]
    fn write_and_import_observe_the_same_nonblocking_profile_lock() {
        let dir = TempDir::new("contention");
        let source = dir.file("source.ini");
        let destination = dir.file("preview.ini");
        let original = b"[memreduct]\r\nAlwaysOnTop=0\r\n";
        write_file(&source, original);

        let lock = lock_profile(&destination).unwrap();
        for error in [
            write_value(&destination, "AlwaysOnTop", "1").unwrap_err(),
            import_profile_copy(&source, &destination).unwrap_err(),
        ] {
            assert!(error.to_string().contains("profile write lock"));
        }
        assert!(!destination.exists());
        drop(lock);

        import_profile_copy(&source, &destination).unwrap();
        assert!(write_value(&destination, "AlwaysOnTop", "1").unwrap().changed);
        assert_eq!(fs::read(&source).unwrap(), original);
        assert_eq!(only_file_in(&dir), vec!["preview.ini", "source.ini"]);
    }

    #[cfg(windows)]
    #[test]
    fn ansi_profile_preserves_unknown_lines_and_converts_only_on_change() {
        let Some(byte) = (0x80..=0xFF).find(|&byte| crate::win::decode_legacy_ansi(&[byte]).is_some()) else {
            // Windows can use UTF-8 as ACP. There is no separate legacy
            // encoding to convert in that configuration.
            return;
        };
        let dir = TempDir::new("ansi-preservation");
        let profile = dir.file("memreduct.ini");
        let mut bytes = b"; comment\r\n[memreduct]\r\nAlwaysOnTop=0\nUnrecognized=".to_vec();
        bytes.push(byte);
        bytes.extend_from_slice(b"\r\n[Unrecognized section]\r\nName=untouched");
        let before = crate::win::decode_legacy_ansi(&bytes).unwrap();
        write_file(&profile, &bytes);

        let imported = dir.file("imported.ini");
        import_profile_copy(&profile, &imported).unwrap();
        assert_eq!(fs::read(&imported).unwrap(), bytes);
        assert!(!write_value(&profile, "AlwaysOnTop", "0").unwrap().changed);
        assert_eq!(fs::read(&profile).unwrap(), bytes);
        assert!(write_values(&profile, [("AlwaysOnTop", "1"), ("Language", "Deutsch")]).unwrap().changed);
        let actual = fs::read(&profile).unwrap();
        let expected = before
            .replace("AlwaysOnTop=0", "AlwaysOnTop=1")
            .replace("[Unrecognized section]", "Language=Deutsch\r\n[Unrecognized section]");
        assert!(actual.starts_with(&[0xFF, 0xFE]));
        assert_eq!(decode_profile_bytes(&actual).unwrap(), expected);
        assert_eq!(only_file_in(&dir), vec!["imported.ini", "memreduct.ini"]);
    }

    #[test]
    fn duplicate_policy_uses_first_section_first_key_and_keeps_shadowed_lines() {
        let dir = TempDir::new("duplicates");
        let profile = dir.file("memreduct.ini");
        let before = "[ memreduct ] ; settings\r\nA=1\r\nA=2\r\n[other]\r\nX=9\r\n[memreduct]\r\nB=3\r\nA=4\r\n";
        write_file(&profile, before.as_bytes());
        let outcome = write_values(&profile, [("a", "10"), ("B", "30"), ("C", "5")]).unwrap();
        assert!(outcome.changed);
        assert_eq!(
            fs::read_to_string(&profile).unwrap(),
            "[ memreduct ] ; settings\r\nA=10\r\nA=2\r\nB=30\r\nC=5\r\n[other]\r\nX=9\r\n[memreduct]\r\nB=3\r\nA=4\r\n"
        );
        // The reader's first-occurrence rule now sees the new first-section keys.
        let read = read_statistic_last_reduct(&profile).unwrap();
        assert_eq!(read.status, StatisticStatus::Missing, "only B/A were written");
        let section = parse_config_section(&fs::read_to_string(&profile).unwrap());
        assert_eq!(section.entries.iter().find(|(key, _)| key == "A").map(|(_, value)| value.as_str()), Some("10"));
        assert_eq!(section.entries.iter().find(|(key, _)| key == "B").map(|(_, value)| value.as_str()), Some("30"));
    }

    #[test]
    fn repeated_update_key_last_wins_and_equal_value_is_a_noop() {
        let dir = TempDir::new("last-wins");
        let missing = dir.file("new.ini");
        let outcome = write_values(&missing, [("A", "1"), ("a", "2")]).unwrap();
        assert!(outcome.changed && outcome.created_file && outcome.created_section);
        assert_eq!(fs::read_to_string(&missing).unwrap(), "[memreduct]\r\nA=2\r\n");

        let before = fs::read(&missing).unwrap();
        let outcome = write_value(&missing, "A", "2").unwrap();
        assert!(!outcome.changed);
        assert_eq!(fs::read(&missing).unwrap(), before);

        let spaced = dir.file("spaced.ini");
        write_file(&spaced, b"[memreduct]\r\nA = 1 \r\n");
        let outcome = write_value(&spaced, "A", "1").unwrap();
        assert!(!outcome.changed, "equal trimmed value keeps original formatting");
        assert_eq!(fs::read(&spaced).unwrap(), b"[memreduct]\r\nA = 1 \r\n");

        let outcome = write_values(&spaced, std::iter::empty::<(&str, &str)>()).unwrap();
        assert_eq!(outcome, IniWriteOutcome::default());

        let never_created = dir.file("empty-batch.ini");
        let outcome = write_values(&never_created, std::iter::empty::<(&str, &str)>()).unwrap();
        assert_eq!(outcome, IniWriteOutcome::default());
        assert!(!never_created.exists(), "an empty batch does not create a file");
    }

    // ------------------------------------------------------------------
    // Writer: errors, atomicity, explicit-write contract
    // ------------------------------------------------------------------

    #[test]
    fn invalid_keys_values_and_batches_leave_the_file_untouched() {
        let dir = TempDir::new("validation");
        let profile = dir.file("memreduct.ini");
        let before = b"[memreduct]\r\nA=1\r\n";
        write_file(&profile, before);

        for key in ["", " A", "A ", "A=B", "A\nB", "[A]", ";A", "#A"] {
            let error = write_value(&profile, key, "new").unwrap_err();
            assert!(matches!(error, StoreError::InvalidKey { .. }), "key {key:?}");
            assert_eq!(fs::read(&profile).unwrap(), before, "key {key:?}");
        }
        for value in ["x\ny", "x\r\ny", "x\0y"] {
            let error = write_value(&profile, "A", value).unwrap_err();
            assert!(matches!(error, StoreError::InvalidValue { .. }), "value {value:?}");
            assert_eq!(fs::read(&profile).unwrap(), before, "value {value:?}");
        }

        // Validation of the whole batch happens before any write: the first
        // valid update must not be applied when a later entry is invalid.
        let error = write_values(&profile, [("A", "2"), ("B", "ok"), ("C", "bad\nvalue")])
            .unwrap_err();
        assert!(matches!(error, StoreError::InvalidValue { .. }));
        assert_eq!(fs::read(&profile).unwrap(), before);
        assert_eq!(only_file_in(&dir), vec!["memreduct.ini"]);
    }

    #[test]
    fn unsupported_encoding_and_io_errors_do_not_modify_anything() {
        let dir = TempDir::new("write-errors");
        let profile = dir.file("utf16be.ini");
        let before = [0xFE, 0xFF, 0x00, 0x5B, 0x00, 0x6D, 0x00, 0x65];
        write_file(&profile, &before);
        let error = write_value(&profile, "A", "1").unwrap_err();
        assert!(matches!(
            error,
            StoreError::Profile(ProfileError::UnsupportedEncoding)
        ));
        assert_eq!(fs::read(&profile).unwrap(), before);

        let missing_parent = dir.path().join("no-such-dir").join("memreduct.ini");
        let error = write_value(&missing_parent, "A", "1").unwrap_err();
        assert!(matches!(error, StoreError::Io { .. }), "error: {error:?}");
        assert!(!missing_parent.exists());
        assert_eq!(only_file_in(&dir), vec!["utf16be.ini"]);
    }

    #[cfg(windows)]
    #[test]
    fn denied_replacement_keeps_the_profile_and_allows_a_retry() {
        use std::os::windows::fs::OpenOptionsExt;

        const FILE_SHARE_READ: u32 = 1;
        let dir = TempDir::new("replace-conflict");
        let profile = dir.file("memreduct.ini");
        let before = b"[memreduct]\r\nIsStartMinimized=0\r\n";
        write_file(&profile, before);
        let reader = OpenOptions::new().read(true).share_mode(FILE_SHARE_READ).open(&profile).unwrap();

        assert!(matches!(write_value(&profile, "IsStartMinimized", "1"), Err(StoreError::Io { .. })));
        assert_eq!(fs::read(&profile).unwrap(), before);
        assert_eq!(only_file_in(&dir), vec!["memreduct.ini"]);

        drop(reader);
        assert!(write_value(&profile, "IsStartMinimized", "1").unwrap().changed);
        assert_eq!(fs::read(&profile).unwrap(), b"[memreduct]\r\nIsStartMinimized=1\r\n");
    }

    #[cfg(windows)]
    #[test]
    fn replacing_an_ini_keeps_its_named_stream() {
        use std::os::windows::fs::MetadataExt;

        let dir = TempDir::new("replace-stream");
        let profile = dir.file("memreduct.ini");
        write_file(&profile, b"[memreduct]\r\nIsStartMinimized=0\r\n");
        let created = fs::metadata(&profile).unwrap().creation_time();
        let mut stream = profile.as_os_str().to_os_string();
        stream.push(":memreduct-test");
        let stream = PathBuf::from(stream);
        match fs::write(&stream, b"existing metadata") {
            // Some supported filesystems have no named streams.
            Err(error) if matches!(error.raw_os_error(), Some(1 | 50 | 123)) => return,
            result => result.unwrap(),
        }

        assert!(write_value(&profile, "IsStartMinimized", "1").unwrap().changed);
        assert_eq!(fs::read(&profile).unwrap(), b"[memreduct]\r\nIsStartMinimized=1\r\n");
        assert_eq!(fs::read(&stream).unwrap(), b"existing metadata");
        assert_eq!(fs::metadata(&profile).unwrap().creation_time(), created);
        assert_eq!(only_file_in(&dir), vec!["memreduct.ini"]);
    }

    #[cfg(windows)]
    #[test]
    fn a_partial_replacement_restores_the_backup_without_overwriting_a_new_profile() {
        const ERROR_UNABLE_TO_MOVE_REPLACEMENT_2: i32 = 1177;
        let dir = TempDir::new("replace-restore");
        let profile = dir.file("memreduct.ini");
        let backup = dir.file("previous.ini");
        write_file(&backup, b"old profile");
        let error = windows_file::recover_partial_replace(
            io::Error::from_raw_os_error(ERROR_UNABLE_TO_MOVE_REPLACEMENT_2), &profile, &backup,
        );
        assert_eq!(error.raw_os_error(), Some(ERROR_UNABLE_TO_MOVE_REPLACEMENT_2));
        assert_eq!(fs::read(&profile).unwrap(), b"old profile");
        assert!(!backup.exists());

        write_file(&backup, b"previous version");
        write_file(&profile, b"new file at the same path");
        let error = windows_file::recover_partial_replace(
            io::Error::from_raw_os_error(ERROR_UNABLE_TO_MOVE_REPLACEMENT_2), &profile, &backup,
        );
        assert!(error.to_string().contains(&backup.display().to_string()));
        assert_eq!(fs::read(&profile).unwrap(), b"new file at the same path");
        assert_eq!(fs::read(&backup).unwrap(), b"previous version");
    }

    #[cfg(windows)]
    #[test]
    fn a_long_profile_path_can_be_created_and_replaced() {
        let dir = TempDir::new("replace-long-path");
        let mut parent = dir.path().to_owned();
        for _ in 0..4 {
            parent.push("long-profile-directory-".repeat(4));
        }
        fs::create_dir_all(&parent).unwrap();
        let profile = parent.join("memreduct.ini");
        assert!(write_value(&profile, "IsStartMinimized", "0").unwrap().created_file);
        assert!(write_value(&profile, "IsStartMinimized", "1").unwrap().changed);
        assert_eq!(fs::read(&profile).unwrap(), b"[memreduct]\r\nIsStartMinimized=1\r\n");
        assert_eq!(fs::read_dir(parent).unwrap().count(), 1);
    }

    #[test]
    fn caller_decides_success_and_failed_cleanup_does_not_touch_the_statistic() {
        let dir = TempDir::new("success-contract");
        let profile = dir.file("memreduct.ini");
        let initial = write_statistic_last_reduct(&profile, 1_700_000_000).unwrap();
        assert!(initial.changed);
        let before = fs::read(&profile).unwrap();

        // The module has no cleanup report, success flag or automatic clock.
        // A failed cleanup is represented by the caller NOT invoking the write.
        let record_if_success =
            |succeeded: bool, seconds: i64| -> Result<Option<IniWriteOutcome>, StoreError> {
                if succeeded {
                    write_statistic_last_reduct(&profile, seconds).map(Some)
                } else {
                    Ok(None)
                }
            };
        let outcome = record_if_success(false, 1_700_000_999).unwrap();
        assert_eq!(outcome, None);
        assert_eq!(fs::read(&profile).unwrap(), before, "failure leaves statistic unchanged");
        assert_eq!(
            read_statistic_last_reduct(&profile).unwrap().unix_seconds,
            1_700_000_000
        );

        let outcome = record_if_success(true, 1_700_000_777).unwrap().unwrap();
        assert!(outcome.changed);
        let read = read_statistic_last_reduct(&profile).unwrap();
        assert_eq!(read.unix_seconds, 1_700_000_777);
        assert_eq!(read.status, StatisticStatus::FromProfile);
        assert_eq!(
            fs::read_to_string(&profile).unwrap(),
            "[memreduct]\r\nStatisticLastReduct=1700000777\r\n"
        );
    }
}
