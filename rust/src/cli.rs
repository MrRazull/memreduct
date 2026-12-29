//! Command-line surface: parse argv (without the executable name) into the
//! request model — command, options, clean mode — and reject unsupported
//! combinations. No printing, no process exit and no OS calls live here.
//!
//! This follows `mr_parse_cli` from `src/core.c` and its fixtures in
//! `tests/core_tests.c`, with a Rust-only `dry-run` option for cleanup plans:
//!
//! * a switch is `-name`, `--name` or `/name`; the name is matched with
//!   ASCII-only case folding;
//! * commands: `help` (alias `?`), `version`, `status`, `clean`, `clean:full`;
//! * options: `quiet` (alias `q`), `json` and `dry-run` (clean only, without quiet);
//! * routine's GUI switches `minimized`, `portable`, `nowow64`, `install` and
//!   `uninstall` are accepted and ignored;
//! * at most one command; no option without a command; no options with
//!   `help`/`version`; no `quiet` together with `json`; no `quiet` with
//!   `status`.
//!
//! An empty argument list is the GUI request ([`Command::Gui`]). The
//! executable name is **not** part of `args`: pass what C passes to
//! `mr_parse_cli(argc - 1, argv + 1)` — for example
//! `std::env::args_os().skip(1)`.
//!
//! ```
//! use memreduct_core::cli::{parse_args, Command};
//!
//! let cli = parse_args(["--clean", "--json"]).unwrap();
//! assert_eq!(cli.command, Command::Clean);
//! assert!(cli.options.json);
//! assert!(!cli.clean_full); // `--clean` is not an explicit full request
//!
//! assert_eq!(
//!     parse_args(Vec::<&str>::new()).unwrap().command,
//!     Command::Gui
//! );
//! assert!(parse_args(["--clean", "--quiet", "--json"]).is_err());
//! ```

use std::ffi::OsStr;
use std::fmt;

/// Command selected by the command line (C: `MR_CLI_ACTION`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Command {
    /// No command token: start the GUI. The result of an empty argument list.
    Gui,
    Help,
    Version,
    Status,
    Clean,
}

/// Modifiers accepted by the parser.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Options {
    /// `quiet` or `q`: suppress the success output of `clean`.
    pub quiet: bool,
    /// `json`: print one JSON object for `status` or `clean`.
    pub json: bool,
    /// `dry-run`: build and print the ordered cleanup plan.
    pub dry_run: bool,
}

/// A successfully parsed command line: a pure request for the caller.
///
/// [`parse_args`] guarantees these invariants:
///
/// * `command` is [`Command::Gui`] exactly for an empty argv or argv made only
///   of the legacy routine switches;
/// * `quiet` and `json` are never both set;
/// * `quiet` and `clean_full` are only ever set for [`Command::Clean`];
/// * `dry_run` is only set for [`Command::Clean`] without `quiet`;
/// * `json` is only set for [`Command::Status`] and [`Command::Clean`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Cli {
    pub command: Command,
    pub options: Options,
    /// `true` exactly when `clean:full` was named. `--clean` leaves this
    /// `false` and asks for the configured/default mask; `clean_full == true`
    /// is the explicit request for every region (`0xFF`). The parser never
    /// chooses a mask, it only reports the request.
    pub clean_full: bool,
}

impl Cli {
    /// `true` for the plain (arguments-free or legacy-only) GUI launch.
    #[must_use]
    pub const fn is_gui(&self) -> bool {
        matches!(self.command, Command::Gui)
    }
}

