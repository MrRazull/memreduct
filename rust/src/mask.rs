//! Pure mask and region-order logic: the eight region bits, default/full
//! masks, auto-mode exclusions, filtering and the fixed cleanup order.
//! No Windows calls and no side effects; this is the home of the 256-mask
//! matrix tests.
//!
//! Contract (PLAN.md, "Маски и результат"):
//!
//! * `DEFAULT` is `0xE7`, `FULL`/`KNOWN` is `0xFF`. Only the low eight bits
//!   are region bits.
//! * The fixed execution order is
//!   `01 -> 02 -> 80 -> 10 -> 08 -> 04 -> 40 -> 20` ([`Region::ORDER`]).
//! * Resolution mirrors `_app_memoryclean` in `src/main.c`:
//!   `requested == 0` means "take the configured `ReductMask2` value";
//!   the candidate is narrowed to the known eight bits; if that leaves zero,
//!   the C default `0xE7` is substituted; finally, in auto mode without
//!   `IsAllowStandbyListCleanup`, the "freezes" bits `0x18`
//!   (`STANDBY_LIST | MODIFIED_LIST`) are cleared. The default fallback is
//!   **not** applied again after the auto filter: a mask that becomes empty
//!   there is an empty plan, not `0xE7`.
//! * Unknown bits (anything above `0xFF`) are ignored for the applied mask
//!   but are never dropped silently: [`effective_mask`] reports them in
//!   [`EffectiveMask::unknown_bits`].

/// Empty working sets (`REDUCT_WORKINGSET`).
pub const WORKING_SET: u32 = 0x01;
/// System file cache (`REDUCT_SYSTEMFILECACHE`).
pub const SYSTEM_FILE_CACHE: u32 = 0x02;
/// Standby priority-0 list (`REDUCT_STANDBYPRIORITY0LIST`).
pub const STANDBY_PRIORITY0_LIST: u32 = 0x04;
/// Standby list (`REDUCT_STANDBYLIST`).
pub const STANDBY_LIST: u32 = 0x08;
/// Modified page list (`REDUCT_MODIFIEDLIST`).
pub const MODIFIED_LIST: u32 = 0x10;
/// Combine memory lists (`REDUCT_COMBINEMEMORYLISTS`).
pub const COMBINE_MEMORY_LISTS: u32 = 0x20;
/// Registry cache (`REDUCT_REGISTRYCACHE`).
pub const REGISTRY_CACHE: u32 = 0x40;
/// Flush the modified file cache / volume buffers (`REDUCT_MODIFIEDFILECACHE`).
pub const MODIFIED_FILE_CACHE: u32 = 0x80;

/// The bits that are known region bits. This is also [`FULL`].
pub const KNOWN: u32 = 0xFF;
/// C `REDUCT_MASK_DEFAULT`: working set, system file cache, standby
/// priority-0 list, registry cache, combine memory lists, modified file cache.
pub const DEFAULT: u32 = 0xE7;
/// C `REDUCT_MASK_ALL`: all eight regions.
pub const FULL: u32 = 0xFF;
/// C `REDUCT_MASK_FREEZES` (`0x18`): removed in auto mode unless standby-list
/// cleanup is explicitly allowed. It is *not* an error to have these bits.
pub const FREEZES: u32 = STANDBY_LIST | MODIFIED_LIST;
/// Alias that names the auto-mode exclusion rule explicitly.
pub const AUTO_EXCLUDED: u32 = FREEZES;

/// The NT information class a region is cleaned through. Strings deliberately
/// mirror the C identifiers so a reviewer can compare against `src/main.c`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum InfoClass {
    SystemMemoryListInformation,
    SystemFileCacheInformationEx,
    /// `_app_flushvolumecache`: `FindFirstVolumeW`, `CreateFileW`,
    /// `NtFlushBuffersFile` (not `NtSetSystemInformation`).
    FlushVolumeCache,
    SystemRegistryReconciliationInformation,
    SystemCombinePhysicalMemoryInformation,
}

/// Commands passed through `NtSetSystemInformation(SystemMemoryListInformation)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MemoryListCommand {
    MemoryEmptyWorkingSets,
    MemoryFlushModifiedList,
    MemoryPurgeStandbyList,
    MemoryPurgeLowPriorityStandbyList,
}

