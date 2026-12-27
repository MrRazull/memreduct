//! CLI dispatch shared by the standalone pilot and the desktop preview.
//!
//! The binary is deliberately thin: `cli` parses the command line, the
//! pure modules decide what to do, `win` is the only FFI layer and `output`
//! owns everything the user sees. No cleanup, elevation prompt or GUI
//! initialisation is reachable from `--help`, `--version` and `--status`.
//!
//! The subsystem matches the C reference (Windows GUI, 2). `emit` therefore
//! uses `win::ConsoleStream`, which writes to inherited/redirected handles
//! first and otherwise attaches to the parent console and opens `CONOUT$`
//! (the same fallback as C's `_app_cli_openstream`).

use std::ffi::OsString;

use crate::backend::{run_windows_cleanup, WindowsCleanupError};
use crate::cli::{self, Command};
use crate::config;
use crate::output::{
    self, CleanView, ExitCode, OutputStyle, RegionView, Rendered, StatusView, Stream,
};
use crate::{mask, plan, win};

pub fn run<I>(args: I, preview_executable: bool) -> ExitCode
where
    I: IntoIterator<Item = OsString>,
{
    let args: Vec<OsString> = args.into_iter().collect();
    let portable_requested = config::portable_switch_present(&args);
    let request = match cli::parse_args(args) {
        Ok(request) => request,
        Err(_) => return emit(&output::usage_error_output()),
    };
    let style = OutputStyle::new(request.options.quiet, request.options.json);

    match request.command {
        Command::Gui => emit(&gui_not_available_output()),
        Command::Help => emit(&output::help_output()),
        Command::Version => emit(&output::version_output()),
        Command::Status => emit(&status_command(style)),
        Command::Clean => {
            let read_profile = || {
                let environment = config::ProfileEnvironment::from_process(portable_requested);
                load_cleanup_profile(environment, preview_executable)
            };
            if request.options.dry_run {
                emit(&plan_command(request.clean_full, style.json, read_profile))
            } else {
                emit(&clean_command(request.clean_full, style, read_profile))
            }
        }
    }
}

fn emit(rendered: &Rendered) -> ExitCode {
    let mut stdout = win::ConsoleStream::stdout();
    let mut stderr = win::ConsoleStream::stderr();
    output::emit(rendered, &mut stdout, &mut stderr)
}

/// The G1 pilot is CLI-only. An empty command line would start the C GUI,
/// so the Rust pilot must say so explicitly instead of pretending to be a
/// successful command.
fn gui_not_available_output() -> Rendered {
    Rendered {
        stream: Some(Stream::Stderr),
        text: format!(
            "{} {}: the native GUI is not part of the G1 CLI pilot. Run {} --help for commands.\r\n",
            output::PROGRAM_NAME,
            output::PROGRAM_VERSION,
            output::BIN_NAME
        ),
        exit: ExitCode::Failure,
    }
}

fn status_command(style: OutputStyle) -> Rendered {
    match (win::global_memory_status(), win::try_is_elevated()) {
        (Ok(status), Ok(elevated)) => output::status_output(&status_view(&status, elevated), style),
        _ => output::internal_failure_output(),
    }
}

fn status_view(status: &win::MemoryStatus, elevated: bool) -> StatusView {
    StatusView {
        total_bytes: status.total_phys,
        used_bytes: status.used_phys(),
        available_bytes: status.avail_phys,
        // C's `--status` prints MEMORYSTATUSEX.dwMemoryLoad, not a separately
        // rounded used/total value. Keep that exact source for CLI parity.
        usage_percent: status.memory_load,
        elevated,
    }
}

fn load_cleanup_profile(
    mut environment: config::ProfileEnvironment,
    preview_executable: bool,
) -> Result<config::ConfigRead, WindowsCleanupError> {
    let preview = preview_executable || config::is_preview_package(&environment)
        .map_err(|_| WindowsCleanupError::ProfileUnavailable)?;
    if !preview {
        return Ok(config::load_profile_with_roaming(&environment, win::roaming_appdata));
    }
    environment.explicit = Some(
        config::preview_profile_path(&environment)
            .map_err(|_| WindowsCleanupError::ProfileUnavailable)?,
    );
    let profile = config::load_profile(&environment);
    if profile.read_error.as_ref().is_some_and(|error| {
        *error != config::ProfileError::NotFound
    }) {
        return Err(WindowsCleanupError::ProfileUnavailable);
    }
    Ok(profile)
}

