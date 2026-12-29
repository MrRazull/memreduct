//! Read-only reading of the C-compatible Mem Reduct profile.
//!
//! This module resolves the profile path and reads exactly the two settings the
//! G1 CLI needs. It **never writes** a file, never creates a directory and never
//! changes an environment variable. Environment/paths are injected through
//! [`ProfileEnvironment`], so tests can use temporary directories. The mirror
//! of C's write side belongs to a later stage and is intentionally absent.
//!
//! # Path resolution (C `_r_app_isportable`, `_r_app_getconfigpath`)
//!
//! `rapp.c:99-150`, `rapp.c:438-476`, `src/app.h:6-10`:
//!
//! 1. Rust-only override [`ProfileEnvironment::explicit`] wins. C has no such
//!    option; it exists only as a host/test seam and must be `None` for the
//!    normal CLI.
//! 2. A `/portable` command-line option (any of `/`, `-`, `--` prefixes;
//!    case-insensitive; optional `:`/`=`/space value) forces portable mode.
//!    [`portable_switch_present`] mirrors `_r_sys_getopt` for that switch.
//! 3. Otherwise `<exe dir>\portable.dat` wins, then `<exe dir>\memreduct.ini`.
//!    Existence is checked as C `_r_fs_exists`: access denied or a sharing
//!    violation is treated as "exists" too.
//! 4. Portable profile: `<exe dir>\memreduct.ini`.
//! 5. Otherwise roaming: `<RoamingAppData>\Henry++\Mem Reduct\memreduct.ini`.
//!    If the host did not provide the roaming directory, no path exists and
//!    defaults are returned with explicit `NoProfilePath` evidence.
//!
//! # INI dialect
//!
//! C parses the profile with `GetPrivateProfileSectionNamesW`/
//! `GetPrivateProfileSectionW`, then splits lines on `=` and hashes
//! `section\key` (routine.c:16458-16570, rapp.c:1318-1337). The exact C
//! section for these keys is **`[memreduct]`** — the short application name,
//! not `[Mem Reduct]`; the section and key names are matched ASCII
//! case-insensitively. `[Mem Reduct]` is a different section and is ignored.
//!
//! This reader implements that observable contract:
//!
//! * the first `[memreduct]` section, with a case-insensitive name, trimmed
//!   bracket contents and optional text after the closing bracket;
//! * keys `ReductMask2` and `IsAllowStandbyListCleanup` (case-insensitive);
//! * the **first** occurrence of a key wins, matching `_r_parseini`'s
//!   "add only if hash is absent" rule. Keys before the section, in later
//!   sections and on lines without `=` are ignored;
//! * lines whose first non-space character is `;` or `#` are comments; there
//!   are no inline comments on values. C `_r_parseini` skips `#` and the
//!   Windows profile API handles `;`;
//! * spaces/tabs around section names, keys and values are trimmed; quotes
//!   are not stripped (C `_r_parseini` splits raw text and does not unquote).
//! * UTF-8 (with or without BOM) and UTF-16LE with BOM are decoded directly.
//!   An unmarked file that fails UTF-8 decoding is passed to the Win32
//!   section reader on Windows. Unsupported BOMs and malformed marked text
//!   remain read errors.
//!
//! # Values
//!
//! C `_r_config_getulong(L"ReductMask2", 0xE7)` (`rapp.c:1073-1107`) returns the
//! default when the key is missing, when its value is empty (empty values are
//! stored as NULL by `_r_parseini`), and effectively when the profile cannot be
//! read. A **present non-empty but malformed** value makes `_r_str_toulong`
//! return `0`; C then substitutes `0xE7` later in `mr_resolve_clean_mask`
//! (`src/main.c:544-547`, `src/core.c:150-163`). The Rust model keeps that
//! distinction: [`ConfigRead::reduct_mask2`] is the raw C getter value (0 for a
//! malformed present value) and its [`ValueStatus`] says `Invalid`; pass 0 to
//! [`crate::mask::effective_mask`] to get C's final `0xE7` fallback. On a
//! missing/unreadable profile [`ConfigRead::reduct_mask2`] is already `0xE7`.
//!
//! Numeric syntax mirrors `_r_str_tointeger64`/`_r_str_toulong`
//! (routine.c:8019-8246): optional `+`/`-`, base prefix `0x`, `0o`, `0b`, `0t`,
//! `0q`, `0w`, `0r` (bases 16, 8, 2, 3, 4, 12, 32), digits 0-9/A-Z/a-z, no
//! whitespace inside the value. A negative or > `u32::MAX` result is invalid
//! for the mask. Boolean parsing mirrors `_r_str_toboolean`
//! (routine.c:8019-8029): true iff the string parses as a non-zero **32-bit
//! signed** integer, or equals `true` ASCII case-insensitively. Thus `"1"`,
//! `"-1"`, `"0x100"` and `"TRUE"` are true; `"0"`, `"false"`, `"yes"` are
//! false; `"0x80000000"` overflows `LONG` and is false.
//!
//! All values have explicit provenance in [`ValueStatus`]; read failures are
//! exposed by `read_error: Option<ProfileError>` and a missing section by
//! `section_present: bool`. No error is silently converted to a zero value.

use std::collections::HashSet;
use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

/// `APP_AUTHOR` (`src/app.h`).
pub const APP_AUTHOR: &str = "Henry++";
/// `APP_NAME` (`src/app.h`).
pub const APP_NAME: &str = "Mem Reduct";
/// `APP_NAME_SHORT` (`src/app.h`), also the INI section name and file stem.
pub const APP_NAME_SHORT: &str = "memreduct";
/// Profile file name (`<name short>.ini`).
pub const PROFILE_FILE_NAME: &str = "memreduct.ini";
pub const PREVIEW_PROFILE_NAME: &str = "memreduct-rs-preview.ini";
const PREVIEW_PACKAGE_MARKER: &[u8] = b"MemReduct.RustPreview.Profile.v1";
/// Portable marker next to the executable (`_r_app_isportable`).
pub const PORTABLE_MARKER: &str = "portable.dat";
/// The only INI section read here (C short application name).
pub const CONFIG_SECTION: &str = "memreduct";
/// `REDUCT_MASK_DEFAULT` (`src/main.h:61`).
pub const DEFAULT_REDUCT_MASK2: u32 = 0xE7;
/// `IsAllowStandbyListCleanup` C default: standby/modified lists are excluded
/// from automatic cleanup unless explicitly allowed.
pub const DEFAULT_ALLOW_STANDBY_LIST_CLEANUP: bool = false;

/// Raw key names looked up by the CLI (`src/main.c:544-552`).
pub const KEY_REDUCT_MASK2: &str = "ReductMask2";
/// Raw key name for the automatic standby-list permission.
pub const KEY_ALLOW_STANDBY_LIST_CLEANUP: &str = "IsAllowStandbyListCleanup";

