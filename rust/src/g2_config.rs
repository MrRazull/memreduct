//! Read-only G2 profile reader: `[memreduct]` → [`G2Settings`].
//!
//! This is the G2 companion of [`crate::config::load_profile`]. It does not
//! resolve a new path or implement another INI dialect: it calls the G1
//! [`crate::config::resolve_profile_path`] with an injected
//! [`ProfileEnvironment`], then uses the same file-reading/decoding helper and
//! the same shared `[memreduct]` section parser as G1. [`G2Settings`] includes
//! the cleanup mask and automatic-freeze permission, using the same value
//! parsers as [`crate::config::ConfigRead`].
//!
//! # INI parsing shared with C and G1 `config`
//!
//! * the first `[memreduct]` section is read, ASCII case-insensitively;
//!   `[Mem Reduct]` is a different section;
//! * the **first** occurrence of a key in that section wins;
//! * Win32 INI whitespace is trimmed around section names, keys and values.
//!   Text after the section's closing bracket is ignored. Quotes and trailing
//!   comments stay in values;
//! * lines whose first non-space character is `;` or `#` are comments; empty
//!   lines, lines without `=` and keys before any section are ignored;
//! * malformed lines are ignored rather than fatal;
//! * encodings: UTF-8 with or without BOM and UTF-16LE with BOM. UTF-16BE,
//!   UTF-32 BOMs, odd-length UTF-16LE and invalid bytes are explicit
//!   [`ProfileError`]s; all settings then come back as defaults.
//!
//! `G2Settings::from_pairs` performs key matching (ASCII case-insensitive)
//! and value normalization: valid out-of-range values of the C-clamped fields
//! are clamped (thresholds 0..=100, auto interval 1..=1440 minutes, tray
//! levels 0..=100); a present malformed/empty value keeps the current value
//! (the default when loading). That last point is G2's deliberate safety
//! choice; it differs from C, where a present malformed number reaches
//! `_r_config_getulong` as 0 before clamping. Values are never executed,
//! evaluated or interpreted as anything but setting text.
//!
//! Desktop confirmation and result balloons default to off in Rust. Both
//! switches honor explicit INI values and are independent of CLI planning.
//!
//! The reader is strictly read-only: no file is written, no directory is
//! created, no process environment variable is read. Callers supply a
//! [`ProfileEnvironment`] (use `ProfileEnvironment::from_process` in a host).
//!
//! [`auto_policy`] converts the auto-cleanup fields of a loaded
//! [`G2Settings`] into [`AutoPolicy`] via [`AutoPolicy::from_config`]:
//! `AutoreductEnable`/`AutoreductValue` and
//! `AutoreductIntervalEnable`/`AutoreductIntervalValue` (minutes). Rust-only
//! timing policy (`max_snapshot_age_ms`, `min_pause_ms`, `max_backoff_ms`)
//! keeps [`AutoPolicy::default`] values. `CheckUpdatesPeriod` is an unrelated
//! update-checker period (hours) and is not part of `AutoPolicy`.

use crate::config::{
    parse_config_section, read_profile_text, resolve_profile_path, ConfigSection, ProfileEnvironment,
    ProfileError, ProfileResolution,
};
use crate::g2_locale::G2Settings;
pub use crate::status::AutoPolicy;

/// Result of one read-only G2 settings load.
///
/// The shape mirrors [`crate::config::ConfigRead`] (resolution, explicit read
/// error, section evidence). Values
/// always come back as a complete [`G2Settings`]: on a missing/unreadable/
/// undecodable profile they are [`G2Settings::default`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsRead {
    /// Typed, normalized G2 settings (defaults for absent/invalid values).
    pub settings: G2Settings,
    /// Chosen path/source/evidence from `config::resolve_profile_path`.
    pub resolution: ProfileResolution,
    /// `None` when the resolved file was read and decoded (even if it has no
    /// `[memreduct]` section or no known keys); otherwise the concrete
    /// missing-path/missing-file/I/O/encoding error.
    pub read_error: Option<ProfileError>,
    /// Whether a `[memreduct]` section was present in successfully decoded
    /// text. Always `false` on a read/decoding error.
    pub section_present: bool,
}