/// A rejected command line.
///
/// Every variant maps to exit code 2 ("invalid command line"), including
/// Rust-specific validation. The variant names the cause. `Display` is
/// meant for diagnostics, while the public usage text belongs to the caller
/// (the C message is deliberately generic).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CliError {
    /// The token is not a switch: an empty string, `-`, `--`, `/` or a
    /// plain word that starts with neither `-` nor `/`.
    NotASwitch,
    /// A switch whose name the Rust parser does not recognize.
    UnknownSwitch,
    /// The argument is not valid Unicode (for example an unpaired UTF-16
    /// surrogate). C compares raw wide strings; safe Rust refuses to lose
    /// data. This is still a command-line error (exit code 2).
    NonUnicode,
    /// An option (`quiet`/`json`) was supplied without any command.
    MissingCommand,
    /// A second command token was supplied, the same or a different one.
    DuplicateCommand,
    /// `help` or `version` was combined with an option.
    OptionWithHelpOrVersion,
    /// `quiet` and `json` were both requested.
    QuietAndJson,
    /// `quiet` was requested together with `status`.
    QuietWithStatus,
    /// `dry-run` requires `clean` or `clean:full`.
    DryRunWithoutClean,
    /// `dry-run` must produce a plan, so quiet is invalid.
    QuietWithDryRun,
}

impl fmt::Display for CliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotASwitch => "argument is not a switch (expected -name, --name or /name)",
            Self::UnknownSwitch => "unknown switch",
            Self::NonUnicode => "argument is not valid Unicode",
            Self::MissingCommand => "an option was given without a command",
            Self::DuplicateCommand => "only one command is allowed",
            Self::OptionWithHelpOrVersion => "help and version cannot be combined with options",
            Self::QuietAndJson => "quiet and json cannot be combined",
            Self::QuietWithStatus => "quiet is only supported with clean",
            Self::DryRunWithoutClean => "dry-run is only supported with clean",
            Self::QuietWithDryRun => "quiet and dry-run cannot be combined",
        })
    }
}

impl std::error::Error for CliError {}

/// Routine's application-bootstrap switches. C consumes them before the CLI
/// parser (see `mr_is_legacy_switch`); we accept and ignore them so existing
/// GUI shortcuts keep working. They are not commands and never conflict with
/// options or a command, in any position. Repetition is allowed.
const LEGACY_SWITCHES: [&str; 5] = [
    "minimized",
    "portable",
    "nowow64",
    "install",
    "uninstall",
];

/// Parse the command line **without the executable name**.
///
/// `args` is exactly the slice C passes to `mr_parse_cli` after dropping
/// `argv[0]`. Do not include the program name: like C, the parser does not
/// skip the first item. An empty iterator yields [`Command::Gui`].
///
/// The function is pure: no environment access, no printing, no OS calls.
/// On any error the caller maps to the C usage error (exit code 2).
///
/// # Errors
///
/// Returns a [`CliError`] for an unknown switch, a non-switch token, a
/// non-Unicode token, a second command, options without a command, options
/// with `help`/`version`, `quiet` + `json`, or `quiet` + `status`.
///
/// # Examples
///
/// ```
/// use memreduct_core::cli::{parse_args, Command};
///
/// let cli = parse_args(["-status", "--json"]).unwrap();
/// assert_eq!(cli.command, Command::Status);
/// assert!(cli.options.json);
/// ```
pub fn parse_args<I, S>(args: I) -> Result<Cli, CliError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut action: Option<Command> = None;
    let mut options = Options::default();
    let mut clean_full = false;

    for item in args {
        // C works on UTF-16 directly. A token that is not Unicode cannot be
        // compared with ASCII names without a lossy conversion, so reject it.
        let Some(arg) = item.as_ref().to_str() else {
            return Err(CliError::NonUnicode);
        };

        let Some(body) = switch_body(arg) else {
            return Err(CliError::NotASwitch);
        };

        let token_action = if body.eq_ignore_ascii_case("help") || body == "?" {
            Some(Command::Help)
        } else if body.eq_ignore_ascii_case("version") {
            Some(Command::Version)
        } else if body.eq_ignore_ascii_case("status") {
            Some(Command::Status)
        } else if body.eq_ignore_ascii_case("clean") {
            Some(Command::Clean)
        } else if body.eq_ignore_ascii_case("clean:full") {
            clean_full = true;
            Some(Command::Clean)
        } else if body.eq_ignore_ascii_case("quiet") || body.eq_ignore_ascii_case("q") {
            options.quiet = true;
            None
        } else if body.eq_ignore_ascii_case("json") {
            options.json = true;
            None
        } else if body.eq_ignore_ascii_case("dry-run") {
            options.dry_run = true;
            None
        } else if is_legacy_switch(body) {
            None
        } else {
            return Err(CliError::UnknownSwitch);
        };

        if let Some(next) = token_action {
            if action.is_some() {
                return Err(CliError::DuplicateCommand);
            }
            action = Some(next);
        }
    }

    // The post-scan validation below repeats the order of checks in C.

    let Some(command) = action else {
        if options.quiet || options.json || options.dry_run {
            return Err(CliError::MissingCommand);
        }

        // Setting `clean_full` also sets the Clean action, so it is always
        // false here; the field is normalised explicitly for clarity.
        debug_assert!(!clean_full);
        return Ok(Cli {
            command: Command::Gui,
            options,
            clean_full: false,
        });
    };

    if options.dry_run {
        if command != Command::Clean {
            return Err(CliError::DryRunWithoutClean);
        }
        if options.quiet {
            return Err(CliError::QuietWithDryRun);
        }
    }

    if matches!(command, Command::Help | Command::Version) {
        if options.quiet || options.json {
            return Err(CliError::OptionWithHelpOrVersion);
        }
    } else {
        if options.quiet && options.json {
            return Err(CliError::QuietAndJson);
        }
        if command == Command::Status && options.quiet {
            return Err(CliError::QuietWithStatus);
        }
    }

    Ok(Cli {
        command,
        options,
        clean_full,
    })
}