/// Where the profile path came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProfileSource {
    /// Portable mode: profile next to the executable.
    Portable,
    /// Roaming AppData profile (`%APPDATA%\Henry++\Mem Reduct\memreduct.ini`).
    Roaming,
    /// Rust-only explicit override (host/test seam; not a C CLI option).
    Explicit,
}

/// Explicit evidence for the chosen path (or its absence).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PathEvidence {
    /// `ProfileEnvironment::explicit` was set.
    Explicit,
    /// A command-line `/portable` option forced portable mode.
    PortableRequested,
    /// `<exe dir>\portable.dat` exists.
    PortableDatPresent,
    /// `<exe dir>\memreduct.ini` exists.
    LocalIniPresent,
    /// Roaming AppData directory was provided by the host.
    RoamingAppData,
    /// Roaming AppData directory was not provided and portable mode is off.
    RoamingAppDataUnavailable,
}

/// Result of resolving the profile path. `path`/`source` are `None` only when
/// roaming mode is selected but the host supplied no roaming directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileResolution {
    /// Chosen profile path (or `None` when it cannot be constructed).
    pub path: Option<PathBuf>,
    /// Chosen mode (or `None` together with `path`).
    pub source: Option<ProfileSource>,
    /// Why this path/mode was chosen.
    pub evidence: PathEvidence,
}

/// Injectable paths and flags for profile resolution. No process environment
/// is read implicitly; use [`ProfileEnvironment::from_process`] in the host if
/// the default process environment is wanted.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ProfileEnvironment {
    /// Directory containing the executable (C `_r_app_getdirectory`).
    pub exe_dir: PathBuf,
    /// Roaming AppData directory (C `FOLDERID_RoamingAppData`), if available.
    pub roaming_appdata: Option<PathBuf>,
    /// Whether the raw command line contains the `/portable` option
    /// (see [`portable_switch_present`]).
    pub portable_requested: bool,
    /// Rust-only explicit profile override; takes precedence over everything.
    /// Must stay `None` for normal CLI compatibility.
    pub explicit: Option<PathBuf>,
}

impl ProfileEnvironment {
    /// Environment with only the executable directory set.
    pub fn new(exe_dir: impl Into<PathBuf>) -> Self {
        Self {
            exe_dir: exe_dir.into(),
            ..Self::default()
        }
    }

    /// Build from the current process: `current_exe()` parent and `%APPDATA%`.
    /// This is a read-only convenience for the host; tests should always
    /// inject a [`ProfileEnvironment`] instead. `portable_requested` must be
    /// computed by the host from the raw argv with
    /// [`portable_switch_present`] (the parsed CLI model intentionally hides
    /// legacy routine switches).
    pub fn from_process(portable_requested: bool) -> Self {
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|path| path.parent().map(Path::to_path_buf))
            .unwrap_or_default();
        let roaming_appdata = std::env::var_os("APPDATA").map(PathBuf::from);
        Self {
            exe_dir,
            roaming_appdata,
            portable_requested,
            explicit: None,
        }
    }
}

/// The package tags portable.dat to distinguish a preview CLI placed next to
/// its GUI from the standalone G1 pilot that reads the C profile.
pub fn is_preview_package(environment: &ProfileEnvironment) -> Result<bool, ProfileError> {
    use std::io::Read;
    if !environment.exe_dir.is_absolute() {
        return Err(ProfileError::NoProfilePath);
    }
    let file = match fs::File::open(environment.exe_dir.join("portable.dat")) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(profile_io_error(error)),
    };
    let mut tag = Vec::new();
    file.take((PREVIEW_PACKAGE_MARKER.len() + 1) as u64).read_to_end(&mut tag)
        .map_err(profile_io_error)?;
    Ok(tag == PREVIEW_PACKAGE_MARKER)
}

/// Resolve the preview profile without falling through to C paths or CWD.
pub fn preview_profile_path(environment: &ProfileEnvironment) -> Result<PathBuf, ProfileError> {
    if !environment.exe_dir.is_absolute() {
        return Err(ProfileError::NoProfilePath);
    }
    let portable = environment.exe_dir.join(PREVIEW_PROFILE_NAME);
    if environment.portable_requested
        || exists_like_c(&environment.exe_dir.join("portable.dat"))
        || exists_like_c(&portable)
    {
        return Ok(portable);
    }
    let roaming = environment.roaming_appdata.as_deref().filter(|path| path.is_absolute())
        .ok_or(ProfileError::NoProfilePath)?;
    Ok(roaming.join("Henry++").join("Mem Reduct Rust Preview").join(PREVIEW_PROFILE_NAME))
}

/// C `_r_sys_getopt(command_line, L"portable", NULL)` for argv **without the
/// executable name** (an executable path does not match the option syntax, so
/// passing raw argv including it is harmless too).
///
/// A token must start with `/` or `-`; one or two leading dashes are stripped;
/// the remainder must start with `portable` ASCII case-insensitively, followed
/// by end-of-token or `:`, `=` or space. Thus `--portable`, `-PORTABLE`,
/// `/portable=1` match; `--portable1`, `portable` and `-p` do not.
pub fn portable_switch_present(args: &[OsString]) -> bool {
    args.iter()
        .any(|arg| portable_switch_matches(&arg.to_string_lossy()))
}

fn portable_switch_matches(argument: &str) -> bool {
    let Some(mut rest) = argument.strip_prefix('/').or_else(|| argument.strip_prefix('-'))
    else {
        return false;
    };
    if let Some(after_dash) = rest.strip_prefix('-') {
        rest = after_dash;
    }
    let Some((name, tail)) = rest.split_at_checked("portable".len()) else {
        return false;
    };
    if !name.eq_ignore_ascii_case("portable") {
        return false;
    }
    matches!(tail.as_bytes().first(), None | Some(b':' | b'=' | b' '))
}

/// Does a path exist in the sense of C `_r_fs_exists` (`routine.c:4214-4227`)?
/// C treats access denied and sharing violations as existing. Rust maps access
/// denial to `PermissionDenied`; `ERROR_SHARING_VIOLATION` (32) stays a raw
/// OS error on Windows, so both must be treated as "exists".
fn error_means_exists_like_c(error: &std::io::Error) -> bool {
    error.kind() == ErrorKind::PermissionDenied || error.raw_os_error() == Some(32)
}

fn exists_like_c(path: &Path) -> bool {
    match fs::metadata(path) {
        Ok(_) => true,
        Err(error) if error_means_exists_like_c(&error) => true,
        Err(_) => false,
    }
}

/// Resolve the profile path exactly in C order. Reads only metadata (existence
/// of the two portable markers); never creates or modifies anything.
pub fn resolve_profile_path(env: &ProfileEnvironment) -> ProfileResolution {
    resolve_profile_path_with_roaming(env, || env.roaming_appdata.clone())
}