impl SettingsRead {
    /// True only when the profile file was actually read and decoded. A
    /// successfully read file with a missing section/key is still loaded
    /// (`read_error == None`), just like [`crate::config::ConfigRead::profile_loaded`].
    pub fn profile_loaded(&self) -> bool {
        self.read_error.is_none()
    }

    fn unreadable(resolution: ProfileResolution, error: ProfileError) -> Self {
        Self {
            settings: G2Settings::default(),
            resolution,
            read_error: Some(error),
            section_present: false,
        }
    }
}

/// Read the profile selected by `env` into [`G2Settings`], strictly read-only.
///
/// * Missing path, missing file, I/O error or encoding error → default
///   settings, `read_error: Some(..)`, `section_present: false`; the
///   resolution still explains which path was tried.
/// * Readable file without `[memreduct]` → defaults, `read_error: None`,
///   `section_present: false`. A readable file with the section but without
///   known keys → defaults, `read_error: None`, `section_present: true`.
/// * Known keys are applied by [`G2Settings::from_pairs`]; unknown keys are
///   ignored. The first occurrence of a key wins (the shared section parser
///   already removes later duplicates, case-insensitively).
///
/// The profile path resolution, encoding and section parsing are shared with
/// G1 (`config::resolve_profile_path` / `config::read_profile_text` /
/// `config::parse_config_section`); no G1 public API changes.
pub fn load_settings(env: &ProfileEnvironment) -> SettingsRead {
    ProfileSnapshot::read(env).into_settings()
}

/// Desktop settings and scheduler history must come from the same version
/// of the file, even if a concurrent writer replaces it during startup.
#[cfg(any(test, feature = "gui"))]
pub(crate) fn load_startup(env: &ProfileEnvironment) -> (SettingsRead, crate::g2_store::StartupHistory) {
    ProfileSnapshot::read(env).into_startup()
}

struct ProfileSnapshot {
    resolution: ProfileResolution,
    section: Result<ConfigSection, ProfileError>,
}

impl ProfileSnapshot {
    fn read(env: &ProfileEnvironment) -> Self {
        let resolution = resolve_profile_path(env);
        let section = read_profile_text(&resolution).map(|text| parse_config_section(&text));
        Self { resolution, section }
    }

    #[cfg(any(test, feature = "gui"))]
    fn into_startup(self) -> (SettingsRead, crate::g2_store::StartupHistory) {
        let history = crate::g2_store::scheduling_history(self.section.as_ref());
        (self.into_settings(), history)
    }

    fn into_settings(self) -> SettingsRead {
        match self.section {
            Ok(section) => SettingsRead {
                settings: G2Settings::from_pairs(section.entries),
                resolution: self.resolution,
                read_error: None,
                section_present: section.section_present,
            },
            Err(error) => SettingsRead::unreadable(self.resolution, error),
        }
    }
}