/// Earliest Windows version C gates a region on. All eight bits are usable on
/// the Windows 10+ baseline; the gates document the C conditions for older OS.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WindowsMinimum {
    Vista,
    Windows81,
    Windows10,
}

/// The eight cleanup regions, declared in the C execution order. `Ord` and
/// `as usize` therefore both mean "position in [`Region::ORDER`]".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Region {
    WorkingSet,
    SystemFileCache,
    ModifiedFileCache,
    ModifiedPageList,
    StandbyList,
    StandbyPriority0List,
    RegistryCache,
    CombineMemoryLists,
}

impl Region {
    /// Fixed cleanup order from `_app_memoryclean` / PLAN.md:
    /// `01 -> 02 -> 80 -> 10 -> 08 -> 04 -> 40 -> 20`.
    pub const ORDER: [Region; 8] = [
        Region::WorkingSet,
        Region::SystemFileCache,
        Region::ModifiedFileCache,
        Region::ModifiedPageList,
        Region::StandbyList,
        Region::StandbyPriority0List,
        Region::RegistryCache,
        Region::CombineMemoryLists,
    ];

    /// Position in [`Region::ORDER`] (also the discriminant).
    pub const fn index(self) -> usize {
        self as usize
    }

    /// The C `REDUCT_*` bit.
    pub const fn bit(self) -> u32 {
        match self {
            Region::WorkingSet => WORKING_SET,
            Region::SystemFileCache => SYSTEM_FILE_CACHE,
            Region::ModifiedFileCache => MODIFIED_FILE_CACHE,
            Region::ModifiedPageList => MODIFIED_LIST,
            Region::StandbyList => STANDBY_LIST,
            Region::StandbyPriority0List => STANDBY_PRIORITY0_LIST,
            Region::RegistryCache => REGISTRY_CACHE,
            Region::CombineMemoryLists => COMBINE_MEMORY_LISTS,
        }
    }

    /// JSON key from `_app_getregionkey` (`src/main.c`).
    pub const fn key(self) -> &'static str {
        match self {
            Region::WorkingSet => "workingSet",
            Region::SystemFileCache => "systemFileCache",
            Region::ModifiedFileCache => "modifiedFileCache",
            Region::ModifiedPageList => "modifiedPageList",
            Region::StandbyList => "standbyList",
            Region::StandbyPriority0List => "standbyPriority0List",
            Region::RegistryCache => "registryCache",
            Region::CombineMemoryLists => "combineMemoryLists",
        }
    }

    /// English display name from `src/resource.rc` (`IDS_MEMREGION_*`).
    pub const fn name(self) -> &'static str {
        match self {
            Region::WorkingSet => "Working set",
            Region::SystemFileCache => "System file cache",
            Region::ModifiedFileCache => "Modified file cache",
            Region::ModifiedPageList => "Modified page list",
            Region::StandbyList => "Standby list",
            Region::StandbyPriority0List => "Standby list (without priority)",
            Region::RegistryCache => "Registry cache",
            Region::CombineMemoryLists => "Combine memory lists",
        }
    }

    /// The NT information class / native operation used by C for this bit.
    pub const fn info_class(self) -> InfoClass {
        match self {
            Region::WorkingSet
            | Region::ModifiedPageList
            | Region::StandbyList
            | Region::StandbyPriority0List => InfoClass::SystemMemoryListInformation,
            Region::SystemFileCache => InfoClass::SystemFileCacheInformationEx,
            Region::ModifiedFileCache => InfoClass::FlushVolumeCache,
            Region::RegistryCache => InfoClass::SystemRegistryReconciliationInformation,
            Region::CombineMemoryLists => InfoClass::SystemCombinePhysicalMemoryInformation,
        }
    }

    /// The `SYSTEM_MEMORY_LIST_COMMAND` for the four list regions, `None` for
    /// the regions that use other native calls.
    pub const fn memory_list_command(self) -> Option<MemoryListCommand> {
        match self {
            Region::WorkingSet => Some(MemoryListCommand::MemoryEmptyWorkingSets),
            Region::ModifiedPageList => Some(MemoryListCommand::MemoryFlushModifiedList),
            Region::StandbyList => Some(MemoryListCommand::MemoryPurgeStandbyList),
            Region::StandbyPriority0List => Some(MemoryListCommand::MemoryPurgeLowPriorityStandbyList),
            _ => None,
        }
    }

    /// Human-readable parameter description matching the C call site:
    /// command/argument, `SYSTEM_FILECACHE_INFORMATION` values or the volume
    /// flush flow. This is metadata for docs and dry-run output; the actual
    /// call belongs to `win`.
    pub const fn parameter(self) -> &'static str {
        match self {
            Region::WorkingSet => "MemoryEmptyWorkingSets",
            Region::SystemFileCache => {
                "SYSTEM_FILECACHE_INFORMATION{MinimumWorkingSet=MAXSIZE_T,MaximumWorkingSet=MAXSIZE_T}"
            }
            Region::ModifiedFileCache => {
                "volumes: FindFirstVolumeW; CreateFileW(FILE_WRITE_DATA|SYNCHRONIZE); NtFlushBuffersFile"
            }
            Region::ModifiedPageList => "MemoryFlushModifiedList",
            Region::StandbyList => "MemoryPurgeStandbyList",
            Region::StandbyPriority0List => "MemoryPurgeLowPriorityStandbyList",
            Region::RegistryCache => "NULL (size 0)",
            Region::CombineMemoryLists => "MEMORY_COMBINE_INFORMATION_EX (zeroed)",
        }
    }

    /// Earliest OS required by the C condition for this bit.
    pub const fn minimum_windows(self) -> WindowsMinimum {
        match self {
            Region::RegistryCache => WindowsMinimum::Windows81,
            Region::CombineMemoryLists => WindowsMinimum::Windows10,
            _ => WindowsMinimum::Vista,
        }
    }
}