fn resolve_profile_path_with_roaming(
    env: &ProfileEnvironment,
    roaming_appdata: impl FnOnce() -> Option<PathBuf>,
) -> ProfileResolution {
    if let Some(explicit) = &env.explicit {
        return ProfileResolution {
            path: Some(explicit.clone()),
            source: Some(ProfileSource::Explicit),
            evidence: PathEvidence::Explicit,
        };
    }

    let local_ini = env.exe_dir.join(PROFILE_FILE_NAME);

    if env.portable_requested {
        return ProfileResolution {
            path: Some(local_ini),
            source: Some(ProfileSource::Portable),
            evidence: PathEvidence::PortableRequested,
        };
    }

    if exists_like_c(&env.exe_dir.join(PORTABLE_MARKER)) {
        return ProfileResolution {
            path: Some(local_ini),
            source: Some(ProfileSource::Portable),
            evidence: PathEvidence::PortableDatPresent,
        };
    }

    if exists_like_c(&local_ini) {
        return ProfileResolution {
            path: Some(local_ini),
            source: Some(ProfileSource::Portable),
            evidence: PathEvidence::LocalIniPresent,
        };
    }

    match roaming_appdata() {
        Some(roaming) => ProfileResolution {
            path: Some(
                roaming
                    .join(APP_AUTHOR)
                    .join(APP_NAME)
                    .join(PROFILE_FILE_NAME),
            ),
            source: Some(ProfileSource::Roaming),
            evidence: PathEvidence::RoamingAppData,
        },
        None => ProfileResolution {
            path: None,
            source: None,
            evidence: PathEvidence::RoamingAppDataUnavailable,
        },
    }
}

/// Why a value was or was not taken from the profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ValueStatus {
    /// Key was present, non-empty and parsed successfully.
    FromProfile,
    /// Key was absent, or its value was empty (C stores empty as NULL and the
    /// config getter returns the default).
    DefaultedMissingKey,
    /// The profile could not be resolved/read/decoded; the default was used.
    DefaultedUnreadableProfile,
    /// Key was present and non-empty but invalid for the setting. For the mask
    /// the raw C getter value is `0` (the mask layer later substitutes `0xE7`);
    /// for the boolean the result is `false` (C's parser yields false).
    Invalid,
}

/// A reason the profile could not be read. Values still come back as C
/// defaults together with `DefaultedUnreadableProfile` statuses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProfileError {
    /// No profile path could be constructed (roaming directory not supplied).
    NoProfilePath,
    /// The resolved profile file does not exist (a normal fresh-install case).
    NotFound,
    /// I/O failure while reading. `message` is the OS error text.
    Io { kind: ErrorKind, message: String },
    /// UTF-16BE / UTF-32 byte-order mark or a similar unsupported encoding.
    UnsupportedEncoding,
    /// Bytes were not valid in the detected encoding (`"UTF-8"` / `"UTF-16LE"`).
    InvalidEncoding(&'static str),
}

impl fmt::Display for ProfileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoProfilePath => {
                f.write_str("profile path is unavailable: not portable and roaming AppData is missing")
            }
            Self::NotFound => f.write_str("profile file does not exist"),
            Self::Io { kind, message } => write!(f, "profile read failed ({kind:?}): {message}"),
            Self::UnsupportedEncoding => f.write_str("unsupported profile encoding (UTF-16BE/UTF-32)"),
            Self::InvalidEncoding(encoding) => write!(f, "invalid {encoding} profile text"),
        }
    }
}

impl std::error::Error for ProfileError {}

/// Result of the read-only profile load.
///
/// Values always fall back exactly like the C getters (`0xE7` / `false`), and
/// every fallback is identified by [`ValueStatus`]; `read_error` and
/// `section_present` are explicit evidence of absence/failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigRead {
    /// Chosen path/source/evidence.
    pub resolution: ProfileResolution,
    /// `None` when the file existed, was decoded and parsed; otherwise the
    /// concrete failure (missing file, I/O, encoding, no path).
    pub read_error: Option<ProfileError>,
    /// Whether a `[memreduct]` section was found in successfully decoded text.
    pub section_present: bool,
    /// Raw C `_r_config_getulong(L"ReductMask2", 0xE7)` value: 0 for a present
    /// malformed value (C then defaults in `mr_resolve_clean_mask`), `0xE7`
    /// for a missing/empty key or unreadable profile.
    pub reduct_mask2: u32,
    /// Provenance of [`ConfigRead::reduct_mask2`].
    pub reduct_mask2_status: ValueStatus,
    /// C `_r_config_getboolean(L"IsAllowStandbyListCleanup", FALSE)` value.
    pub allow_standby_list_cleanup: bool,
    /// Provenance of [`ConfigRead::allow_standby_list_cleanup`].
    pub allow_standby_list_cleanup_status: ValueStatus,
}

impl ConfigRead {
    /// True only when the profile file was actually read and decoded. A
    /// successfully read file with a missing section/key is still `true`.
    pub fn profile_loaded(&self) -> bool {
        self.read_error.is_none()
    }

    fn unreadable(resolution: ProfileResolution, error: ProfileError) -> Self {
        Self {
            resolution,
            read_error: Some(error),
            section_present: false,
            reduct_mask2: DEFAULT_REDUCT_MASK2,
            reduct_mask2_status: ValueStatus::DefaultedUnreadableProfile,
            allow_standby_list_cleanup: DEFAULT_ALLOW_STANDBY_LIST_CLEANUP,
            allow_standby_list_cleanup_status: ValueStatus::DefaultedUnreadableProfile,
        }
    }
}

/// Decode profile bytes. UTF-8 BOM, UTF-8 without BOM and UTF-16LE BOM are
/// accepted. Reject invalid bytes, UTF-16BE/UTF-32 BOMs and embedded NULs.
///
/// Shared with [`crate::g2_config`] so the G1 and G2 readers accept exactly
/// the same encodings and report the same [`ProfileError`] values.
pub(crate) fn decode_profile_bytes(bytes: &[u8]) -> Result<String, ProfileError> {
    if bytes.starts_with(&[0xFF, 0xFE, 0x00, 0x00]) || bytes.starts_with(&[0x00, 0x00, 0xFE, 0xFF]) {
        return Err(ProfileError::UnsupportedEncoding);
    }
    if let Some(data) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        if data.len() % 2 != 0 {
            return Err(ProfileError::InvalidEncoding("UTF-16LE"));
        }
        let units = data
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]));
        let mut text = String::with_capacity(data.len() / 2);
        for decoded in char::decode_utf16(units) {
            match decoded {
                Ok('\0') | Err(_) => return Err(ProfileError::InvalidEncoding("UTF-16LE")),
                Ok(ch) => text.push(ch),
            }
        }
        return Ok(text);
    }
    if bytes.starts_with(&[0xFE, 0xFF]) {
        return Err(ProfileError::UnsupportedEncoding);
    }
    let data = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    // Unmarked UTF-16 with ASCII keys is also valid UTF-8 with interleaved
    // NULs. Accepting it as a new profile would silently discard its mask.
    if data.contains(&0) {
        return Err(ProfileError::InvalidEncoding("UTF-8"));
    }
    std::str::from_utf8(data)
        .map(str::to_owned)
        .map_err(|_| ProfileError::InvalidEncoding("UTF-8"))
}