/// Return the name after a documented switch prefix. C also strips the
/// undocumented mixed prefix `/-`. Rust keeps the dash in the name and
/// rejects the token before dispatch.
///
/// Accepted prefixes are `-`, `--` and `/`; the prefix must be followed by at
/// least one character (`-`, `--`, `/` alone are not switches). The `--`
/// check comes first so that `---help` has the body `-help` and is an unknown
/// switch, exactly as in C.
fn switch_body(arg: &str) -> Option<&str> {
    let body = arg
        .strip_prefix("--")
        .or_else(|| arg.strip_prefix('-'))
        .or_else(|| arg.strip_prefix('/'))?;

    (!body.is_empty()).then_some(body)
}

/// C's `mr_is_legacy_switch`: ASCII case-insensitive match of `body` against
/// the five routine bootstrap switches.
fn is_legacy_switch(body: &str) -> bool {
    LEGACY_SWITCHES
        .iter()
        .any(|name| body.eq_ignore_ascii_case(name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    /// Build an expected request without repeating the struct literal.
    const fn request(command: Command, quiet: bool, json: bool, clean_full: bool) -> Cli {
        Cli {
            command,
            options: Options { quiet, json, dry_run: false },
            clean_full,
        }
    }

    const GUI: Cli = request(Command::Gui, false, false, false);

    /// The accepted rows of `g_parse_cases` in `tests/core_tests.c`, one for
    /// one. Columns: name, argv, command, quiet, json, clean_full.
    const C_VALID_CASES: &[(&str, &[&str], Command, bool, bool, bool)] = &[
        ("no arguments", &[], Command::Gui, false, false, false),
        ("--help", &["--help"], Command::Help, false, false, false),
        ("-help", &["-help"], Command::Help, false, false, false),
        ("/?", &["/?"], Command::Help, false, false, false),
        ("/help", &["/help"], Command::Help, false, false, false),
        (
            "--HELP case-insensitive",
            &["--HeLp"],
            Command::Help,
            false,
            false,
            false,
        ),
        (
            "--version",
            &["--version"],
            Command::Version,
            false,
            false,
            false,
        ),
        (
            "-version",
            &["-VERSION"],
            Command::Version,
            false,
            false,
            false,
        ),
        (
            "--status",
            &["--status"],
            Command::Status,
            false,
            false,
            false,
        ),
        (
            "-status --json",
            &["-status", "--json"],
            Command::Status,
            false,
            true,
            false,
        ),
        (
            "--json --status",
            &["--json", "--status"],
            Command::Status,
            false,
            true,
            false,
        ),
        (
            "--clean",
            &["--clean"],
            Command::Clean,
            false,
            false,
            false,
        ),
        (
            "-clean",
            &["-clean"],
            Command::Clean,
            false,
            false,
            false,
        ),
        (
            "--clean:full",
            &["--clean:full"],
            Command::Clean,
            false,
            false,
            true,
        ),
        (
            "-clean:full",
            &["-clean:full"],
            Command::Clean,
            false,
            false,
            true,
        ),
        (
            "--clean --json",
            &["--clean", "--json"],
            Command::Clean,
            false,
            true,
            false,
        ),
        (
            "--clean --quiet",
            &["--clean", "--quiet"],
            Command::Clean,
            true,
            false,
            false,
        ),
        (
            "-clean -q",
            &["-clean", "-q"],
            Command::Clean,
            true,
            false,
            false,
        ),
        (
            "--clean:full --json",
            &["--clean:full", "--json"],
            Command::Clean,
            false,
            true,
            true,
        ),
        (
            "--clean:full --quiet",
            &["--clean:full", "--quiet"],
            Command::Clean,
            true,
            false,
            true,
        ),
        (
            "--clean -minimized",
            &["--clean", "-minimized"],
            Command::Clean,
            false,
            false,
            false,
        ),
        (
            "-minimized --help",
            &["-minimized", "--help"],
            Command::Help,
            false,
            false,
            false,
        ),
        (
            "/clean:full /json",
            &["/clean:full", "/json"],
            Command::Clean,
            false,
            true,
            true,
        ),
        (
            "legacy minimized",
            &["-minimized"],
            Command::Gui,
            false,
            false,
            false,
        ),
        (
            "legacy portable minimized",
            &["--portable", "-minimized"],
            Command::Gui,
            false,
            false,
            false,
        ),
        (
            "legacy nowow64",
            &["-nowow64"],
            Command::Gui,
            false,
            false,
            false,
        ),
        (
            "legacy install",
            &["-install"],
            Command::Gui,
            false,
            false,
            false,
        ),
        (
            "legacy uninstall",
            &["-uninstall"],
            Command::Gui,
            false,
            false,
            false,
        ),
    ];

    /// The rejected rows of `g_parse_cases`, with the exact Rust cause. The
    /// C row `{ "--help", NULL }` is not representable in Rust and is covered
    /// by `c_null_argument_row_has_no_rust_equivalent`.
    const C_INVALID_CASES: &[(&str, &[&str], CliError)] = &[
        (
            "unknown long option",
            &["--bogus"],
            CliError::UnknownSwitch,
        ),
        (
            "unknown after valid action",
            &["--clean", "--bogus"],
            CliError::UnknownSwitch,
        ),
        ("plain argument", &["clean"], CliError::NotASwitch),
        ("empty argument", &[""], CliError::NotASwitch),
        ("single dash", &["-"], CliError::NotASwitch),
        ("triple dash", &["---help"], CliError::UnknownSwitch),
        ("double slash", &["//help"], CliError::UnknownSwitch),
        (
            "options without action",
            &["--json"],
            CliError::MissingCommand,
        ),
        (
            "quiet without action",
            &["--quiet"],
            CliError::MissingCommand,
        ),
        // The C fixture used to say argc=2 for three tokens; the repository
        // fixture is now argc=3 and this row carries all three arguments.
        (
            "quiet and json",
            &["--clean", "--quiet", "--json"],
            CliError::QuietAndJson,
        ),
        (
            "status quiet",
            &["--status", "--quiet"],
            CliError::QuietWithStatus,
        ),
        (
            "help with json",
            &["--help", "--json"],
            CliError::OptionWithHelpOrVersion,
        ),
        (
            "version with quiet",
            &["--version", "--quiet"],
            CliError::OptionWithHelpOrVersion,
        ),
        (
            "duplicate help",
            &["--help", "--help"],
            CliError::DuplicateCommand,
        ),
        (
            "duplicate clean",
            &["--clean", "--clean"],
            CliError::DuplicateCommand,
        ),
        (
            "two different actions",
            &["--help", "--version"],
            CliError::DuplicateCommand,
        ),
        (
            "clean and clean:full",
            &["--clean", "--clean:full"],
            CliError::DuplicateCommand,
        ),
        (
            "legacy with json only",
            &["-minimized", "--json"],
            CliError::MissingCommand,
        ),
    ];

    #[test]
    fn ported_table_counts_match_the_c_fixture() {
        // g_parse_cases has 47 rows: 28 accepted and 19 rejected. One rejected
        // row ("null argument") is a C pointer case with no Rust value,
        // leaving the 46 ported rows checked below.
        assert_eq!(C_VALID_CASES.len(), 28);
        assert_eq!(C_INVALID_CASES.len(), 18);
    }

    #[test]
    fn ported_g_parse_cases_valid() {
        for &(name, args, command, quiet, json, clean_full) in C_VALID_CASES {
            let expected = request(command, quiet, json, clean_full);
            let actual = parse_args(args)
                .unwrap_or_else(|error| panic!("{name}: unexpected error: {error:?}"));
            assert_eq!(actual, expected, "{name}: args={args:?}");
        }
    }

    #[test]
    fn ported_g_parse_cases_invalid() {
        for &(name, args, expected) in C_INVALID_CASES {
            match parse_args(args) {
                Ok(cli) => panic!("{name}: expected {expected:?}, got Ok({cli:?})"),
                Err(actual) => assert_eq!(actual, expected, "{name}: args={args:?}"),
            }
        }
    }

    #[test]
    fn c_null_argument_row_has_no_rust_equivalent() {
        // g_parse_cases has `{ "--help", NULL }` which mr_parse_cli rejects
        // because a NULL argv element is invalid. Rust's input is a sequence
        // of `S: AsRef<OsStr>`, not nullable pointers, so no value can mean
        // NULL and the row cannot be expressed. The other C NULL checks
        // (argc < 0, argv == NULL with argc > 0, NULL output pointers) are C
        // API guards as well. The Rust equivalent of `argc == 0, argv == NULL`
        // is an empty iterator, which is accepted as GUI.
        assert_eq!(parse_args(std::iter::empty::<&str>()), Ok(GUI));

        // An embedded NUL is data, not an argv terminator. A real Windows
        // command line cannot contain one; pin the safe behavior anyway.
        // (C would stop its wide-string compare at NUL and see "--help".)
        assert_eq!(parse_args(["--help\0"]), Err(CliError::UnknownSwitch));
        assert_eq!(parse_args(["\0"]), Err(CliError::NotASwitch));
    }

    #[test]
    fn empty_input_is_the_gui_request() {
        assert_eq!(parse_args(Vec::<&str>::new()), Ok(GUI));
        assert_eq!(parse_args(std::iter::empty::<&str>()), Ok(GUI));
        assert_eq!(parse_args(Vec::<OsString>::new()), Ok(GUI));
        assert!(GUI.is_gui());
        assert!(!request(Command::Help, false, false, false).is_gui());
    }

    #[test]
    fn caller_must_remove_the_executable_name() {
        // C passes argc - 1 and argv + 1 to mr_parse_cli. parse_args takes
        // the same slice, so the full args_os() must fail rather than being
        // silently "fixed" by skipping its first item.
        assert_eq!(
            parse_args(["memreduct.exe", "--help"]),
            Err(CliError::NotASwitch)
        );

        let parsed = parse_args(["memreduct.exe", "--help"].into_iter().skip(1));
        assert_eq!(parsed, Ok(request(Command::Help, false, false, false)));
    }

    #[test]
    fn accepts_any_as_ref_os_str_iterator() {
        assert_eq!(
            parse_args([String::from("--status"), String::from("--json")]),
            Ok(request(Command::Status, false, true, false))
        );
        assert_eq!(
            parse_args([OsString::from("--clean"), OsString::from("-q")]),
            Ok(request(Command::Clean, true, false, false))
        );
        let args = [OsString::from("-minimized"), OsString::from("--clean:full")];
        assert_eq!(
            parse_args(args.iter()),
            Ok(request(Command::Clean, false, false, true))
        );
        assert_eq!(
            parse_args(&args[..]),
            Ok(request(Command::Clean, false, false, true))
        );
        assert_eq!(
            parse_args(["--status", "--json"].into_iter()),
            Ok(request(Command::Status, false, true, false))
        );
    }

    #[test]
    fn all_three_prefixes_and_ascii_case_are_accepted() {
        // C's mr_is_switch accepts a single dash, a double dash and a slash.
        assert_eq!(
            parse_args(["-?"]),
            Ok(request(Command::Help, false, false, false))
        );
        assert_eq!(
            parse_args(["--?"]),
            Ok(request(Command::Help, false, false, false))
        );
        assert_eq!(
            parse_args(["/version"]),
            Ok(request(Command::Version, false, false, false))
        );
        assert_eq!(
            parse_args(["-STATUS", "/json"]),
            Ok(request(Command::Status, false, true, false))
        );
        assert_eq!(
            parse_args(["/CLEAN:FuLl", "-Q"]),
            Ok(request(Command::Clean, true, false, true))
        );
        assert_eq!(
            parse_args(["-json", "--status"]),
            Ok(request(Command::Status, false, true, false))
        );
        assert_eq!(
            parse_args(["/q", "/clean"]),
            Ok(request(Command::Clean, true, false, false))
        );
        assert_eq!(
            parse_args(["/Clean"]),
            Ok(request(Command::Clean, false, false, false))
        );
        assert_eq!(
            parse_args(["--CLEAN:FULL"]),
            Ok(request(Command::Clean, false, false, true))
        );
    }

    #[test]
    fn mixed_slash_dash_prefix_never_dispatches_a_command() {
        // src/core.c::mr_is_switch consumes a second dash even after a slash.
        // Keep this stricter Rust behavior outside the shared C fixtures.
        for token in ["/-clean", "/-status", "/-clean:full", "/-CLEAN"] {
            assert_eq!(parse_args([token]), Err(CliError::UnknownSwitch), "{token}");
            assert_eq!(parse_args(["--json", token]), Err(CliError::UnknownSwitch), "{token}");
        }
    }

    #[test]
    fn legacy_switches_are_accepted_and_ignored_in_any_position() {
        for name in LEGACY_SWITCHES {
            for prefix in ["-", "--", "/"] {
                let lower = format!("{prefix}{name}");
                let upper = format!("{prefix}{}", name.to_ascii_uppercase());
                assert_eq!(parse_args([lower.as_str()]), Ok(GUI), "{lower}");
                assert_eq!(parse_args([upper.as_str()]), Ok(GUI), "{upper}");
            }
        }

        // Before, between and after real arguments — ignored, never a command.
        assert_eq!(
            parse_args([
                "-minimized",
                "--clean:full",
                "/portable",
                "-q",
                "--nowow64"
            ]),
            Ok(request(Command::Clean, true, false, true))
        );
        assert_eq!(
            parse_args(["--install", "--help", "-uninstall"]),
            Ok(request(Command::Help, false, false, false))
        );
        assert_eq!(
            parse_args(["--portable", "--status", "--json", "-minimized"]),
            Ok(request(Command::Status, false, true, false))
        );

        // Repeated legacy switches are allowed: they are not commands.
        assert_eq!(
            parse_args(["-minimized", "-minimized", "--portable"]),
            Ok(GUI)
        );

        // Near misses remain unknown switches.
        for bad in [
            "-minimize",
            "--portable1",
            "-nowow64x",
            "/installer",
            "--uninstal",
        ] {
            assert_eq!(parse_args([bad]), Err(CliError::UnknownSwitch), "{bad}");
        }
    }

    #[test]
    fn dry_run_requires_clean_and_accepts_json_and_full() {
        let request = parse_args(["/DRY-RUN", "--json", "-clean:full", "/portable"]).unwrap();
        assert_eq!(request.command, Command::Clean);
        assert!(request.options.dry_run);
        assert!(request.options.json);
        assert!(request.clean_full);
        assert!(parse_args(["--clean", "--dry-run"]).unwrap().options.dry_run);
        assert_eq!(parse_args(["--dry-run"]), Err(CliError::MissingCommand));
        assert_eq!(parse_args(["--status", "--dry-run"]), Err(CliError::DryRunWithoutClean));
        assert_eq!(parse_args(["--clean", "--dry-run", "-q"]), Err(CliError::QuietWithDryRun));
    }

    #[test]
    fn unknown_switches_are_rejected_including_proposed_but_unimplemented_flags() {
        // RUST.md mentions --mask and --info as possible pilot flags.
        // They are not in mr_parse_cli and must not be accepted silently.
        for args in [
            &["--mask", "0xE7"][..],
            &["--clean", "--mask", "0xE7"],
            &["--clean", "--mask=0xE7"],
            &["--info"],
            &["--help", "--info"],
        ] {
            assert_eq!(parse_args(args), Err(CliError::UnknownSwitch), "{args:?}");
        }

        // No '=' value syntax, no third colon, no unknown suffix.
        for args in [
            &["--clean=1"][..],
            &["--json=1", "--status"],
            &["--status=json"],
            &["--clean:full:extra"],
            &["--clean:full=1"],
            &["--cleanx"],
            &["--clean "],
            &["--help\n"],
            &["-x"],
            &["/x"],
            &["/--help"],
            &["---"],
            &["//"],
            &["- help"],
        ] {
            assert_eq!(parse_args(args), Err(CliError::UnknownSwitch), "{args:?}");
        }

        // Tokens that are not switches at all.
        for args in [
            &["--"][..],
            &["/"],
            &["+"],
            &["+clean"],
            &[" -help"],
            &["clean "],
            &["minimized"],
            &[" "],
            &["?"],
        ] {
            assert_eq!(parse_args(args), Err(CliError::NotASwitch), "{args:?}");
        }
    }

    #[test]
    fn unsupported_combinations_are_rejected() {
        // A modifier requires a command. C checks the missing action first,
        // before the quiet+json conflict.
        for args in [
            &["--json"][..],
            &["--quiet"],
            &["-q"],
            &["/json"],
            &["--json", "--quiet"],
            &["--quiet", "--json"],
            &["-minimized", "--json"],
            &["--json", "-minimized"],
            &["-q", "-minimized"],
        ] {
            assert_eq!(parse_args(args), Err(CliError::MissingCommand), "{args:?}");
        }

        // quiet + json is never allowed, in either order and for clean/full.
        for args in [
            &["--clean", "--quiet", "--json"][..],
            &["--clean", "--json", "--quiet"],
            &["--quiet", "--json", "--clean"],
            &["--json", "--quiet", "--clean:full"],
            &["--clean:full", "--quiet", "--json"],
            &["--status", "--quiet", "--json"],
            &["--json", "--status", "--quiet"],
        ] {
            assert_eq!(parse_args(args), Err(CliError::QuietAndJson), "{args:?}");
        }

        // help/version allow no modifiers at all.
        for args in [
            &["--help", "--json"][..],
            &["--json", "--help"],
            &["--help", "--quiet"],
            &["-q", "--help"],
            &["--version", "--quiet"],
            &["--version", "--json"],
            &["--json", "--version"],
            &["-help", "-minimized", "--json"],
        ] {
            assert_eq!(
                parse_args(args),
                Err(CliError::OptionWithHelpOrVersion),
                "{args:?}"
            );
        }

        // status supports json, but not quiet.
        for args in [
            &["--status", "--quiet"][..],
            &["-q", "--status"],
            &["--status", "--quiet", "--minimized"],
            &["/status", "/q"],
        ] {
            assert_eq!(parse_args(args), Err(CliError::QuietWithStatus), "{args:?}");
        }
    }

    #[test]
    fn repeated_commands_are_rejected_even_when_identical() {
        for args in [
            &["--help", "--help"][..],
            &["--version", "--version"],
            &["--status", "--status"],
            &["--clean", "--clean"],
            &["--clean:full", "--clean:full"],
            &["--clean", "--clean:full"],
            &["--clean:full", "--clean"],
            &["--help", "--version"],
            &["--status", "--clean"],
            &["--clean", "--status"],
            &["--version", "--help"],
            &["--clean:full", "--status"],
            &["--status", "--clean:full"],
            &["--clean", "--help"],
            &["--help", "--clean:full"],
            &["--clean:full", "--help"],
            // The duplicate is detected while scanning, before the option.
            &["--clean", "--clean", "--json"],
        ] {
            assert_eq!(parse_args(args), Err(CliError::DuplicateCommand), "{args:?}");
        }
    }

    #[test]
    fn repeated_options_and_legacy_switches_are_accepted() {
        assert_eq!(
            parse_args(["--status", "--json", "--json"]),
            Ok(request(Command::Status, false, true, false))
        );
        assert_eq!(
            parse_args(["--clean", "--quiet", "-q"]),
            Ok(request(Command::Clean, true, false, false))
        );
        assert_eq!(
            parse_args(["--clean:full", "-json", "--json", "/json"]),
            Ok(request(Command::Clean, false, true, true))
        );
        assert_eq!(
            parse_args(["--portable", "--portable", "-minimized"]),
            Ok(GUI)
        );
        assert_eq!(
            parse_args(["-minimized", "--clean", "--portable", "-q", "--minimized"]),
            Ok(request(Command::Clean, true, false, false))
        );
    }

    #[test]
    fn scan_order_matches_the_c_parser() {
        // Scanning errors win over later command/combination checks.
        assert_eq!(
            parse_args(["--bogus", "--help"]),
            Err(CliError::UnknownSwitch)
        );
        assert_eq!(
            parse_args(["--help", "--bogus"]),
            Err(CliError::UnknownSwitch)
        );
        assert_eq!(
            parse_args(["--clean", "--status", "--bogus"]),
            Err(CliError::DuplicateCommand)
        );
        assert_eq!(
            parse_args(["--clean", "--bogus", "--status"]),
            Err(CliError::UnknownSwitch)
        );

        // Post-scan order from C: missing action, then help/version options,
        // then quiet+json, then status+quiet.
        assert_eq!(
            parse_args(["--quiet", "--json"]),
            Err(CliError::MissingCommand)
        );
        assert_eq!(
            parse_args(["--quiet", "--json", "--help"]),
            Err(CliError::OptionWithHelpOrVersion)
        );
        assert_eq!(
            parse_args(["--help", "--quiet", "--json"]),
            Err(CliError::OptionWithHelpOrVersion)
        );
        assert_eq!(
            parse_args(["--status", "--quiet", "--json"]),
            Err(CliError::QuietAndJson)
        );
    }

    #[test]
    fn accepted_requests_satisfy_the_documented_invariants() {
        for &(name, args, ..) in C_VALID_CASES {
            let cli = parse_args(args).unwrap();
            assert!(!(cli.options.quiet && cli.options.json), "{name}");
            assert!(
                !cli.options.quiet || cli.command == Command::Clean,
                "{name}"
            );
            assert!(
                !cli.options.json || matches!(cli.command, Command::Status | Command::Clean),
                "{name}"
            );
            assert!(!cli.clean_full || cli.command == Command::Clean, "{name}");
            if cli.command == Command::Gui {
                assert_eq!(cli.options, Options::default(), "{name}");
                assert!(!cli.clean_full, "{name}");
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn non_unicode_argument_is_rejected() {
        use std::os::windows::ffi::OsStringExt;

        // An unpaired UTF-16 surrogate cannot be represented as UTF-8; C's
        // wide-string compare would simply find no match (exit code 2). Rust
        // reports the cause explicitly.
        let lone_surrogate = OsString::from_wide(&[0xD800]);
        assert_eq!(parse_args([lone_surrogate]), Err(CliError::NonUnicode));

        // Even with a valid switch prefix the token is refused as a whole.
        let prefixed = OsString::from_wide(&[0x2D, 0x2D, 0xD800]);
        assert_eq!(parse_args([prefixed]), Err(CliError::NonUnicode));
    }

    #[cfg(unix)]
    #[test]
    fn non_unicode_argument_is_rejected() {
        use std::os::unix::ffi::OsStringExt;

        let invalid_utf8 = OsString::from_vec(vec![0xFF]);
        assert_eq!(parse_args([invalid_utf8]), Err(CliError::NonUnicode));

        let prefixed = OsString::from_vec(vec![b'-', b'-', 0xFF]);
        assert_eq!(parse_args([prefixed]), Err(CliError::NonUnicode));
    }
}