fn clean_command(
    clean_full: bool, style: OutputStyle,
    read_profile: impl FnOnce() -> Result<config::ConfigRead, WindowsCleanupError>,
) -> Rendered {
    let result = run_windows_cleanup(|| {
        let profile = read_profile()?;
        Ok(cleanup_request(clean_full, &profile))
    });
    match result {
        Ok(report) => output::clean_output(&clean_view(&report), style),
        Err(WindowsCleanupError::ElevationRequired) => {
            output::clean_elevation_required_output(style)
        }
        Err(WindowsCleanupError::TokenUnavailable) => output::internal_failure_output(),
        Err(WindowsCleanupError::Busy) => {
            output::clean_lock_problem_output(output::CleanupLockProblem::Busy, style)
        }
        Err(WindowsCleanupError::LockUnavailable) => {
            output::clean_lock_problem_output(output::CleanupLockProblem::Unavailable, style)
        }
        Err(WindowsCleanupError::ProfileUnavailable) => output::clean_profile_unavailable_output(style),
    }
}

fn plan_command(
    clean_full: bool,
    json: bool,
    read_profile: impl FnOnce() -> Result<config::ConfigRead, WindowsCleanupError>,
) -> Rendered {
    match read_profile() {
        Ok(profile) => {
            let plan = cleanup_request(clean_full, &profile).plan();
            output::cleanup_plan_output(&plan, json)
        }
        Err(_) => output::cleanup_plan_profile_unavailable_output(json),
    }
}

fn cleanup_request(clean_full: bool, profile: &config::ConfigRead) -> plan::CleanupRequest {
    plan::CleanupRequest {
        // A zero request selects `configured_mask`, preserving the
        // ReductMask2 source and its unknown-bit reporting. Full is explicit.
        mask: if clean_full { mask::FULL } else { 0 },
        configured_mask: profile.reduct_mask2,
        source: plan::CleanupSource::Cli,
        allow_standby: profile.allow_standby_list_cleanup,
    }
}