/// The `[memreduct]` section shared by the G1 and G2 readers: trimmed
/// key/value pairs in file order, one entry per key (ASCII case-insensitive,
/// first occurrence wins), plus whether the section was seen at all.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct ConfigSection {
    pub(crate) section_present: bool,
    pub(crate) entries: Vec<(String, String)>,
}

/// Whitespace Win32 strips from INI section names, keys and values.
/// Other characters, including U+00A0, remain part of the text.
pub(crate) fn trim_profile_whitespace(text: &str) -> &str {
    text.trim_matches(|ch| matches!(ch, ' ' | '\t'..='\r'))
}

pub(crate) fn profile_section_name(line: &str) -> Option<&str> {
    let (name, _) = trim_profile_whitespace(line).strip_prefix('[')?.split_once(']')?;
    Some(trim_profile_whitespace(name))
}

/// Parse the C profile dialect and return the keys of the one section both
/// readers use (`[memreduct]`, ASCII case-insensitive).
///
/// This is the shared section parser for G1 [`load_profile`] and G2
/// [`crate::g2_config::load_settings`]. It collects raw values from the first
/// section, leaving numeric and boolean conversion to each reader.
pub(crate) fn parse_config_section(text: &str) -> ConfigSection {
    let mut section = ConfigSection::default();
    // Keep file order and original spelling in entries. Index only the folded
    // keys so an INI with many unknown settings does not require a nested scan.
    let mut seen = HashSet::new();

    for raw_line in text.split(|ch| ch == '\r' || ch == '\n') {
        let line = trim_profile_whitespace(raw_line);
        if line.is_empty() || line.starts_with(';') || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            if section.section_present {
                break;
            }
            section.section_present = profile_section_name(line)
                .is_some_and(|name| name.eq_ignore_ascii_case(CONFIG_SECTION));
            continue;
        }
        if !section.section_present {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = trim_profile_whitespace(key);
        let value = trim_profile_whitespace(value);
        if seen.insert(key.to_ascii_lowercase()) {
            section.entries.push((key.to_owned(), value.to_owned()));
        }
    }

    section
}

/// The two G1 settings and section evidence extracted from decoded INI text.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct ParsedProfile {
    section_present: bool,
    reduct_mask2: Option<String>,
    allow_standby_list_cleanup: Option<String>,
}

fn parse_ini_text(text: &str) -> ParsedProfile {
    let section = parse_config_section(text);
    let mut parsed = ParsedProfile {
        section_present: section.section_present,
        ..ParsedProfile::default()
    };
    for (key, value) in section.entries {
        if key.eq_ignore_ascii_case(KEY_REDUCT_MASK2) && parsed.reduct_mask2.is_none() {
            parsed.reduct_mask2 = Some(value);
        } else if key.eq_ignore_ascii_case(KEY_ALLOW_STANDBY_LIST_CLEANUP)
            && parsed.allow_standby_list_cleanup.is_none()
        {
            parsed.allow_standby_list_cleanup = Some(value);
        }
    }
    parsed
}

/// C `_r_str_tointeger64` for base 0: optional sign, base prefix, then digits.
/// Returns `None` if any character is not a digit of the chosen base. The
/// unsigned accumulation wraps like C's `ULONG64`, then is interpreted as
/// `LONG64` with an optional sign (exactly the C cast/conversion sequence).
fn parse_c_integer64(text: &str) -> Option<i64> {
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
        result = result.wrapping_mul(u64::from(base)).wrapping_add(u64::from(digit));
    }

    let signed = if negative {
        (result as i64).wrapping_neg()
    } else {
        result as i64
    };
    Some(signed)
}

/// C `_r_str_toulong` + `_r_config_getulong` numeric conversion: interpret as
/// `LONG64`, then require a non-negative value that fits in `u32`.
pub(crate) fn parse_c_ulong(text: &str) -> Option<u32> {
    let value = parse_c_integer64(text)?;
    u32::try_from(value).ok()
}

/// C `_r_str_toboolean`: true iff `_r_str_tolong` is non-zero, or the string is
/// `true` ASCII case-insensitively. `_r_str_tolong` is a 32-bit signed result.
pub(crate) fn parse_c_bool(text: &str) -> bool {
    let as_long = parse_c_integer64(text).and_then(|value| i32::try_from(value).ok());
    as_long.is_some_and(|value| value != 0) || text.eq_ignore_ascii_case("true")
}

fn resolve_values(
    resolution: ProfileResolution,
    parsed: ParsedProfile,
) -> ConfigRead {
    let (reduct_mask2, reduct_mask2_status) = match parsed.reduct_mask2.as_deref() {
        None | Some("") => (DEFAULT_REDUCT_MASK2, ValueStatus::DefaultedMissingKey),
        Some(raw) => match parse_c_ulong(raw) {
            Some(value) => (value, ValueStatus::FromProfile),
            None => (0, ValueStatus::Invalid),
        },
    };

    let (allow_standby_list_cleanup, allow_standby_list_cleanup_status) =
        match parsed.allow_standby_list_cleanup.as_deref() {
            None | Some("") => (
                DEFAULT_ALLOW_STANDBY_LIST_CLEANUP,
                ValueStatus::DefaultedMissingKey,
            ),
            Some(raw) => {
                let value = parse_c_bool(raw);
                let is_valid_integer = parse_c_integer64(raw)
                    .and_then(|number| i32::try_from(number).ok())
                    .is_some();
                let is_named_bool = raw.eq_ignore_ascii_case("true") || raw.eq_ignore_ascii_case("false");
                let status = if is_valid_integer || is_named_bool {
                    ValueStatus::FromProfile
                } else {
                    ValueStatus::Invalid
                };
                (value, status)
            }
        };

    ConfigRead {
        resolution,
        read_error: None,
        section_present: parsed.section_present,
        reduct_mask2,
        reduct_mask2_status,
        allow_standby_list_cleanup,
        allow_standby_list_cleanup_status,
    }
}

/// Read and decode the profile selected by an already-resolved path.
///
/// Shared by G1 [`load_profile`] and G2
/// [`crate::g2_config::load_settings`]. On Windows an unmarked ANSI profile
/// uses the system locale?s ANSI code page if UTF-8 decoding fails. Missing
/// paths/files, I/O failures and invalid marked encodings retain their
/// concrete [`ProfileError`].
pub(crate) fn read_profile_text(
    resolution: &ProfileResolution,
) -> Result<String, ProfileError> {
    let Some(path) = resolution.path.as_deref() else {
        return Err(ProfileError::NoProfilePath);
    };

    read_profile_file(path)
}

pub(crate) fn read_profile_bytes(path: &Path) -> Result<Vec<u8>, ProfileError> {
    fs::read(path).map_err(profile_io_error)
}

fn profile_io_error(error: std::io::Error) -> ProfileError {
    if error.kind() == ErrorKind::NotFound {
        ProfileError::NotFound
    } else {
        ProfileError::Io {
            kind: error.kind(),
            message: error.to_string(),
        }
    }
}