/// Which input the mask resolution started from before narrowing/defaulting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MaskSource {
    /// `requested != 0`: the caller's mask was used.
    Requested,
    /// `requested == 0`: the configured `ReductMask2` value was used.
    Configured,
}

/// Result of resolving a requested/configured mask into the mask that is
/// actually applied. Invariants: `mask & !KNOWN == 0`; `unknown_bits` are the
/// bits above `0xFF` of the input that was used (requested if non-zero, else
/// configured); `defaulted` is true only for C's post-narrowing zero fallback;
/// `auto_filtered` is true only if at least one freeze bit was removed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct EffectiveMask {
    /// The applied mask, always within [`KNOWN`].
    pub mask: u32,
    /// Whether the requested mask or the configured value was the input.
    pub source: MaskSource,
    /// Bits above `0xFF` in the selected input; ignored for `mask`, reported here.
    pub unknown_bits: u32,
    /// True when narrowing to eight bits left zero and C substituted [`DEFAULT`].
    /// Never true because of the auto filter.
    pub defaulted: bool,
    /// True when auto mode removed at least one bit of [`FREEZES`] (`0x18`).
    pub auto_filtered: bool,
}

impl EffectiveMask {
    /// Regions of the applied mask in the fixed cleanup order.
    pub fn regions(&self) -> Vec<Region> {
        selected_regions(self.mask)
    }

    /// True when the applied mask has no region bits (empty plan).
    pub const fn is_empty(&self) -> bool {
        self.mask == 0
    }
}

/// Restrict a raw mask to the eight known region bits (C `mask &= REDUCT_MASK_ALL`).
/// Unknown bits are dropped here; use [`effective_mask`] when they must be reported.
pub const fn selected_mask(mask: u32) -> u32 {
    mask & KNOWN
}

/// Known regions of `mask` in the fixed cleanup order. Unknown bits are
/// ignored here (callers that need them reported use [`effective_mask`]).
pub fn selected_regions(mask: u32) -> Vec<Region> {
    Region::ORDER
        .into_iter()
        .filter(|region| mask & region.bit() != 0)
        .collect()
}

/// Combine region bits into a mask (order-independent; unknown bits cannot be produced).
pub fn mask_of(regions: &[Region]) -> u32 {
    regions.iter().fold(0, |mask, region| mask | region.bit())
}