/// Build the automatic-cleanup policy from the auto fields of `settings`.
///
/// Delegates to [`AutoPolicy::from_config`] with
/// `(autoreduct_enable, autoreduct_value, autoreduct_interval_enable,
/// autoreduct_interval_value)`. The function applies C's clamps again
/// (threshold 0..=100, interval 1..=1440 minutes → `interval_ms`) and leaves
/// the Rust timing policy at [`AutoPolicy::default`] values:
/// `max_snapshot_age_ms = 5_000`, `min_pause_ms = 30_000`,
/// `max_backoff_ms = 900_000`. Both triggers are disabled by default.
///
/// This uses only the auto-cleanup fields. `check_updates_period`
/// (`CheckUpdatesPeriod`, hours) is a separate updater setting and has no
/// effect here. The host is still responsible for elevation/armed gating and
/// for not enabling auto cleanup in the G2.0 slice.
pub fn auto_policy(settings: &G2Settings) -> AutoPolicy {
    AutoPolicy::from_config(
        settings.autoreduct_enable,
        u64::from(settings.autoreduct_value),
        settings.autoreduct_interval_enable,
        u64::from(settings.autoreduct_interval_value),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ProfileSource, PROFILE_FILE_NAME};
    use crate::g2_locale::TrayAction;
    use crate::status::{
        DEFAULT_MAX_BACKOFF_MS, DEFAULT_MAX_SNAPSHOT_AGE_MS, DEFAULT_MIN_PAUSE_MS,
    };
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "memreduct-g2-config-test-{}-{}-{}",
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

    fn explicit_env(profile: &Path) -> ProfileEnvironment {
        let mut environment = ProfileEnvironment::new(
            profile
                .parent()
                .expect("a temp profile path always has a parent"),
        );
        environment.explicit = Some(profile.to_path_buf());
        environment
    }

    /// Write `text` as UTF-8 into a temp profile and read it via explicit path.
    fn read_text(text: &str) -> SettingsRead {
        let dir = TempDir::new("read-text");
        let profile = dir.path().join(PROFILE_FILE_NAME);
        write_file(&profile, text.as_bytes());
        load_settings(&explicit_env(&profile))
    }

    fn utf16le_with_bom(text: &str) -> Vec<u8> {
        let mut bytes = vec![0xFF, 0xFE];
        for unit in text.encode_utf16() {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        bytes
    }

    fn all_fields_profile() -> &'static str {
        "\
; G2 settings profile
[memreduct]
Language = Deutsch
AutoreductEnable = TRUE
AutoreductValue = 150
AutoreductIntervalEnable = 1
AutoreductIntervalValue = 0
AlwaysOnTop = 1
IsStartMinimized = true
IsShowReductConfirmation = false
IsNotificationsSound = 0
BalloonCleanResults = false
LogCleanResults = 1
DiagnosticLogging = 1
TrayLevelWarning = 1000
TrayLevelDanger = 0
TrayActionDc = 2
TrayActionMc = 0
CheckUpdatesPeriod = 48
"
    }

    #[test]
    fn startup_never_combines_settings_and_history_across_profile_replacements() {
        use crate::g2_store::HistoryProblem;

        let dir = TempDir::new("startup-snapshot");
        let path = dir.path().join(PROFILE_FILE_NAME);
        let env = explicit_env(&path);
        let original = "[memreduct]\nReductMask2=1\nAutoreductIntervalEnable=1\n\
                        StatisticLastReduct=42\nRustPreviewAutoHistory=1:60000:0:2\n";
        write_file(&path, &utf16le_with_bom(original));
        let snapshot = ProfileSnapshot::read(&env);
        write_file(&path, b"[memreduct]\nReductMask2=2\nRustPreviewAutoHistory=broken\n");

        let (settings, history) = snapshot.into_startup();
        assert_eq!(settings.settings.reduct_mask, 1);
        assert!(settings.settings.autoreduct_interval_enable);
        let (seed, saved) = history.unwrap();
        assert_eq!(seed, Some(42));
        assert_eq!(saved.unwrap().consecutive_failures, 2);

        let (current, history) = load_startup(&env);
        assert_eq!(current, load_settings(&env));
        assert_eq!(current.settings.reduct_mask, 2);
        assert!(!current.settings.autoreduct_interval_enable);
        assert_eq!(history, Err(HistoryProblem::InvalidAutoHistory));
    }

    #[test]
    fn reads_all_g2_settings_from_utf8_and_uses_the_g1_resolution() {
        let dir = TempDir::new("all-fields");
        let profile = dir.path().join(PROFILE_FILE_NAME);
        write_file(&profile, all_fields_profile().as_bytes());
        let read = load_settings(&explicit_env(&profile));

        assert_eq!(read.read_error, None);
        assert!(read.profile_loaded());
        assert!(read.section_present);
        assert_eq!(read.resolution.path.as_deref(), Some(profile.as_path()));
        assert_eq!(read.resolution.source, Some(ProfileSource::Explicit));

        let settings = &read.settings;
        assert_eq!(settings.language.as_deref(), Some("Deutsch"));
        assert!(settings.autoreduct_enable);
        assert_eq!(settings.autoreduct_value, 100, "150 is clamped to 100");
        assert!(settings.autoreduct_interval_enable);
        assert_eq!(settings.autoreduct_interval_value, 1, "0 is clamped to 1 minute");
        assert!(settings.always_on_top);
        assert!(settings.is_start_minimized);
        assert!(!settings.is_show_reduct_confirmation);
        assert!(!settings.is_notifications_sound);
        assert!(!settings.balloon_clean_results);
        assert!(settings.log_clean_results);
        assert!(settings.diagnostic_logging);
        assert_eq!(settings.tray_level_warning, 100, "1000 is clamped to 100");
        assert_eq!(settings.tray_level_danger, 0);
        assert_eq!(settings.tray_action_dc, TrayAction::TaskManager);
        assert_eq!(settings.tray_action_mc, TrayAction::ShowHide);
        assert_eq!(settings.check_updates_period, 48);
    }

    #[test]
    fn utf16le_bom_and_utf8_produce_the_same_g2_settings() {
        let text = "\
[memreduct]
Language=Русский
DiagnosticLogging=true
AutoreductEnable=true
AutoreductValue=75
AutoreductIntervalEnable=1
AutoreductIntervalValue=90
TrayLevelDanger=80
TrayActionDc=2
";
        let from_utf8 = read_text(text);
        assert_eq!(from_utf8.read_error, None);
        assert!(from_utf8.section_present);

        let dir = TempDir::new("utf16le");
        let local_profile = dir.path().join(PROFILE_FILE_NAME);
        write_file(&local_profile, &utf16le_with_bom(text));
        // No explicit override: a local memreduct.ini is the C portable path,
        // so this also exercises the reused resolve_profile_path.
        let from_utf16 = load_settings(&ProfileEnvironment::new(dir.path()));

        assert_eq!(from_utf16.read_error, None);
        assert!(from_utf16.profile_loaded());
        assert!(from_utf16.section_present);
        assert_eq!(from_utf16.resolution.path, Some(local_profile));
        assert_eq!(from_utf16.resolution.source, Some(ProfileSource::Portable));
        assert_eq!(from_utf16.settings, from_utf8.settings);

        let settings = &from_utf16.settings;
        assert_eq!(settings.language.as_deref(), Some("Русский"));
        assert!(settings.diagnostic_logging);
        assert!(!settings.log_clean_results);
        assert!(settings.autoreduct_enable);
        assert_eq!(settings.autoreduct_value, 75);
        assert!(settings.autoreduct_interval_enable);
        assert_eq!(settings.autoreduct_interval_value, 90);
        assert_eq!(settings.tray_level_danger, 80);
        assert_eq!(settings.tray_action_dc, TrayAction::TaskManager);
    }

    #[test]
    fn desktop_prompts_honor_the_profile_without_changing_cli_or_automatic_cleanup() {
        let dir = TempDir::new("desktop-prompts");
        let path = dir.path().join(PROFILE_FILE_NAME);
        let env = explicit_env(&path);
        let base = "[memreduct]\nReductMask2=0x81\nIsAllowStandbyListCleanup=1\nAutoreductEnable=1\n";
        write_file(&path, base.as_bytes());
        let cli = crate::config::load_profile(&env);
        let policy = auto_policy(&load_settings(&env).settings);
        assert_eq!(cli.reduct_mask2, 0x81);
        assert!(cli.allow_standby_list_cleanup);
        assert!(policy.threshold_enabled);

        for (extra, confirm, notify) in [
            ("", false, false),
            ("IsShowReductConfirmation=1\n", true, false),
            ("BalloonCleanResults=TRUE\n", false, true),
            ("isshowreductconfirmation = true\nBalloonCleanResults=1\n", true, true),
            ("IsShowReductConfirmation=0\nBalloonCleanResults=false\n", false, false),
            ("IsShowReductConfirmation=1\nIsShowReductConfirmation=0\n[memreduct]\nBalloonCleanResults=1\n", true, false),
        ] {
            write_file(&path, &utf16le_with_bom(&format!("{base}{extra}")));
            let (read, _) = load_startup(&env);
            assert!(read.profile_loaded());
            assert_eq!(read.settings.is_show_reduct_confirmation, confirm, "{extra}");
            assert_eq!(read.settings.balloon_clean_results, notify, "{extra}");
            assert_eq!(read.settings.reduct_mask, cli.reduct_mask2);
            assert_eq!(read.settings.allow_standby_list_cleanup, cli.allow_standby_list_cleanup);
            assert_eq!(crate::config::load_profile(&env), cli);
            assert_eq!(auto_policy(&read.settings), policy);
        }
    }

    #[test]
    fn diagnostics_require_a_separate_explicit_opt_in_in_the_first_profile_section() {
        let legacy = read_text("[memreduct]\nLogCleanResults=1\n");
        assert!(legacy.settings.log_clean_results);
        assert!(!legacy.settings.diagnostic_logging);
        for value in ["", "false", "0", "2", "-1", "yes", "1 ; comment"] {
            let profile = format!(
                "[memreduct]\nDiagnosticLogging={value}\ndiagnosticlogging=1\n[memreduct]\nDiagnosticLogging=1\n"
            );
            let read = read_text(&profile);
            assert!(read.profile_loaded());
            assert!(!read.settings.diagnostic_logging, "unexpected opt-in for {value:?}");
        }
        let explicit = read_text("[MEMREDUCT]\n DIAGNOSTICLOGGING = TrUe \nLogCleanResults=0\n");
        assert!(explicit.settings.diagnostic_logging);
        assert!(!explicit.settings.log_clean_results);
    }

    #[test]
    fn missing_file_returns_defaults_not_found_and_preserves_resolution() {
        let dir = TempDir::new("missing");
        let profile = dir.path().join(PROFILE_FILE_NAME);
        let read = load_settings(&explicit_env(&profile));

        assert_eq!(read.read_error, Some(ProfileError::NotFound));
        assert!(!read.profile_loaded());
        assert!(!read.section_present);
        assert_eq!(read.settings, G2Settings::default());
        assert_eq!(read.resolution.path.as_deref(), Some(profile.as_path()));
        assert_eq!(read.resolution.source, Some(ProfileSource::Explicit));
    }

    #[test]
    fn unavailable_profile_path_returns_no_profile_path_and_defaults() {
        let dir = TempDir::new("no-path");
        let environment = ProfileEnvironment::new(dir.path());
        assert_eq!(
            crate::config::resolve_profile_path(&environment).path,
            None,
            "test setup: no explicit path, portable marker or roaming AppData"
        );

        let read = load_settings(&environment);
        assert_eq!(read.read_error, Some(ProfileError::NoProfilePath));
        assert!(!read.profile_loaded());
        assert!(!read.section_present);
        assert_eq!(read.settings, G2Settings::default());
        assert_eq!(read.resolution.path, None);
    }

    #[test]
    fn io_error_is_explicit_and_returns_defaults() {
        let dir = TempDir::new("io-error");
        let directory_as_profile = dir.path().join("this-is-a-directory");
        fs::create_dir(&directory_as_profile).unwrap();

        let read = load_settings(&explicit_env(&directory_as_profile));
        assert!(
            matches!(read.read_error, Some(ProfileError::Io { .. })),
            "reading a directory must be an explicit I/O error, got {:?}",
            read.read_error
        );
        assert!(!read.profile_loaded());
        assert!(!read.section_present);
        assert_eq!(read.settings, G2Settings::default());
    }

    #[test]
    fn encoding_errors_are_explicit_and_return_defaults() {
        for (bytes, expected) in [
            (
                vec![0xFF, 0xFE, 0x5B],
                ProfileError::InvalidEncoding("UTF-16LE"),
            ),
            (
                vec![0xFE, 0xFF, 0x00, 0x5B],
                ProfileError::UnsupportedEncoding,
            ),
            (
                vec![0xEF, 0xBB, 0xBF, 0xFF, 0xFE, 0x00],
                ProfileError::InvalidEncoding("UTF-8"),
            ),
            (
                vec![0x00, 0x00, 0xFE, 0xFF, 0x00, 0x00, 0x00, 0x5B],
                ProfileError::UnsupportedEncoding,
            ),
        ] {
            let dir = TempDir::new("bad-encoding");
            let profile = dir.path().join(PROFILE_FILE_NAME);
            write_file(&profile, &bytes);
            let read = load_settings(&explicit_env(&profile));
            assert_eq!(read.read_error, Some(expected), "bytes {bytes:?}");
            assert!(!read.profile_loaded());
            assert!(!read.section_present);
            assert_eq!(read.settings, G2Settings::default());
        }
    }

    #[test]
    fn wrong_section_mem_red_uct_is_ignored_but_memreduct_is_case_insensitive() {
        let wrong = read_text(
            "[Mem Reduct]\nLanguage=Deutsch\nAutoreductEnable=true\nAutoreductValue=10\n",
        );
        assert_eq!(wrong.read_error, None);
        assert!(!wrong.section_present, "[Mem Reduct] is not [memreduct]");
        assert_eq!(wrong.settings, G2Settings::default());

        let mixed_case = read_text(
            "[Mem Reduct]\nLanguage=Deutsch\n[MEMREDUCT]\nAutoreductValue=42\nAlwaysOnTop=1\n",
        );
        assert_eq!(mixed_case.read_error, None);
        assert!(mixed_case.section_present);
        assert_eq!(mixed_case.settings.language, None, "wrong section must not leak");
        assert_eq!(mixed_case.settings.autoreduct_value, 42);
        assert!(mixed_case.settings.always_on_top);
    }

    #[test]
    fn first_key_in_the_first_section_wins_case_insensitively() {
        let read = read_text(
            "\
[memreduct]
AutoreductValue=40
autoreductvalue=80
TrayLevelWarning=60
Language=Deutsch
[memreduct]
AUTOREDUCTVALUE=99
AlwaysOnTop=1
TrayLevelWarning=10
Language=Russian
",
        );
        assert_eq!(read.read_error, None);
        assert!(read.section_present);
        assert_eq!(read.settings.autoreduct_value, 40, "first key wins");
        assert_eq!(read.settings.tray_level_warning, 60, "first key wins");
        assert_eq!(read.settings.language.as_deref(), Some("Deutsch"));
        assert!(
            !read.settings.always_on_top,
            "later sections do not supply missing keys"
        );
    }

    #[test]
    fn comments_keys_before_section_malformed_lines_and_trimming() {
        let read = read_text(
            "\
Language=Deutsch
AutoreductValue=33
; whole-line comment before the section
# another whole-line comment
[memreduct]
; AutoreductValue=1
# AutoreductValue=2
  AutoreductValue  =  55  
IsStartMinimized = true
unknownKey=whatever
line without equals
",
        );
        assert_eq!(read.read_error, None);
        assert!(read.section_present);
        assert_eq!(read.settings.language, None, "keys before a section are ignored");
        assert_eq!(read.settings.autoreduct_value, 55, "spaces around key/value are trimmed");
        assert!(read.settings.is_start_minimized);
        assert_eq!(read.settings.tray_level_warning, 70, "unknown keys do not change defaults");

        // There are no inline comments in the C dialect: everything after '='
        // is the value, so this is an invalid number and keeps the default.
        let inline = read_text("[memreduct]\nAutoreductValue=55 ; not a comment\n");
        assert_eq!(inline.read_error, None);
        assert_eq!(inline.settings.autoreduct_value, 90);
    }

    #[test]
    fn settings_do_not_retrim_unicode_whitespace_in_names_or_numbers() {
        let read = read_text(concat!(
            "[memreduct]\n",
            "\u{a0}AutoreductValue=55\n",
            "AutoreductValue=\u{a0}70\n",
            "IsStartMinimized=true\u{a0}\n",
            "AlwaysOnTop=\u{a0}1\n",
            "ReductMask2=0x3B\u{a0}\n",
            " \tTrayLevelWarning \t= \t75 \t\n"
        ));
        let defaults = G2Settings::default();
        assert_eq!(read.settings.autoreduct_value, defaults.autoreduct_value);
        assert_eq!(read.settings.is_start_minimized, defaults.is_start_minimized);
        assert_eq!(read.settings.always_on_top, defaults.always_on_top);
        assert_eq!(read.settings.reduct_mask, 0);
        assert_eq!(read.settings.tray_level_warning, 75);
    }

    #[test]
    fn empty_file_missing_section_and_empty_values_return_defaults() {
        let empty_file = read_text("");
        assert_eq!(empty_file.read_error, None);
        assert!(empty_file.profile_loaded());
        assert!(!empty_file.section_present);
        assert_eq!(empty_file.settings, G2Settings::default());

        let empty_section = read_text("[memreduct]\n");
        assert_eq!(empty_section.read_error, None);
        assert!(empty_section.section_present);
        assert_eq!(empty_section.settings, G2Settings::default());

        let empty_values = read_text(
            "[memreduct]\nLanguage=\nAutoreductEnable=\nAutoreductValue=\nAutoreductIntervalValue=\nTrayLevelDanger=\nTrayActionDc=\n",
        );
        assert_eq!(empty_values.read_error, None);
        assert!(empty_values.section_present);
        assert_eq!(empty_values.settings, G2Settings::default());
    }

    #[test]
    fn profile_values_are_clamped_by_the_g2_settings_parser() {
        let read = read_text(
            "\
[memreduct]
AutoreductValue=150
AutoreductIntervalValue=9999
TrayLevelWarning=101
TrayLevelDanger=0
TrayActionDc=3
TrayActionMc=2
",
        );
        assert_eq!(read.read_error, None);
        assert_eq!(read.settings.autoreduct_value, 100);
        assert_eq!(read.settings.autoreduct_interval_value, 1_440);
        assert_eq!(read.settings.tray_level_warning, 100);
        assert_eq!(read.settings.tray_level_danger, 0);
        assert_eq!(
            read.settings.tray_action_dc,
            TrayAction::ShowHide,
            "out-of-range tray action keeps the default"
        );
        assert_eq!(read.settings.tray_action_mc, TrayAction::TaskManager);

        let low = read_text(
            "[memreduct]\nAutoreductValue=0\nAutoreductIntervalValue=0\nTrayLevelWarning=0\nTrayLevelDanger=999\n",
        );
        assert_eq!(low.settings.autoreduct_value, 0);
        assert_eq!(low.settings.autoreduct_interval_value, 1, "interval clamps to 1 minute");
        assert_eq!(low.settings.tray_level_warning, 0);
        assert_eq!(low.settings.tray_level_danger, 100);
    }

    #[test]
    fn auto_policy_uses_only_the_auto_fields_and_keeps_rust_timing_defaults() {
        let settings = G2Settings::from_pairs([
            ("AutoreductEnable", "true"),
            ("AutoreductValue", "85"),
            ("AutoreductIntervalEnable", "1"),
            ("AutoreductIntervalValue", "45"),
            ("CheckUpdatesPeriod", "0"),
        ]);
        let policy = auto_policy(&settings);
        assert!(policy.threshold_enabled);
        assert_eq!(policy.threshold_percent, 85);
        assert!(policy.interval_enabled);
        assert_eq!(policy.interval_ms, 45 * 60_000);
        assert_eq!(policy.max_snapshot_age_ms, DEFAULT_MAX_SNAPSHOT_AGE_MS);
        assert_eq!(policy.min_pause_ms, DEFAULT_MIN_PAUSE_MS);
        assert_eq!(policy.max_backoff_ms, DEFAULT_MAX_BACKOFF_MS);
        assert_eq!(policy, AutoPolicy::from_config(true, 85, true, 45));
    }

    #[test]
    fn auto_policy_of_default_settings_is_the_disabled_default() {
        let policy = auto_policy(&G2Settings::default());
        assert_eq!(policy, AutoPolicy::default());
        assert!(!policy.threshold_enabled);
        assert!(!policy.interval_enabled);
        assert_eq!(policy.threshold_percent, 90);
        assert_eq!(policy.interval_ms, 30 * 60_000);
    }

    #[test]
    fn auto_policy_from_a_loaded_profile_reflects_triggers_and_clamps() {
        let read = read_text(
            "\
[memreduct]
AutoreductEnable=true
AutoreductValue=150
AutoreductIntervalEnable=true
AutoreductIntervalValue=0
",
        );
        assert_eq!(read.read_error, None);
        let policy = auto_policy(&read.settings);
        assert!(policy.threshold_enabled);
        assert_eq!(policy.threshold_percent, 100);
        assert!(policy.interval_enabled);
        assert_eq!(policy.interval_ms, 60_000);
        assert_eq!(policy.max_snapshot_age_ms, DEFAULT_MAX_SNAPSHOT_AGE_MS);
        assert_eq!(policy.min_pause_ms, DEFAULT_MIN_PAUSE_MS);
        assert_eq!(policy.max_backoff_ms, DEFAULT_MAX_BACKOFF_MS);
    }
}