pub(crate) fn read_profile_file(path: &Path) -> Result<String, ProfileError> {
    let bytes = read_profile_bytes(path)?;

    let decoded = decode_profile_bytes(&bytes);
    #[cfg(windows)]
    if matches!(decoded, Err(ProfileError::InvalidEncoding("UTF-8")))
        && !bytes.starts_with(&[0xEF, 0xBB, 0xBF])
    {
        if let Some(text) = crate::win::decode_legacy_ansi(&bytes)
            && parse_config_section(&text).section_present
        {
            return Ok(text);
        }
    }
    decoded
}

/// Read the profile selected by `env` — strictly read-only. No file is written,
/// no directory is created, no environment variable is changed.
///
/// * Missing/unreadable/undecodable profile → C defaults (`0xE7`, `false`),
///   `read_error` and `DefaultedUnreadableProfile` statuses.
/// * Readable profile without `[memreduct]`/keys → defaults with
///   `DefaultedMissingKey` (and `section_present == false` when applicable).
/// * Present malformed values → C getter values (`0` / `false`) with
///   `ValueStatus::Invalid`; the mask layer substitutes `0xE7` for mask 0.
pub fn load_profile(env: &ProfileEnvironment) -> ConfigRead {
    load_profile_with_roaming(env, || env.roaming_appdata.clone())
}