fn clean_view(report: &plan::CleanReport) -> CleanView {
    let exit_code = if report.elevation_required {
        ExitCode::ElevationRequired
    } else if report.is_success() {
        ExitCode::Success
    } else {
        ExitCode::Failure
    };
    let regions = report
        .regions
        .iter()
        .map(|region| {
            RegionView::new(
                region.key(),
                region.attempted,
                region.succeeded,
                region.status,
                region.duration_ms,
            )
        })
        .collect();

    CleanView {
        exit_code,
        bytes_before: report.bytes_before,
        bytes_after: report.bytes_after,
        bytes_released: report.bytes_released,
        region_count: report.region_count,
        succeeded_count: report.succeeded_count,
        failed_count: report.failed_count,
        skipped_count: report.skipped_count,
        privileges_status: report.privileges_status,
        privileges_restore_status: report.privileges_restore_status,
        volume_flush: report.volume_flush,
        first_error: report.first_error,
        stats_updated: report.stats_updated,
        regions,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ConfigRead;
    use crate::plan::{CleanReport, CleanupRequest, FakeBackend, plan_cleanup};

    #[test]
    fn status_view_uses_c_fields_and_saturating_used() {
        let raw = win::MemoryStatus {
            total_phys: 100,
            avail_phys: 40,
            total_pagefile: 200,
            avail_pagefile: 150,
            memory_load: 60,
            total_virtual: 300,
            avail_virtual: 250,
            avail_extended_virtual: 240,
        };
        let view = status_view(&raw, true);
        assert_eq!(view.total_bytes, 100);
        assert_eq!(view.used_bytes, 60);
        assert_eq!(view.available_bytes, 40);
        assert_eq!(view.usage_percent, 60);
        assert!(view.elevated);
    }

    #[test]
    fn clean_view_maps_success_and_partial_failure_without_false_success() {
        let request = CleanupRequest::new(mask::DEFAULT, plan::CleanupSource::Cli);
        let ordered = plan_cleanup(&request);
        let partial = plan::execute(&ordered, &mut FakeBackend::mixed());
        let view = clean_view(&partial);
        assert_eq!(view.exit_code, ExitCode::Failure);
        assert!(!view.success());
        assert_eq!(view.regions.len(), ordered.regions.len());

        let success = plan::execute(&ordered, &mut FakeBackend::all_success());
        let view = clean_view(&success);
        assert_eq!(view.exit_code, ExitCode::Success);
        assert!(view.success());
    }

    #[test]
    fn empty_clean_report_is_not_a_success() {
        let empty = CleanReport {
            requested_mask: 0,
            effective_mask: 0,
            regions: Vec::new(),
            region_count: 0,
            succeeded_count: 0,
            failed_count: 0,
            skipped_count: 0,
            memory_before: None,
            memory_after: None,
            bytes_before: None,
            bytes_after: None,
            bytes_released: None,
            privileges_status: 0,
            privileges_restore_status: None,
            volume_flush: None,
            first_error: 0,
            elevation_required: false,
            completed: true,
            stats_updated: false,
        };
        let view = clean_view(&empty);
        assert_eq!(view.exit_code, ExitCode::Failure);
        assert!(!view.success());
    }

    #[test]
    fn dynamic_physical_memory_does_not_change_the_cli_wire_format() {
        let ordered = plan_cleanup(&CleanupRequest::new(mask::WORKING_SET, plan::CleanupSource::Cli));
        let mut report = plan::execute(&ordered, &mut FakeBackend::all_success());
        report.set_memory_bounds(Some(6 << 30), Some(7 << 30));
        let legacy = clean_view(&report);
        report.set_memory_samples(
            Some(plan::PhysicalMemory { total: 8 << 30, available: 2 << 30 }),
            Some(plan::PhysicalMemory { total: 10 << 30, available: 3 << 30 }),
        );
        assert_eq!(report.available_delta(), Some(1 << 30));
        let current = clean_view(&report);
        assert_eq!(current.bytes_released, Some(0));
        assert_eq!(current.json(), legacy.json());
        assert_eq!(current.text(), legacy.text());
        assert_eq!(current.exit_code, legacy.exit_code);
    }

    #[test]
    fn clean_view_distinguishes_missing_samples_from_measured_zero() {
        let ordered = plan_cleanup(&CleanupRequest::new(mask::DEFAULT, plan::CleanupSource::Cli));
        let mut report = plan::execute(&ordered, &mut FakeBackend::all_success());
        report.set_memory_bounds(Some(100), None);
        let view = clean_view(&report);
        assert_eq!(view.bytes_before, Some(100));
        assert_eq!(view.bytes_after, None);
        assert_eq!(view.bytes_released, None);
        assert!(view.json().contains("\"bytesBefore\":100,\"bytesAfter\":0,\"bytesReleased\":0"));
        assert!(view.json().contains("\"memoryReadings\":{\"beforeAvailable\":true,\"afterAvailable\":false}"));
        assert!(view.text().contains("Released memory measurement unavailable."));

        report.set_memory_bounds(Some(0), Some(0));
        let view = clean_view(&report);
        assert_eq!(view.bytes_released, Some(0));
        assert!(view.json().contains("\"bytesReleased\":0"));
        assert!(!view.json().contains("\"memoryReadings\""));
    }

    fn config_with_mask(reduct_mask2: u32) -> ConfigRead {
        ConfigRead {
            resolution: config::ProfileResolution {
                path: None,
                source: None,
                evidence: config::PathEvidence::Explicit,
            },
            read_error: Some(config::ProfileError::NotFound),
            section_present: false,
            reduct_mask2,
            reduct_mask2_status: config::ValueStatus::FromProfile,
            allow_standby_list_cleanup: true,
            allow_standby_list_cleanup_status: config::ValueStatus::FromProfile,
        }
    }

    #[test]
    fn clean_uses_configured_reduct_mask_not_a_hardcoded_e7() {
        let profile = config_with_mask(0x3B);
        let request = cleanup_request(false, &profile);
        let ordered = plan::plan_cleanup(&request);
        assert_eq!(ordered.effective_mask, 0x3B);
        assert_eq!(ordered.mask_source, mask::MaskSource::Configured);
        assert!(ordered.regions.iter().any(|r| r.bit() == 0x01));
        assert!(ordered.regions.iter().any(|r| r.bit() == 0x20));
        assert!(!ordered.regions.iter().any(|r| r.bit() == 0x40));
    }

    #[test]
    fn clean_full_is_explicit_ff_and_ignores_profile() {
        let profile = config_with_mask(0x3B);
        let ordered = plan::plan_cleanup(&cleanup_request(true, &profile));
        assert_eq!(ordered.effective_mask, mask::FULL);
        assert_eq!(ordered.regions.len(), 8);
    }

    #[test]
    fn zero_configured_mask_falls_back_to_the_default_like_c() {
        let profile = config_with_mask(0);
        let ordered = plan::plan_cleanup(&cleanup_request(false, &profile));
        assert_eq!(ordered.effective_mask, mask::DEFAULT);
    }

    #[test]
    fn dry_run_reports_selected_regions_without_execution_outcomes() {
        let result = plan_command(false, true, || Ok(config_with_mask(0x181)));
        assert_eq!(result.exit, ExitCode::Success);
        assert_eq!(result.stream, Some(Stream::Stdout));
        assert_eq!(
            result.text,
            concat!(
                "{\"command\":\"clean-plan\",\"dryRun\":true,\"requestedMask\":0,",
                "\"configuredMask\":385,\"effectiveMask\":129,\"unknownBits\":256,",
                "\"zeroMaskFallback\":false,\"regions\":[\"workingSet\",\"modifiedFileCache\"]}\r\n"
            )
        );

        let unavailable = plan_command(true, true, || Err(WindowsCleanupError::ProfileUnavailable));
        assert_eq!(unavailable.exit, ExitCode::Failure);
        assert!(unavailable.text.contains("\"error\":\"cleanup_profile_unavailable\""));
    }
}