/// Resolve the mask exactly like `_app_memoryclean` does in C, with the
/// decisions from PLAN.md fixed explicitly:
///
/// 1. `requested == 0` selects `configured` (`ReductMask2`); the caller passes
///    that value explicitly — this module never reads the config.
/// 2. Narrow the selected value to the eight known bits and report the rest
///    in [`EffectiveMask::unknown_bits`].
/// 3. If narrow result is zero, substitute [`DEFAULT`] (C's `ReductMask2`
///    default is also the C default for a zero config value).
/// 4. If `auto_mode && !allow_standby`, clear [`FREEZES`] (`0x18`). No second
///    zero fallback: an empty mask here stays empty and yields an empty plan.
///
/// `auto_mode` is `source == CleanupSource::Auto`; `allow_standby` is
/// `IsAllowStandbyListCleanup`. Neither flag affects non-auto sources.
pub fn effective_mask(
    requested: u32,
    configured: u32,
    auto_mode: bool,
    allow_standby: bool,
) -> EffectiveMask {
    let (candidate, source) = if requested == 0 {
        (configured, MaskSource::Configured)
    } else {
        (requested, MaskSource::Requested)
    };

    let unknown_bits = candidate & !KNOWN;
    let mut mask = selected_mask(candidate);
    let mut defaulted = false;

    if mask == 0 {
        mask = DEFAULT;
        defaulted = true;
    }

    let mut auto_filtered = false;
    if auto_mode && !allow_standby && mask & FREEZES != 0 {
        mask &= !FREEZES;
        auto_filtered = true;
    }

    EffectiveMask {
        mask,
        source,
        unknown_bits,
        defaulted,
        auto_filtered,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constants_match_c_and_cover_exactly_eight_bits() {
        assert_eq!(DEFAULT, 0xE7);
        assert_eq!(FULL, 0xFF);
        assert_eq!(KNOWN, 0xFF);
        assert_eq!(FREEZES, 0x18);
        assert_eq!(AUTO_EXCLUDED, 0x18);
        assert_eq!(
            WORKING_SET
                | SYSTEM_FILE_CACHE
                | STANDBY_PRIORITY0_LIST
                | STANDBY_LIST
                | MODIFIED_LIST
                | COMBINE_MEMORY_LISTS
                | REGISTRY_CACHE
                | MODIFIED_FILE_CACHE,
            FULL
        );
        assert_eq!(DEFAULT, 0x01 | 0x02 | 0x04 | 0x20 | 0x40 | 0x80);
        assert_eq!(DEFAULT & FREEZES, 0);
    }

    #[test]
    fn order_is_01_02_80_10_08_04_40_20() {
        let bits: Vec<u32> = Region::ORDER.iter().map(|region| region.bit()).collect();
        assert_eq!(bits, vec![0x01, 0x02, 0x80, 0x10, 0x08, 0x04, 0x40, 0x20]);
        assert_eq!(mask_of(&Region::ORDER), FULL);
        for (index, region) in Region::ORDER.iter().enumerate() {
            assert_eq!(region.index(), index);
            assert_eq!(selected_regions(region.bit()), vec![*region]);
        }
    }

    #[test]
    fn region_metadata_matches_c() {
        let expected = [
            (
                Region::WorkingSet,
                0x01,
                "workingSet",
                "Working set",
                InfoClass::SystemMemoryListInformation,
                Some(MemoryListCommand::MemoryEmptyWorkingSets),
                "MemoryEmptyWorkingSets",
                WindowsMinimum::Vista,
            ),
            (
                Region::SystemFileCache,
                0x02,
                "systemFileCache",
                "System file cache",
                InfoClass::SystemFileCacheInformationEx,
                None,
                "SYSTEM_FILECACHE_INFORMATION{MinimumWorkingSet=MAXSIZE_T,MaximumWorkingSet=MAXSIZE_T}",
                WindowsMinimum::Vista,
            ),
            (
                Region::ModifiedFileCache,
                0x80,
                "modifiedFileCache",
                "Modified file cache",
                InfoClass::FlushVolumeCache,
                None,
                "volumes: FindFirstVolumeW; CreateFileW(FILE_WRITE_DATA|SYNCHRONIZE); NtFlushBuffersFile",
                WindowsMinimum::Vista,
            ),
            (
                Region::ModifiedPageList,
                0x10,
                "modifiedPageList",
                "Modified page list",
                InfoClass::SystemMemoryListInformation,
                Some(MemoryListCommand::MemoryFlushModifiedList),
                "MemoryFlushModifiedList",
                WindowsMinimum::Vista,
            ),
            (
                Region::StandbyList,
                0x08,
                "standbyList",
                "Standby list",
                InfoClass::SystemMemoryListInformation,
                Some(MemoryListCommand::MemoryPurgeStandbyList),
                "MemoryPurgeStandbyList",
                WindowsMinimum::Vista,
            ),
            (
                Region::StandbyPriority0List,
                0x04,
                "standbyPriority0List",
                "Standby list (without priority)",
                InfoClass::SystemMemoryListInformation,
                Some(MemoryListCommand::MemoryPurgeLowPriorityStandbyList),
                "MemoryPurgeLowPriorityStandbyList",
                WindowsMinimum::Vista,
            ),
            (
                Region::RegistryCache,
                0x40,
                "registryCache",
                "Registry cache",
                InfoClass::SystemRegistryReconciliationInformation,
                None,
                "NULL (size 0)",
                WindowsMinimum::Windows81,
            ),
            (
                Region::CombineMemoryLists,
                0x20,
                "combineMemoryLists",
                "Combine memory lists",
                InfoClass::SystemCombinePhysicalMemoryInformation,
                None,
                "MEMORY_COMBINE_INFORMATION_EX (zeroed)",
                WindowsMinimum::Windows10,
            ),
        ];

        assert_eq!(expected.len(), 8);
        let mut seen_keys = Vec::new();
        for (region, bit, key, name, class, command, parameter, minimum) in expected {
            assert_eq!(region.bit(), bit);
            assert_eq!(region.key(), key);
            assert_eq!(region.name(), name);
            assert_eq!(region.info_class(), class);
            assert_eq!(region.memory_list_command(), command);
            assert_eq!(region.parameter(), parameter);
            assert_eq!(region.minimum_windows(), minimum);
            seen_keys.push(key);
        }
        seen_keys.sort_unstable();
        seen_keys.dedup();
        assert_eq!(seen_keys.len(), 8);
    }

    #[test]
    fn all_256_masks_select_their_bits_in_order() {
        for mask in 0u32..=255 {
            assert_eq!(selected_mask(mask), mask);
            let regions = selected_regions(mask);
            assert_eq!(regions.len() as u32, mask.count_ones());
            for region in &regions {
                assert_ne!(mask & region.bit(), 0);
            }
            let bits: Vec<u32> = regions.iter().map(|region| region.bit()).collect();
            let expected_bits: Vec<u32> = Region::ORDER
                .iter()
                .map(|region| region.bit())
                .filter(|bit| mask & bit != 0)
                .collect();
            assert_eq!(bits, expected_bits);
            assert_eq!(mask_of(&regions), mask);
        }
        assert!(selected_regions(0).is_empty());
    }

    #[test]
    fn all_256_requested_masks_are_effective_without_loss() {
        for mask in 1u32..=255 {
            let effective = effective_mask(mask, DEFAULT, false, false);
            assert_eq!(effective.mask, mask, "requested mask {mask:#04x}");
            assert_eq!(effective.source, MaskSource::Requested);
            assert_eq!(effective.unknown_bits, 0);
            assert!(!effective.defaulted);
            assert!(!effective.auto_filtered);
            assert_eq!(effective.regions(), selected_regions(mask));
            assert_eq!(effective.is_empty(), mask == 0);
        }
    }

    #[test]
    fn all_256_masks_auto_mode_removes_only_freezes() {
        for mask in 0u32..=255 {
            let candidate = if mask == 0 { DEFAULT } else { mask };
            let expected = candidate & !FREEZES;

            let auto_default_denied = effective_mask(mask, DEFAULT, true, false);
            assert_eq!(auto_default_denied.mask, expected, "mask {mask:#04x}");
            assert_eq!(auto_default_denied.auto_filtered, candidate & FREEZES != 0);
            assert!(auto_default_denied.mask & FREEZES == 0);
            for region in auto_default_denied.regions() {
                assert_ne!(region.bit() & FREEZES, region.bit(), "freeze leaked");
            }

            let auto_allowed = effective_mask(mask, DEFAULT, true, true);
            assert_eq!(auto_allowed.mask, candidate);
            assert!(!auto_allowed.auto_filtered);

            let not_auto = effective_mask(mask, DEFAULT, false, false);
            assert_eq!(not_auto.mask, candidate);
            assert!(!not_auto.auto_filtered);
        }
    }

    #[test]
    fn zero_request_uses_configured_mask_and_defaults_only_when_empty() {
        let configured = effective_mask(0, 0x2A, false, false);
        assert_eq!(configured.mask, 0x2A);
        assert_eq!(configured.source, MaskSource::Configured);
        assert!(!configured.defaulted);
        assert_eq!(configured.regions(), selected_regions(0x2A));

        let defaulted = effective_mask(0, 0, false, false);
        assert_eq!(defaulted.mask, DEFAULT);
        assert_eq!(defaulted.source, MaskSource::Configured);
        assert!(defaulted.defaulted);

        let default_configured = effective_mask(0, DEFAULT, false, false);
        assert_eq!(default_configured.mask, DEFAULT);
        assert_eq!(default_configured.source, MaskSource::Configured);
        assert!(!default_configured.defaulted);
    }

    #[test]
    fn unknown_bits_are_reported_not_silently_dropped() {
        let from_request = effective_mask(0x1E7, DEFAULT, false, false);
        assert_eq!(from_request.mask, DEFAULT);
        assert_eq!(from_request.unknown_bits, 0x100);
        assert_eq!(from_request.source, MaskSource::Requested);
        assert!(!from_request.defaulted);

        // Requested has direction bits only: narrowing leaves zero and C's
        // default fallback applies, but the ignored bits are still reported.
        let defaulted = effective_mask(0x100, DEFAULT, false, false);
        assert_eq!(defaulted.mask, DEFAULT);
        assert_eq!(defaulted.unknown_bits, 0x100);
        assert_eq!(defaulted.source, MaskSource::Requested);
        assert!(defaulted.defaulted);

        // The configured value is the selected input when requested == 0.
        let from_config = effective_mask(0, 0x1E7, false, false);
        assert_eq!(from_config.mask, DEFAULT);
        assert_eq!(from_config.unknown_bits, 0x100);
        assert_eq!(from_config.source, MaskSource::Configured);
        assert!(!from_config.defaulted);

        // Unknown bits next to a full low byte do not add regions.
        let full = effective_mask(0x1FF, DEFAULT, false, false);
        assert_eq!(full.mask, FULL);
        assert_eq!(full.unknown_bits, 0x100);
        assert_eq!(full.regions().len(), 8);

        // A non-selected input is not inspected.
        let ignored_config = effective_mask(0x01, 0xF00, false, false);
        assert_eq!(ignored_config.mask, 0x01);
        assert_eq!(ignored_config.unknown_bits, 0);
    }

    #[test]
    fn auto_filter_can_empty_the_mask_without_falling_back_to_default() {
        let emptied = effective_mask(0x18, DEFAULT, true, false);
        assert_eq!(emptied.mask, 0);
        assert!(emptied.auto_filtered);
        assert!(!emptied.defaulted);
        assert!(emptied.is_empty());
        assert!(emptied.regions().is_empty());

        // Same through the configured path (requested == 0).
        let configured = effective_mask(0, 0x18, true, false);
        assert_eq!(configured.mask, 0);
        assert_eq!(configured.source, MaskSource::Configured);
        assert!(configured.auto_filtered);
        assert!(!configured.defaulted);
        assert!(configured.regions().is_empty());

        // Only one freeze bit also empties when no other region is requested.
        assert_eq!(effective_mask(0x08, DEFAULT, true, false).mask, 0);
        assert_eq!(effective_mask(0x10, DEFAULT, true, false).mask, 0);

        // Explicit permission keeps them; non-auto never filters them.
        assert_eq!(effective_mask(0x18, DEFAULT, true, true).mask, 0x18);
        assert_eq!(effective_mask(0x18, DEFAULT, false, false).mask, 0x18);
        assert_eq!(effective_mask(0x18, DEFAULT, true, false).mask, 0);
    }

    #[test]
    fn partial_auto_filter_only_clears_the_freeze_bits() {
        let effective = effective_mask(0xFF, DEFAULT, true, false);
        assert_eq!(effective.mask, 0xE7);
        assert!(effective.auto_filtered);
        assert!(!effective.defaulted);
        assert_eq!(effective.unknown_bits, 0);

        let bits: Vec<u32> = effective.regions().iter().map(|region| region.bit()).collect();
        assert_eq!(bits, vec![0x01, 0x02, 0x80, 0x04, 0x40, 0x20]);
    }

    #[test]
    fn default_region_set_is_working_set_system_cache_priority0_registry_combine_modified_file_cache() {
        let keys: Vec<&str> = selected_regions(DEFAULT).iter().map(|region| region.key()).collect();
        assert_eq!(
            keys,
            vec![
                "workingSet",
                "systemFileCache",
                "modifiedFileCache",
                "standbyPriority0List",
                "registryCache",
                "combineMemoryLists",
            ]
        );
    }
}