/// Allow the standalone Windows CLI to resolve the legacy roaming folder
/// through Win32 only if the portable and explicit paths did not apply.
pub(crate) fn load_profile_with_roaming(
    env: &ProfileEnvironment,
    roaming_appdata: impl FnOnce() -> Option<PathBuf>,
) -> ConfigRead {
    let resolution = resolve_profile_path_with_roaming(env, roaming_appdata);
    match read_profile_text(&resolution) {
        Ok(text) => resolve_values(resolution, parse_ini_text(&text)),
        Err(error) => ConfigRead::unreadable(resolution, error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "memreduct-config-test-{}-{}-{}",
                std::process::id(),
                tag,
                NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).unwrap();
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            // Only delete the unique directory this guard created under temp.
            if self.path.starts_with(std::env::temp_dir()) {
                let _ = fs::remove_dir_all(&self.path);
            }
        }
    }

    fn write_file(path: &Path, bytes: &[u8]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, bytes).unwrap();
    }

    fn roaming_path(roaming: &Path) -> PathBuf {
        roaming
            .join(APP_AUTHOR)
            .join(APP_NAME)
            .join(PROFILE_FILE_NAME)
    }

    fn env(exe_dir: &Path, roaming: Option<&Path>) -> ProfileEnvironment {
        ProfileEnvironment {
            exe_dir: exe_dir.to_path_buf(),
            roaming_appdata: roaming.map(Path::to_path_buf),
            portable_requested: false,
            explicit: None,
        }
    }

    fn ini(mask: &str, allow: &str) -> String {
        format!("[memreduct]\nReductMask2={mask}\nIsAllowStandbyListCleanup={allow}\n")
    }

    fn read_text(text: &str) -> ConfigRead {
        let dir = TempDir::new("read-text");
        let profile = dir.path().join(PROFILE_FILE_NAME);
        write_file(&profile, text.as_bytes());
        let mut environment = env(dir.path(), None);
        environment.explicit = Some(profile);
        load_profile(&environment)
    }

    #[test]
    fn portable_request_uses_local_ini_even_without_markers() {
        let dir = TempDir::new("portable-request");
        let roaming = TempDir::new("roaming-request");
        write_file(&roaming_path(roaming.path()), ini("0x3B", "true").as_bytes());
        let mut environment = env(dir.path(), Some(roaming.path()));
        environment.portable_requested = true;

        let resolution = resolve_profile_path(&environment);
        assert_eq!(resolution.source, Some(ProfileSource::Portable));
        assert_eq!(resolution.evidence, PathEvidence::PortableRequested);
        assert_eq!(resolution.path, Some(dir.path().join(PROFILE_FILE_NAME)));

        // Local INI is absent: even though roaming INI exists, portable mode
        // reads only the local path and falls back to defaults.
        let config = load_profile(&environment);
        assert_eq!(config.read_error, Some(ProfileError::NotFound));
        assert_eq!(config.reduct_mask2, DEFAULT_REDUCT_MASK2);
        assert_eq!(config.allow_standby_list_cleanup, false);
        assert_eq!(config.reduct_mask2_status, ValueStatus::DefaultedUnreadableProfile);
    }

    #[test]
    fn portable_dat_marker_beats_local_ini_and_roaming() {
        let dir = TempDir::new("portable-dat");
        let roaming = TempDir::new("roaming-dat");
        write_file(&dir.path().join(PORTABLE_MARKER), b"");
        write_file(&roaming_path(roaming.path()), ini("0x3B", "true").as_bytes());
        let environment = env(dir.path(), Some(roaming.path()));

        let resolution = resolve_profile_path(&environment);
        assert_eq!(resolution.source, Some(ProfileSource::Portable));
        assert_eq!(resolution.evidence, PathEvidence::PortableDatPresent);
        assert_eq!(resolution.path, Some(dir.path().join(PROFILE_FILE_NAME)));

        let config = load_profile(&environment);
        assert_eq!(config.read_error, Some(ProfileError::NotFound));
        assert_eq!(config.reduct_mask2, DEFAULT_REDUCT_MASK2, "roaming must not leak into portable mode");
    }

    #[test]
    fn local_ini_marker_selects_portable_and_is_read() {
        let dir = TempDir::new("local-ini");
        let roaming = TempDir::new("roaming-local-ini");
        write_file(&roaming_path(roaming.path()), ini("0x100", "false").as_bytes());
        write_file(&dir.path().join(PROFILE_FILE_NAME), ini("0x3B", "TRUE").as_bytes());
        let environment = env(dir.path(), Some(roaming.path()));

        let resolution = resolve_profile_path(&environment);
        assert_eq!(resolution.source, Some(ProfileSource::Portable));
        assert_eq!(resolution.evidence, PathEvidence::LocalIniPresent);
        let config = load_profile(&environment);
        assert_eq!(config.read_error, None);
        assert_eq!(config.reduct_mask2, 0x3B);
        assert_eq!(config.reduct_mask2_status, ValueStatus::FromProfile);
        assert_eq!(config.allow_standby_list_cleanup, true);
    }

    #[test]
    fn legacy_roaming_lookup_uses_the_known_folder_only_as_a_fallback() {
        let exe_dir = TempDir::new("legacy-roaming-exe");
        let inherited = TempDir::new("legacy-roaming-env");
        let known_folder = TempDir::new("legacy-roaming-known-folder");
        write_file(&roaming_path(inherited.path()), ini("0x20", "false").as_bytes());
        write_file(&roaming_path(known_folder.path()), ini("0x81", "true").as_bytes());
        let environment = env(exe_dir.path(), Some(inherited.path()));

        let legacy = load_profile_with_roaming(&environment, || Some(known_folder.path().to_owned()));
        assert_eq!(legacy.resolution.path, Some(roaming_path(known_folder.path())));
        assert_eq!(legacy.reduct_mask2, 0x81);
        assert_eq!(load_profile(&environment).reduct_mask2, 0x20);

        let missing = load_profile_with_roaming(&environment, || None);
        assert_eq!(missing.resolution.evidence, PathEvidence::RoamingAppDataUnavailable);
        assert_eq!(missing.reduct_mask2, DEFAULT_REDUCT_MASK2);

        let local = exe_dir.path().join(PROFILE_FILE_NAME);
        write_file(&local, ini("0x02", "false").as_bytes());
        let portable = load_profile_with_roaming(&environment, || panic!("portable INI takes priority"));
        assert_eq!(portable.resolution.path, Some(local));
        assert_eq!(portable.reduct_mask2, 0x02);
    }

    #[test]
    fn roaming_profile_is_used_only_when_no_portable_signal_exists() {
        let dir = TempDir::new("roaming-exe");
        let roaming = TempDir::new("roaming-appdata");
        write_file(&roaming_path(roaming.path()), ini("0x80000000", "1").as_bytes());
        let environment = env(dir.path(), Some(roaming.path()));

        let resolution = resolve_profile_path(&environment);
        assert_eq!(resolution.source, Some(ProfileSource::Roaming));
        assert_eq!(resolution.evidence, PathEvidence::RoamingAppData);
        assert_eq!(resolution.path, Some(roaming_path(roaming.path())));

        let config = load_profile(&environment);
        assert_eq!(config.read_error, None);
        assert_eq!(config.reduct_mask2, 0x8000_0000);
        assert_eq!(config.reduct_mask2_status, ValueStatus::FromProfile);
        assert_eq!(config.allow_standby_list_cleanup, true);
    }

    #[test]
    fn roaming_unavailable_is_explicit_and_uses_defaults() {
        let dir = TempDir::new("no-roaming");
        let environment = env(dir.path(), None);
        let resolution = resolve_profile_path(&environment);
        assert_eq!(resolution.source, None);
        assert_eq!(resolution.path, None);
        assert_eq!(resolution.evidence, PathEvidence::RoamingAppDataUnavailable);

        let config = load_profile(&environment);
        assert_eq!(config.read_error, Some(ProfileError::NoProfilePath));
        assert_eq!(config.reduct_mask2, DEFAULT_REDUCT_MASK2);
        assert_eq!(config.reduct_mask2_status, ValueStatus::DefaultedUnreadableProfile);
        assert_eq!(config.allow_standby_list_cleanup, DEFAULT_ALLOW_STANDBY_LIST_CLEANUP);
        assert!(!config.section_present);
        assert!(!config.profile_loaded());
    }

    #[test]
    fn explicit_override_wins_over_all_markers() {
        let dir = TempDir::new("explicit");
        let roaming = TempDir::new("explicit-roaming");
        write_file(&dir.path().join(PORTABLE_MARKER), b"");
        write_file(&dir.path().join(PROFILE_FILE_NAME), ini("0x100", "false").as_bytes());
        write_file(&roaming_path(roaming.path()), ini("1", "false").as_bytes());
        let explicit = dir.path().join("custom.ini");
        write_file(&explicit, ini("0", "true").as_bytes());

        let mut environment = env(dir.path(), Some(roaming.path()));
        environment.explicit = Some(explicit.clone());
        let resolution = resolve_profile_path(&environment);
        assert_eq!(resolution.source, Some(ProfileSource::Explicit));
        assert_eq!(resolution.evidence, PathEvidence::Explicit);
        assert_eq!(resolution.path, Some(explicit));

        let config = load_profile(&environment);
        assert_eq!(config.read_error, None);
        assert_eq!(config.reduct_mask2, 0);
        assert_eq!(config.reduct_mask2_status, ValueStatus::FromProfile);
        assert_eq!(config.allow_standby_list_cleanup, true);
    }

    #[test]
    fn explicit_missing_file_reports_not_found_and_defaults() {
        let dir = TempDir::new("explicit-missing");
        let mut environment = env(dir.path(), None);
        environment.explicit = Some(dir.path().join("absent.ini"));
        let config = load_profile(&environment);
        assert_eq!(config.read_error, Some(ProfileError::NotFound));
        assert_eq!(config.resolution.source, Some(ProfileSource::Explicit));
        assert_eq!(config.reduct_mask2, DEFAULT_REDUCT_MASK2);
        assert_eq!(config.reduct_mask2_status, ValueStatus::DefaultedUnreadableProfile);
        assert!(!config.section_present);
        assert!(!config.profile_loaded());
    }

    #[test]
    fn utf8_utf8_bom_and_utf16le_bom_produce_the_same_values() {
        let text = ini("0x3B", "true");
        let plain = read_text(&text);
        assert_eq!(plain.read_error, None);
        assert_eq!(plain.reduct_mask2, 0x3B);
        assert_eq!(plain.allow_standby_list_cleanup, true);

        let mut utf8_bom = vec![0xEF, 0xBB, 0xBF];
        utf8_bom.extend_from_slice(text.as_bytes());
        let with_utf8_bom = read_text(std::str::from_utf8(&utf8_bom).unwrap());
        assert_eq!(with_utf8_bom.read_error, None);
        assert_eq!(with_utf8_bom.reduct_mask2, 0x3B);
        assert_eq!(with_utf8_bom.allow_standby_list_cleanup, true);

        let mut utf16: Vec<u8> = vec![0xFF, 0xFE];
        for unit in text.encode_utf16() {
            utf16.extend_from_slice(&unit.to_le_bytes());
        }
        let dir = TempDir::new("utf16");
        let profile = dir.path().join(PROFILE_FILE_NAME);
        write_file(&profile, &utf16);
        let mut environment = env(dir.path(), None);
        environment.explicit = Some(profile);
        let with_utf16 = load_profile(&environment);
        assert_eq!(with_utf16.read_error, None);
        assert_eq!(with_utf16.reduct_mask2, 0x3B);
        assert_eq!(with_utf16.reduct_mask2_status, ValueStatus::FromProfile);
        assert_eq!(with_utf16.allow_standby_list_cleanup, true);
        assert!(with_utf16.section_present);
    }

    #[test]
    fn bad_encodings_are_explicit_errors_with_defaults() {
        let dir = TempDir::new("bad-encoding");
        let profile = dir.path().join(PROFILE_FILE_NAME);
        let mut environment = env(dir.path(), None);
        environment.explicit = Some(profile.clone());

        write_file(&profile, &[0xEF, 0xBB, 0xBF, 0xFF, 0xFE, 0x00]);
        let config = load_profile(&environment);
        assert_eq!(config.read_error, Some(ProfileError::InvalidEncoding("UTF-8")));
        assert_eq!(config.reduct_mask2, DEFAULT_REDUCT_MASK2);
        assert_eq!(config.reduct_mask2_status, ValueStatus::DefaultedUnreadableProfile);

        write_file(&profile, &[0xFF, 0xFE, 0x5B]); // odd UTF-16LE byte count
        let config = load_profile(&environment);
        assert_eq!(config.read_error, Some(ProfileError::InvalidEncoding("UTF-16LE")));
        assert_eq!(config.allow_standby_list_cleanup, false);

        write_file(&profile, &[0xFE, 0xFF, 0x00, 0x5B]); // UTF-16BE BOM
        let config = load_profile(&environment);
        assert_eq!(config.read_error, Some(ProfileError::UnsupportedEncoding));
        assert!(!config.profile_loaded());
    }

    #[cfg(windows)]
    #[test]
    fn legacy_ansi_profile_keeps_the_configured_cleanup_mask() {
        let dir = TempDir::new("legacy-ansi");
        let profile = dir.path().join(PROFILE_FILE_NAME);
        write_file(&profile, b"[memreduct]\r\nReductMask2=0x3B\r\nStatisticLastReduct=1700000000\r\nDescription=\xe9\r\n");
        let mut environment = env(dir.path(), None);
        environment.explicit = Some(profile.clone());

        let config = load_profile(&environment);
        assert_eq!(config.read_error, None);
        assert_eq!(config.reduct_mask2, 0x3B);
        assert_eq!(config.reduct_mask2_status, ValueStatus::FromProfile);
        let statistic = crate::g2_store::read_statistic_last_reduct(&profile).unwrap();
        assert_eq!(statistic.unix_seconds, 1700000000);
    }

    #[test]
    fn indexed_keys_keep_order_spelling_and_ascii_only_first_match() {
        let mut text = String::from("[memreduct]\nКлюч=one\nключ=two\n  ReductMask2 = \n");
        for i in (0..1024).rev() {
            text.push_str(&format!(" Unknown{i} = {i}\nUNKNOWN{i}=shadow\n"));
        }
        text.push_str("reductmask2=3\nКЛЮЧ=three\n[memreduct]\nIgnored=1\n");
        let section = parse_config_section(&text);
        assert_eq!(section.entries.len(), 1028);
        assert_eq!(section.entries[0], ("Ключ".into(), "one".into()));
        assert_eq!(section.entries[1], ("ключ".into(), "two".into()));
        assert_eq!(section.entries[2], ("ReductMask2".into(), String::new()));
        for (index, pair) in section.entries[3..1027].iter().enumerate() {
            let i = 1023 - index;
            assert_eq!(pair, &(format!("Unknown{i}"), i.to_string()));
        }
        assert_eq!(section.entries[1027], ("КЛЮЧ".into(), "three".into()));
    }

    #[test]
    fn correct_section_is_memreduct_case_insensitively_and_first_duplicate_wins() {
        let text = "\
[Other]
ReductMask2=0x01
[Mem Reduct]
ReductMask2=0x02
IsAllowStandbyListCleanup=true
[MEMREDUCT]
reductmask2=0x3B
ISALLOWSTANDBYLISTCLEANUP=0
ReductMask2=0x100
isallowstandbylistcleanup=false
";
        let config = read_text(text);
        assert_eq!(config.read_error, None);
        assert!(config.section_present);
        assert_eq!(config.reduct_mask2, 0x3B, "first key in the right section wins");
        assert_eq!(config.reduct_mask2_status, ValueStatus::FromProfile);
        assert_eq!(config.allow_standby_list_cleanup, false);
        assert_eq!(config.allow_standby_list_cleanup_status, ValueStatus::FromProfile);

        // "[Mem Reduct]" is the full name, not the short section C uses.
        let wrong = read_text("[Mem Reduct]\nReductMask2=0x3B\nIsAllowStandbyListCleanup=true\n");
        assert!(!wrong.section_present);
        assert_eq!(wrong.reduct_mask2, DEFAULT_REDUCT_MASK2);
        assert_eq!(wrong.reduct_mask2_status, ValueStatus::DefaultedMissingKey);
        assert_eq!(wrong.allow_standby_list_cleanup, false);
        assert_eq!(wrong.allow_standby_list_cleanup_status, ValueStatus::DefaultedMissingKey);
    }

    #[test]
    fn comments_and_malformed_lines_are_ignored() {
        let text = "\
; comment before sections
# another comment
[memreduct]
; ReductMask2=0x100
# IsAllowStandbyListCleanup=true
ReductMask2 = 0x3B
no_equals_sign
IsAllowStandbyListCleanup = TRUE
unknownKey=whatever
";
        let config = read_text(text);
        assert_eq!(config.read_error, None);
        assert!(config.section_present);
        assert_eq!(config.reduct_mask2, 0x3B);
        assert_eq!(config.allow_standby_list_cleanup, true);
    }

    #[test]
    fn unicode_whitespace_in_names_does_not_alias_the_ascii_name() {
        let missing = read_text("[memreduct]\n\u{a0}ReductMask2=0x3B\nReductMask2\u{a0}=0x3B\n");
        assert_eq!(missing.reduct_mask2, DEFAULT_REDUCT_MASK2);
        assert_eq!(missing.reduct_mask2_status, ValueStatus::DefaultedMissingKey);

        let configured = read_text(concat!(
            "\u{a0}[memreduct]\nReductMask2=0x3B\n",
            "[memreduct\u{a0}]\nReductMask2=0x3B\n",
            "\t[ MeMrEdUcT ]\n\u{a0}ReductMask2=0x3B\n",
            " \tREDUCTMASK2 \t=0x83\nReductMask2=0xFF\n"
        ));
        assert_eq!(configured.reduct_mask2, 0x83);
        assert_eq!(configured.reduct_mask2_status, ValueStatus::FromProfile);
    }

    #[test]
    fn unicode_whitespace_at_value_edges_keeps_the_value_invalid() {
        for value in ["\u{a0}0x3B", "0x3B\u{a0}"] {
            let config = read_text(&format!("[memreduct]\nReductMask2={value}\n"));
            assert_eq!(config.reduct_mask2, 0);
            assert_eq!(config.reduct_mask2_status, ValueStatus::Invalid);
        }
    }

    #[test]
    fn first_config_header_can_have_a_suffix_and_a_later_section_cannot_fill_missing_keys() {
        let config = read_text("[ MeMrEdUcT ] ; comment ]\nReductMask2=0x83\n[MEMREDUCT]\nIsAllowStandbyListCleanup=1\n");
        assert!(config.section_present);
        assert_eq!(config.reduct_mask2, 0x83);
        assert_eq!(config.allow_standby_list_cleanup_status, ValueStatus::DefaultedMissingKey);

        let empty = read_text("[memreduct]\n[MEMREDUCT]\nReductMask2=0x83\n");
        assert!(empty.section_present);
        assert_eq!(empty.reduct_mask2_status, ValueStatus::DefaultedMissingKey);
    }

    #[test]
    fn mask_values_zero_0x3b_0x100_and_0x80000000() {
        for (raw, expected) in [
            ("0", 0u32),
            ("0x3B", 0x3B),
            ("0x100", 0x100),
            ("0x80000000", 0x8000_0000),
            ("59", 59),
            ("256", 256),
            ("0xffffffff", u32::MAX),
            ("0b11100111", 0xE7),
            ("0o347", 0xE7),
            ("0x0000E7", 0xE7),
        ] {
            let config = read_text(&ini(raw, "false"));
            assert_eq!(config.reduct_mask2, expected, "mask {raw}");
            assert_eq!(config.reduct_mask2_status, ValueStatus::FromProfile, "mask {raw}");
        }
    }

    #[test]
    fn mask_malformed_empty_and_out_of_range_values_follow_c() {
        // Present non-empty malformed: C getter returns 0, mask layer later
        // substitutes the 0xE7 default.
        for raw in ["abc", "-1", "0x1_0", "0x100000000", "4294967296", "0x3B extra", "0x"] {
            let config = read_text(&ini(raw, "false"));
            let expected = if raw == "0x" { (0, ValueStatus::FromProfile) } else { (0, ValueStatus::Invalid) };
            assert_eq!((config.reduct_mask2, config.reduct_mask2_status), expected, "mask {raw}");
        }

        // Empty value is stored as NULL by _r_parseini and the getter returns
        // its default.
        let empty = read_text("[memreduct]\nReductMask2=\nIsAllowStandbyListCleanup=\n");
        assert_eq!(empty.reduct_mask2, DEFAULT_REDUCT_MASK2);
        assert_eq!(empty.reduct_mask2_status, ValueStatus::DefaultedMissingKey);
        assert_eq!(empty.allow_standby_list_cleanup, false);
        assert_eq!(empty.allow_standby_list_cleanup_status, ValueStatus::DefaultedMissingKey);
    }

    #[test]
    fn bool_variants_follow_c_toboolean() {
        for (raw, expected, status) in [
            ("true", true, ValueStatus::FromProfile),
            ("TRUE", true, ValueStatus::FromProfile),
            ("false", false, ValueStatus::FromProfile),
            ("FALSE", false, ValueStatus::FromProfile),
            ("1", true, ValueStatus::FromProfile),
            ("0", false, ValueStatus::FromProfile),
            ("-1", true, ValueStatus::FromProfile),
            ("+2", true, ValueStatus::FromProfile),
            ("0x100", true, ValueStatus::FromProfile),
            ("0b0", false, ValueStatus::FromProfile),
            ("yes", false, ValueStatus::Invalid),
            ("0x80000000", false, ValueStatus::Invalid),
            ("4294967295", false, ValueStatus::Invalid),
        ] {
            let config = read_text(&ini("0", raw));
            assert_eq!(config.allow_standby_list_cleanup, expected, "bool {raw}");
            assert_eq!(config.allow_standby_list_cleanup_status, status, "bool {raw}");
        }
    }

    #[test]
    fn portable_switch_detection_matches_c_getopt() {
        let args = |items: &[&str]| -> Vec<OsString> { items.iter().map(OsString::from).collect() };
        let matching_cases: &[&[&str]] = &[
            &["--portable"],
            &["-portable"],
            &["/portable"],
            &["/PORTABLE"],
            &["--portable=1"],
            &["-portable:yes"],
            &["/portable "],
            &["--clean", "--portable", "--json"],
            &["--portable1", "--portable"],
        ];
        for matching in matching_cases {
            assert!(portable_switch_present(&args(matching)), "{matching:?}");
        }
        let non_matching_cases: &[&[&str]] = &[
            &[],
            &["portable"],
            &["--portable1"],
            &["-p"],
            &["minimized"],
            &["--clean"],
            &["--no-portable"],
            &["--абв😀"],
            &["/"],
            &["-"],
        ];
        for non_matching in non_matching_cases {
            assert!(!portable_switch_present(&args(non_matching)), "{non_matching:?}");
        }
    }

    #[test]
    fn c_numeric_parser_forms() {
        assert_eq!(parse_c_integer64("0x3B"), Some(59));
        assert_eq!(parse_c_integer64("0X3b"), Some(59));
        assert_eq!(parse_c_integer64("+0x10"), Some(16));
        assert_eq!(parse_c_integer64("-0x10"), Some(-16));
        assert_eq!(parse_c_integer64("0b11100111"), Some(0xE7));
        assert_eq!(parse_c_integer64("0o347"), Some(0xE7));
        assert_eq!(parse_c_integer64("0r77"), Some(231));
        assert_eq!(parse_c_integer64(" 0x3B"), None, "C does not skip whitespace");
        assert_eq!(parse_c_integer64("0x3G"), None);
        assert_eq!(parse_c_ulong("0x80000000"), Some(0x8000_0000));
        assert_eq!(parse_c_ulong("0xffffffff"), Some(u32::MAX));
        assert_eq!(parse_c_ulong("0x100000000"), None);
        assert_eq!(parse_c_ulong("-1"), None);
        assert_eq!(parse_c_ulong("-0"), Some(0));
        assert_eq!(parse_c_bool("0x80000000"), false, "exceeds LONG -> _r_str_tolong is 0");
        assert_eq!(parse_c_bool("0x7fffffff"), true);
        assert_eq!(parse_c_bool(" FALSE "), false, "raw parser is strict; INI trims");
    }

    #[test]
    fn whitespace_trimmed_values_are_read_but_untrimmed_direct_parse_is_strict() {
        let config = read_text("[memreduct]\n  ReductMask2 =   0x3B  \n  IsAllowStandbyListCleanup = 1 \n");
        assert_eq!(config.reduct_mask2, 0x3B);
        assert_eq!(config.allow_standby_list_cleanup, true);
    }

    #[test]
    fn sharing_violation_counts_as_existing_like_c() {
        assert!(error_means_exists_like_c(&std::io::Error::from_raw_os_error(32)));
        assert!(error_means_exists_like_c(&std::io::Error::from(
            std::io::ErrorKind::PermissionDenied
        )));
        assert!(!error_means_exists_like_c(&std::io::Error::from_raw_os_error(2)));
    }

    #[test]
    fn the_packaged_preview_never_selects_the_c_portable_ini() {
        let dir = TempDir::new("preview-package");
        let environment = ProfileEnvironment::new(dir.path());
        assert_eq!(is_preview_package(&environment), Ok(false));
        assert_eq!(preview_profile_path(&environment), Err(ProfileError::NoProfilePath));
        write_file(&dir.path().join(PROFILE_FILE_NAME), b"[memreduct]\nReductMask2=2\n");
        write_file(&dir.path().join("portable.dat"), PREVIEW_PACKAGE_MARKER);
        write_file(&dir.path().join(PREVIEW_PROFILE_NAME), b"[memreduct]\nReductMask2=1\n");
        assert_eq!(is_preview_package(&environment), Ok(true));
        let path = preview_profile_path(&environment).unwrap();
        let preview = ProfileEnvironment { explicit: Some(path), ..environment.clone() };
        assert_eq!(load_profile(&preview).reduct_mask2, 1);
        assert_eq!(load_profile(&environment).reduct_mask2, 2);
    }
}
