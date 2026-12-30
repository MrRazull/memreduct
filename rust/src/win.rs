//! The only Windows FFI boundary: Win32/Nt API declarations, `#[repr(C)]`
//! layouts, `unsafe` blocks and safe typed wrappers for memory snapshots
//! (C-equivalent light physical-memory reader, heavy pagefile/system-cache
//! readers and their combined heavy snapshot),
//! privileges, `NtSetSystemInformation`, the volume cache reset (0x80) and
//! the standard-handle adapter that lets the GUI-subsystem CLI write to a
//! parent console or redirected streams. No formatting/business logic and no
//! panic may cross FFI.
//!
//! Declarations are local `extern "system"` items on purpose: the G1 slice
//! needs a small, auditable set of APIs, and `NtSetSystemInformation` is not
//! present in `windows-sys` anyway. This keeps `Cargo.lock` dependency-free.
//! Every constant/layout below is copied from `..\routine\src\ntapi.h` or the
//! Windows SDK; the `x64` layouts are compile-time asserted and unit-tested.
//! ARM64 uses the same 64-bit layouts (pointers and `ULONG_PTR` are 8 bytes),
//! but has not been built or executed here.
//!
//! Nothing in this module calls a mutating API by itself. The public
//! `purge_*`, `flush_*`, `combine_*` and privilege functions are prepared for
//! the explicit cleanup execution path only. Unit tests never call them.

#![cfg(windows)]

use std::ffi::{CStr, OsString, c_char, c_void};
use std::fmt;
use std::io::{self, Write as IoWrite};
use std::mem::{offset_of, size_of};
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};

use crate::status::{CommitMetrics, MemoryMetrics, Reading};

/// Win32 `HANDLE` (opaque pointer; `INVALID_HANDLE_VALUE` is `-1`).
pub type Handle = *mut c_void;
/// Win32 `NTSTATUS` (32-bit signed).
pub type NtStatus = i32;
pub(crate) type ProcAddress = unsafe extern "system" fn() -> isize;

pub const STATUS_SUCCESS: NtStatus = 0;
/// C `STATUS_NOT_ALL_ASSIGNED`; it is `NT_SUCCESS` (positive code).
pub const STATUS_NOT_ALL_ASSIGNED: NtStatus = 0x0000_0107;
pub const STATUS_INVALID_HANDLE: NtStatus = 0xC000_0008u32 as i32;
pub const STATUS_UNSUCCESSFUL: NtStatus = 0xC000_0001u32 as i32;
/// `STATUS_INFO_LENGTH_MISMATCH`, used by `SystemPageFileInformation` to ask
/// for a larger variable-length buffer.
pub const STATUS_INFO_LENGTH_MISMATCH: NtStatus = 0xC000_0004u32 as i32;

/// C `NT_SUCCESS(Status)`: `((NTSTATUS)(Status) >= 0)`.
#[inline]
pub const fn nt_success(status: NtStatus) -> bool {
    status >= 0
}

/// C `NTSTATUS_FROM_WIN32(x)` as used by `_app_flushvolumecache`.
/// Positive Win32 errors become `0xC007xxxx` (facility `FACILITY_NTWIN32`).
#[inline]
pub fn ntstatus_from_win32(error: u32) -> NtStatus {
    let signed = error as i32;
    if signed <= 0 {
        signed
    } else {
        ((error & 0xFFFF) | (7 << 16) | 0xC000_0000) as i32
    }
}

/// A Win32 error code returned by `GetLastError` at the point of failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Win32Error(pub u32);

impl Win32Error {
    #[inline]
    pub const fn code(self) -> u32 {
        self.0
    }
}

impl fmt::Display for Win32Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Win32 error {} (0x{:08X})", self.0, self.0)
    }
}

impl std::error::Error for Win32Error {}

impl From<Win32Error> for u32 {
    fn from(error: Win32Error) -> u32 {
        error.0
    }
}

// ---------------------------------------------------------------------------
// Raw ABI layouts. Field names use snake_case; the C name is in each comment.
// ---------------------------------------------------------------------------

/// `MEMORYSTATUSEX` from the Windows SDK (64 bytes on x64/ARM64).
///
/// `total_pagefile` / `avail_pagefile` are `ullTotalPageFile` /
/// `ullAvailPageFile`: Windows' **commit limit / available commit**, not the
/// size of the page files on disk. Kept under the C names for parity with the
/// `--status` contract and documented in `MemoryStatus` as commit values.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MemoryStatusEx {
    pub length: u32,                    // DWORD dwLength
    pub memory_load: u32,               // DWORD dwMemoryLoad
    pub total_phys: u64,                // DWORDLONG ullTotalPhys
    pub avail_phys: u64,                // DWORDLONG ullAvailPhys
    pub total_pagefile: u64,            // DWORDLONG ullTotalPageFile (commit limit)
    pub avail_pagefile: u64,            // DWORDLONG ullAvailPageFile (available commit)
    pub total_virtual: u64,             // DWORDLONG ullTotalVirtual
    pub avail_virtual: u64,             // DWORDLONG ullAvailVirtual
    pub avail_extended_virtual: u64,    // DWORDLONG ullAvailExtendedVirtual
}

/// Windows SDK psapi.h PERFORMANCE_INFORMATION, returned by
/// GetPerformanceInfo. SIZE_T fields count pages except for PageSize itself.
/// This is distinct from the NT class 2 SYSTEM_PERFORMANCE_INFORMATION.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct PerformanceInformation {
    cb: u32,
    commit_total: usize,
    commit_limit: usize,
    commit_peak: usize,
    physical_total: usize,
    physical_available: usize,
    system_cache: usize,
    kernel_total: usize,
    kernel_paged: usize,
    kernel_nonpaged: usize,
    page_size: usize,
    handle_count: u32,
    process_count: u32,
    thread_count: u32,
}

/// `TOKEN_ELEVATION` (4 bytes).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TokenElevation {
    pub token_is_elevated: u32, // DWORD TokenIsElevated
}

/// `LUID` (8 bytes).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Luid {
    pub low_part: u32,  // DWORD LowPart
    pub high_part: i32, // LONG HighPart
}

/// `LUID_AND_ATTRIBUTES` (12 bytes).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LuidAndAttributes {
    pub luid: Luid,       // LUID Luid
    pub attributes: u32,  // DWORD Attributes
}

/// C `TOKEN_PRIVILEGES` with its declared `Privileges[1]` (16 bytes on x64).
/// Used for layout documentation/assertions only; see `TokenPrivilegesBuffer`.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct TokenPrivileges {
    pub privilege_count: u32,            // DWORD PrivilegeCount
    pub privileges: [LuidAndAttributes; 1], // LUID_AND_ATTRIBUTES Privileges[ANYSIZE_ARRAY]
}

/// A two-entry `TOKEN_PRIVILEGES` buffer for `NtAdjustPrivilegesToken`
/// (C allocates `FIELD_OFFSET(TOKEN_PRIVILEGES, Privileges) + count * 12`).
/// Only the first `privilege_count` entries are meaningful.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct TokenPrivilegesBuffer {
    pub privilege_count: u32,
    pub privileges: [LuidAndAttributes; 2],
}

/// `SYSTEM_FILECACHE_INFORMATION` from `ntapi.h` (64 bytes on x64/ARM64).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemFileCacheInformation {
    pub current_size: usize,                              // ULONG_PTR CurrentSize
    pub peak_size: usize,                                 // ULONG_PTR PeakSize
    pub page_fault_count: u32,                            // ULONG PageFaultCount
    pub minimum_working_set: usize,                       // ULONG_PTR MinimumWorkingSet
    pub maximum_working_set: usize,                       // ULONG_PTR MaximumWorkingSet
    pub current_size_including_transition_in_pages: usize, // ULONG_PTR ...
    pub peak_size_including_transition_in_pages: usize,    // ULONG_PTR ...
    pub transition_repurpose_count: u32,                  // ULONG TransitionRePurposeCount
    pub flags: u32,                                       // ULONG Flags
}

/// `UNICODE_STRING` from `ntapi.h` / the Windows SDK (16 bytes on x64/ARM64).
///
/// Used only inside [`SystemPageFileInformation`]; the pointer is produced by
/// the kernel inside the query buffer and is never dereferenced by this module.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct UnicodeString {
    pub length: u16,         // USHORT Length
    pub maximum_length: u16, // USHORT MaximumLength
    pub buffer: *mut u16,    // PWSTR Buffer
}

/// `SYSTEM_PAGEFILE_INFORMATION` from `ntapi.h` (32 bytes on x64/ARM64).
///
/// Entries are a linked list inside one `NtQuerySystemInformation` buffer:
/// `next_entry_offset` is relative to the start of the current entry and zero
/// ends the list. Only the three page-count fields are consumed; the name is
/// kept for the exact C layout.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemPageFileInformation {
    pub next_entry_offset: u32, // ULONG NextEntryOffset
    pub total_size: u32,        // ULONG TotalSize (pages)
    pub total_in_use: u32,      // ULONG TotalInUse (pages)
    pub peak_usage: u32,        // ULONG PeakUsage (pages)
    pub page_file_name: UnicodeString, // UNICODE_STRING PageFileName
}

/// `SYSTEM_BASIC_INFORMATION` from `ntapi.h` (64 bytes on x64/ARM64).
///
/// Read-only input for [`light_memory_snapshot`]: only `page_size` and
/// `number_of_physical_pages` are consumed. The remaining fields are kept so
/// that the buffer length and layout match the C declaration exactly.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemBasicInformation {
    pub reserved: u32,                      // ULONG Reserved
    pub timer_resolution: u32,              // ULONG TimerResolution
    pub page_size: u32,                     // ULONG PageSize
    pub number_of_physical_pages: u32,      // ULONG NumberOfPhysicalPages
    pub lowest_physical_page_number: u32,   // ULONG LowestPhysicalPageNumber
    pub highest_physical_page_number: u32,  // ULONG HighestPhysicalPageNumber
    pub allocation_granularity: u32,        // ULONG AllocationGranularity
    pub minimum_user_mode_address: usize,   // ULONG_PTR MinimumUserModeAddress
    pub maximum_user_mode_address: usize,   // ULONG_PTR MaximumUserModeAddress
    pub active_processors_affinity_mask: usize, // KAFFINITY ActiveProcessorsAffinityMask
    pub number_of_processors: i8,           // CCHAR NumberOfProcessors
}

/// `SYSTEM_PERFORMANCE_INFORMATION` from `ntapi.h` (376 bytes on x64/ARM64,
/// including the fields added in Windows 11 24H2).
///
/// Read-only input for [`light_memory_snapshot`]: only `available_pages` is
/// consumed (at offset 44). The full layout is declared because the kernel
/// receives `sizeof(SYSTEM_PERFORMANCE_INFORMATION)` as the buffer length,
/// exactly as `_r_sys_getmemoryinfo` does in C.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemPerformanceInformation {
    pub idle_process_time: i64,                     // LARGE_INTEGER IdleProcessTime
    pub io_read_transfer_count: i64,                // LARGE_INTEGER IoReadTransferCount
    pub io_write_transfer_count: i64,               // LARGE_INTEGER IoWriteTransferCount
    pub io_other_transfer_count: i64,               // LARGE_INTEGER IoOtherTransferCount
    pub io_read_operation_count: u32,               // ULONG IoReadOperationCount
    pub io_write_operation_count: u32,              // ULONG IoWriteOperationCount
    pub io_other_operation_count: u32,              // ULONG IoOtherOperationCount
    pub available_pages: u32,                       // ULONG AvailablePages
    pub committed_pages: u32,                       // ULONG CommittedPages
    pub commit_limit: u32,                          // ULONG CommitLimit
    pub peak_commitment: u32,                       // ULONG PeakCommitment
    pub page_fault_count: u32,                      // ULONG PageFaultCount
    pub copy_on_write_count: u32,                   // ULONG CopyOnWriteCount
    pub transition_count: u32,                      // ULONG TransitionCount
    pub cache_transition_count: u32,                // ULONG CacheTransitionCount
    pub demand_zero_count: u32,                     // ULONG DemandZeroCount
    pub page_read_count: u32,                       // ULONG PageReadCount
    pub page_read_io_count: u32,                    // ULONG PageReadIoCount
    pub cache_read_count: u32,                      // ULONG CacheReadCount
    pub cache_io_count: u32,                        // ULONG CacheIoCount
    pub dirty_pages_write_count: u32,               // ULONG DirtyPagesWriteCount
    pub dirty_write_io_count: u32,                  // ULONG DirtyWriteIoCount
    pub mapped_pages_write_count: u32,              // ULONG MappedPagesWriteCount
    pub mapped_write_io_count: u32,                 // ULONG MappedWriteIoCount
    pub paged_pool_pages: u32,                      // ULONG PagedPoolPages
    pub non_paged_pool_pages: u32,                  // ULONG NonPagedPoolPages
    pub paged_pool_allocs: u32,                     // ULONG PagedPoolAllocs
    pub paged_pool_frees: u32,                      // ULONG PagedPoolFrees
    pub non_paged_pool_allocs: u32,                 // ULONG NonPagedPoolAllocs
    pub non_paged_pool_frees: u32,                  // ULONG NonPagedPoolFrees
    pub free_system_ptes: u32,                      // ULONG FreeSystemPtes
    pub resident_system_code_page: u32,             // ULONG ResidentSystemCodePage
    pub total_system_driver_pages: u32,             // ULONG TotalSystemDriverPages
    pub total_system_code_pages: u32,               // ULONG TotalSystemCodePages
    pub non_paged_pool_lookaside_hits: u32,         // ULONG NonPagedPoolLookasideHits
    pub paged_pool_lookaside_hits: u32,             // ULONG PagedPoolLookasideHits
    pub available_paged_pool_pages: u32,            // ULONG AvailablePagedPoolPages
    pub resident_system_cache_page: u32,            // ULONG ResidentSystemCachePage
    pub resident_paged_pool_page: u32,              // ULONG ResidentPagedPoolPage
    pub resident_system_driver_page: u32,           // ULONG ResidentSystemDriverPage
    pub cc_fast_read_no_wait: u32,                  // ULONG CcFastReadNoWait
    pub cc_fast_read_wait: u32,                     // ULONG CcFastReadWait
    pub cc_fast_read_resource_miss: u32,            // ULONG CcFastReadResourceMiss
    pub cc_fast_read_not_possible: u32,             // ULONG CcFastReadNotPossible
    pub cc_fast_mdl_read_no_wait: u32,              // ULONG CcFastMdlReadNoWait
    pub cc_fast_mdl_read_wait: u32,                 // ULONG CcFastMdlReadWait
    pub cc_fast_mdl_read_resource_miss: u32,        // ULONG CcFastMdlReadResourceMiss
    pub cc_fast_mdl_read_not_possible: u32,         // ULONG CcFastMdlReadNotPossible
    pub cc_map_data_no_wait: u32,                   // ULONG CcMapDataNoWait
    pub cc_map_data_wait: u32,                      // ULONG CcMapDataWait
    pub cc_map_data_no_wait_miss: u32,              // ULONG CcMapDataNoWaitMiss
    pub cc_map_data_wait_miss: u32,                 // ULONG CcMapDataWaitMiss
    pub cc_pin_mapped_data_count: u32,              // ULONG CcPinMappedDataCount
    pub cc_pin_read_no_wait: u32,                   // ULONG CcPinReadNoWait
    pub cc_pin_read_wait: u32,                      // ULONG CcPinReadWait
    pub cc_pin_read_no_wait_miss: u32,              // ULONG CcPinReadNoWaitMiss
    pub cc_pin_read_wait_miss: u32,                 // ULONG CcPinReadWaitMiss
    pub cc_copy_read_no_wait: u32,                  // ULONG CcCopyReadNoWait
    pub cc_copy_read_wait: u32,                     // ULONG CcCopyReadWait
    pub cc_copy_read_no_wait_miss: u32,             // ULONG CcCopyReadNoWaitMiss
    pub cc_copy_read_wait_miss: u32,                // ULONG CcCopyReadWaitMiss
    pub cc_mdl_read_no_wait: u32,                   // ULONG CcMdlReadNoWait
    pub cc_mdl_read_wait: u32,                      // ULONG CcMdlReadWait
    pub cc_mdl_read_no_wait_miss: u32,              // ULONG CcMdlReadNoWaitMiss
    pub cc_mdl_read_wait_miss: u32,                 // ULONG CcMdlReadWaitMiss
    pub cc_read_ahead_ios: u32,                     // ULONG CcReadAheadIos
    pub cc_lazy_write_ios: u32,                     // ULONG CcLazyWriteIos
    pub cc_lazy_write_pages: u32,                   // ULONG CcLazyWritePages
    pub cc_data_flushes: u32,                       // ULONG CcDataFlushes
    pub cc_data_pages: u32,                         // ULONG CcDataPages
    pub context_switches: u32,                      // ULONG ContextSwitches
    pub first_level_tb_fills: u32,                  // ULONG FirstLevelTbFills
    pub second_level_tb_fills: u32,                 // ULONG SecondLevelTbFills
    pub system_calls: u32,                          // ULONG SystemCalls
    pub cc_total_dirty_pages: u64,                  // ULONG64 CcTotalDirtyPages
    pub cc_dirty_page_threshold: u64,               // ULONG64 CcDirtyPageThreshold
    pub resident_available_pages: i64,              // LONG64 ResidentAvailablePages
    pub shared_committed_pages: u64,                // ULONG64 SharedCommittedPages
    pub mdl_pages_allocated: u64,                   // ULONG64 MdlPagesAllocated
    pub pfn_database_committed_pages: u64,          // ULONG64 PfnDatabaseCommittedPages
    pub system_page_table_committed_pages: u64,     // ULONG64 SystemPageTableCommittedPages
    pub contiguous_pages_allocated: u64,            // ULONG64 ContiguousPagesAllocated
}

/// `MEMORY_COMBINE_INFORMATION` from `ntapi.h` (16 bytes on x64/ARM64).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct MemoryCombineInformation {
    pub handle: Handle,        // HANDLE Handle
    pub pages_combined: usize, // ULONG_PTR PagesCombined
}

/// `MEMORY_COMBINE_INFORMATION_EX` from `ntapi.h` (24 bytes on x64/ARM64).
/// `main.c` passes this zero-initialised struct for 0x20.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct MemoryCombineInformationEx {
    pub handle: Handle,        // HANDLE Handle
    pub pages_combined: usize, // ULONG_PTR PagesCombined (output)
    pub flags: u32,            // ULONG Flags (input)
}

/// `MEMORY_COMBINE_INFORMATION_EX2` from `ntapi.h` (32 bytes on x64/ARM64).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct MemoryCombineInformationEx2 {
    pub handle: Handle,        // HANDLE Handle
    pub pages_combined: usize, // ULONG_PTR PagesCombined
    pub flags: u32,            // ULONG Flags
    pub process_handle: Handle, // HANDLE ProcessHandle
}

/// `IO_STATUS_BLOCK` from the Windows SDK (16 bytes on x64/ARM64).
///
/// The real first member is a union of `NTSTATUS Status` and `PVOID Pointer`.
/// A 4-byte status followed by padding gives the same size, alignment and
/// `Information` offset; only the layout is needed for `NtFlushBuffersFile`.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct IoStatusBlock {
    pub status: NtStatus,
    pub reserved: u32,
    pub information: usize, // ULONG_PTR Information
}

/// `OSVERSIONINFOEXW` / `RTL_OSVERSIONINFOEXW` from the Windows SDK
/// (284 bytes on x64/ARM64). Used only as the `RtlGetVersion` out buffer.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct OsVersionInfoExW {
    pub os_version_info_size: u32,      // DWORD dwOSVersionInfoSize
    pub major_version: u32,             // DWORD dwMajorVersion
    pub minor_version: u32,             // DWORD dwMinorVersion
    pub build_number: u32,              // DWORD dwBuildNumber
    pub platform_id: u32,               // DWORD dwPlatformId
    pub csd_version: [u16; 128],        // WCHAR szCSDVersion[128]
    pub service_pack_major: u16,        // WORD wServicePackMajor
    pub service_pack_minor: u16,        // WORD wServicePackMinor
    pub suite_mask: u16,                // WORD wSuiteMask
    pub product_type: u8,               // BYTE wProductType
    pub reserved: u8,                   // BYTE wReserved
}

impl Default for OsVersionInfoExW {
    fn default() -> Self {
        Self {
            os_version_info_size: 0,
            major_version: 0,
            minor_version: 0,
            build_number: 0,
            platform_id: 0,
            csd_version: [0u16; 128],
            service_pack_major: 0,
            service_pack_minor: 0,
            suite_mask: 0,
            product_type: 0,
            reserved: 0,
        }
    }
}

/// `SYSTEM_MEMORY_LIST_COMMAND` from `ntapi.h` (C `enum` = 4 bytes).
/// C variant names are kept verbatim so the mapping is mechanical.
#[allow(non_camel_case_types)]
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SystemMemoryListCommand {
    MemoryCaptureAccessedBits = 0,
    MemoryCaptureAndResetAccessedBits = 1,
    MemoryEmptyWorkingSets = 2,
    MemoryFlushModifiedList = 3,
    MemoryPurgeStandbyList = 4,
    MemoryPurgeLowPriorityStandbyList = 5,
    MemoryCommandMax = 6,
}

impl SystemMemoryListCommand {
    #[inline]
    pub const fn raw(self) -> u32 {
        self as u32
    }
}

// ---------------------------------------------------------------------------
// Constants copied from `..\routine\src\ntapi.h` / Windows SDK.
// ---------------------------------------------------------------------------

/// C `SystemBasicInformation` (the first `SYSTEM_INFORMATION_CLASS` value).
pub const SYSTEM_BASIC_INFORMATION_CLASS: u32 = 0;
/// C `SystemPerformanceInformation` (value 2 in `SYSTEM_INFORMATION_CLASS`).
pub const SYSTEM_PERFORMANCE_INFORMATION_CLASS: u32 = 2;
/// C `SystemPageFileInformation` (value 18 in `SYSTEM_INFORMATION_CLASS`).
pub const SYSTEM_PAGE_FILE_INFORMATION: u32 = 18;
/// C `SystemFileCacheInformation` (value 21 in `SYSTEM_INFORMATION_CLASS`).
/// This is the read-only class used by C, not `SystemFileCacheInformationEx`
/// (81), which is used for the cleanup-side write.
pub const SYSTEM_FILE_CACHE_INFORMATION: u32 = 21;
/// C `SystemMemoryListInformation` (value 80, verified by enumerating the C
/// `SYSTEM_INFORMATION_CLASS` enum).
pub const SYSTEM_MEMORY_LIST_INFORMATION: u32 = 80;
/// C `SystemFileCacheInformationEx` (value 81).
pub const SYSTEM_FILE_CACHE_INFORMATION_EX: u32 = 81;
/// C `SystemCombinePhysicalMemoryInformation` (value 130).
pub const SYSTEM_COMBINE_PHYSICAL_MEMORY_INFORMATION: u32 = 130;
/// C `SystemRegistryReconciliationInformation` (value 155, checked in tests/win_abi.c).
pub const SYSTEM_REGISTRY_RECONCILIATION_INFORMATION: u32 = 155;

/// C `SE_PROF_SINGLE_PROCESS_PRIVILEGE` = `13L`.
pub const SE_PROF_SINGLE_PROCESS_PRIVILEGE: u32 = 13;
/// C `SE_INCREASE_QUOTA_PRIVILEGE` = `5L`.
pub const SE_INCREASE_QUOTA_PRIVILEGE: u32 = 5;
pub const SE_PRIVILEGE_ENABLED: u32 = 0x0000_0002;
pub const SE_PRIVILEGE_REMOVED: u32 = 0x0000_0004;

/// `TokenElevation` information class of `GetTokenInformation`.
pub const TOKEN_ELEVATION_CLASS: u32 = 20;
/// `TokenPrivileges` information class (`TOKEN_INFORMATION_CLASS`).
pub const TOKEN_PRIVILEGES_CLASS: u32 = 3;
pub const TOKEN_QUERY: u32 = 0x0008;
pub const TOKEN_ADJUST_PRIVILEGES: u32 = 0x0020;
const WIN_BUILTIN_ADMINISTRATORS_SID: i32 = 26;
const SECURITY_MAX_SID_SIZE: usize = 68;

pub const ERROR_SUCCESS: u32 = 0;
pub const ERROR_ACCESS_DENIED: u32 = 5;
pub const ERROR_INVALID_HANDLE: u32 = 6;
pub const ERROR_NOT_ENOUGH_MEMORY: u32 = 8;
pub const ERROR_NO_MORE_FILES: u32 = 18;
pub const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
const ERROR_NO_TOKEN: u32 = 1008;
pub const ERROR_NOT_ALL_ASSIGNED: u32 = 1300;

// CreateFileW / FindFirstVolumeW arguments exactly as in `_app_flushvolumecache`.
pub const FILE_WRITE_DATA: u32 = 0x0002;
pub const SYNCHRONIZE: u32 = 0x0010_0000;
pub const FILE_SHARE_READ: u32 = 0x0000_0001;
pub const FILE_SHARE_WRITE: u32 = 0x0000_0002;
pub const OPEN_EXISTING: u32 = 3;
pub const FILE_ATTRIBUTE_NORMAL: u32 = 0x0000_0080;
/// C `MAX_PATH`: the volume path buffer is 260 UTF-16 code units.
pub const MAX_PATH: usize = 260;

pub const INVALID_HANDLE_VALUE: Handle = usize::MAX as Handle;

// Standard-handle adapter (mirrors C `_app_cli_openstream`).
const STD_OUTPUT_HANDLE_ID: u32 = (-11_i32) as u32;
const STD_ERROR_HANDLE_ID: u32 = (-12_i32) as u32;
const ATTACH_PARENT_PROCESS: u32 = 0xFFFF_FFFF;
const GENERIC_READ: u32 = 0x8000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;

/// The two privileges requested by `_app_memoryclean` for the cleanup call:
/// `{ SE_PROF_SINGLE_PROCESS_PRIVILEGE, SE_INCREASE_QUOTA_PRIVILEGE }`.
pub const CLEANUP_PRIVILEGES: [Luid; 2] = [
    Luid {
        low_part: SE_PROF_SINGLE_PROCESS_PRIVILEGE,
        high_part: 0,
    },
    Luid {
        low_part: SE_INCREASE_QUOTA_PRIVILEGE,
        high_part: 0,
    },
];

/// `MemoryCombineFlags::COMMON_PAGES_ONLY` from `ntapi.h`.
pub const MEMORY_COMBINE_FLAGS_COMMON_PAGES_ONLY: u32 = 0x4;

// Compile-time layout checks for 64-bit Windows (x64, and the ARM64 ABI by
// provenance — ARM64 is not executed in this environment). Compilation fails
// if any of these layouts changes. Unit tests repeat the full field table.
#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(size_of::<MemoryStatusEx>() == 64);
    assert!(offset_of!(MemoryStatusEx, memory_load) == 4);
    assert!(offset_of!(MemoryStatusEx, total_phys) == 8);
    assert!(offset_of!(MemoryStatusEx, avail_phys) == 16);
    assert!(offset_of!(MemoryStatusEx, total_pagefile) == 24);
    assert!(offset_of!(MemoryStatusEx, avail_pagefile) == 32);
    assert!(offset_of!(MemoryStatusEx, total_virtual) == 40);
    assert!(offset_of!(MemoryStatusEx, avail_virtual) == 48);
    assert!(offset_of!(MemoryStatusEx, avail_extended_virtual) == 56);

    assert!(size_of::<TokenElevation>() == 4);
    assert!(size_of::<Luid>() == 8);
    assert!(size_of::<LuidAndAttributes>() == 12);
    assert!(size_of::<TokenPrivileges>() == 16);
    assert!(size_of::<TokenPrivilegesBuffer>() == 28);

    assert!(size_of::<SystemFileCacheInformation>() == 64);
    assert!(offset_of!(SystemFileCacheInformation, current_size) == 0);
    assert!(offset_of!(SystemFileCacheInformation, peak_size) == 8);
    assert!(offset_of!(SystemFileCacheInformation, page_fault_count) == 16);
    assert!(offset_of!(SystemFileCacheInformation, minimum_working_set) == 24);
    assert!(offset_of!(SystemFileCacheInformation, maximum_working_set) == 32);
    assert!(
        offset_of!(
            SystemFileCacheInformation,
            current_size_including_transition_in_pages
        ) == 40
    );
    assert!(
        offset_of!(
            SystemFileCacheInformation,
            peak_size_including_transition_in_pages
        ) == 48
    );
    assert!(offset_of!(SystemFileCacheInformation, transition_repurpose_count) == 56);
    assert!(offset_of!(SystemFileCacheInformation, flags) == 60);

    assert!(size_of::<UnicodeString>() == 16);
    assert!(offset_of!(UnicodeString, length) == 0);
    assert!(offset_of!(UnicodeString, maximum_length) == 2);
    assert!(offset_of!(UnicodeString, buffer) == 8);
    assert!(size_of::<SystemPageFileInformation>() == 32);
    assert!(offset_of!(SystemPageFileInformation, next_entry_offset) == 0);
    assert!(offset_of!(SystemPageFileInformation, total_size) == 4);
    assert!(offset_of!(SystemPageFileInformation, total_in_use) == 8);
    assert!(offset_of!(SystemPageFileInformation, peak_usage) == 12);
    assert!(offset_of!(SystemPageFileInformation, page_file_name) == 16);

    assert!(size_of::<SystemBasicInformation>() == 64);
    assert!(offset_of!(SystemBasicInformation, page_size) == 8);
    assert!(offset_of!(SystemBasicInformation, number_of_physical_pages) == 12);
    assert!(offset_of!(SystemBasicInformation, minimum_user_mode_address) == 32);
    assert!(offset_of!(SystemBasicInformation, maximum_user_mode_address) == 40);
    assert!(offset_of!(SystemBasicInformation, active_processors_affinity_mask) == 48);
    assert!(offset_of!(SystemBasicInformation, number_of_processors) == 56);

    assert!(size_of::<PerformanceInformation>() == 104);
    assert!(offset_of!(PerformanceInformation, commit_total) == 8);
    assert!(offset_of!(PerformanceInformation, commit_limit) == 16);
    assert!(offset_of!(PerformanceInformation, commit_peak) == 24);
    assert!(offset_of!(PerformanceInformation, page_size) == 80);
    assert!(offset_of!(PerformanceInformation, thread_count) == 96);

    assert!(size_of::<SystemPerformanceInformation>() == 376);
    assert!(offset_of!(SystemPerformanceInformation, available_pages) == 44);
    assert!(offset_of!(SystemPerformanceInformation, committed_pages) == 48);
    assert!(offset_of!(SystemPerformanceInformation, commit_limit) == 52);
    assert!(offset_of!(SystemPerformanceInformation, system_calls) == 308);
    assert!(offset_of!(SystemPerformanceInformation, cc_total_dirty_pages) == 312);
    assert!(offset_of!(SystemPerformanceInformation, resident_available_pages) == 328);
    assert!(offset_of!(SystemPerformanceInformation, contiguous_pages_allocated) == 368);

    assert!(size_of::<MemoryCombineInformation>() == 16);
    assert!(size_of::<MemoryCombineInformationEx>() == 24);
    assert!(offset_of!(MemoryCombineInformationEx, handle) == 0);
    assert!(offset_of!(MemoryCombineInformationEx, pages_combined) == 8);
    assert!(offset_of!(MemoryCombineInformationEx, flags) == 16);
    assert!(size_of::<MemoryCombineInformationEx2>() == 32);
    assert!(offset_of!(MemoryCombineInformationEx2, process_handle) == 24);

    assert!(size_of::<IoStatusBlock>() == 16);
    assert!(offset_of!(IoStatusBlock, information) == 8);

    assert!(size_of::<OsVersionInfoExW>() == 284);
    assert!(offset_of!(OsVersionInfoExW, os_version_info_size) == 0);
    assert!(offset_of!(OsVersionInfoExW, major_version) == 4);
    assert!(offset_of!(OsVersionInfoExW, minor_version) == 8);
    assert!(offset_of!(OsVersionInfoExW, build_number) == 12);
    assert!(offset_of!(OsVersionInfoExW, platform_id) == 16);
    assert!(offset_of!(OsVersionInfoExW, csd_version) == 20);
    assert!(offset_of!(OsVersionInfoExW, service_pack_major) == 276);
    assert!(offset_of!(OsVersionInfoExW, service_pack_minor) == 278);
    assert!(offset_of!(OsVersionInfoExW, suite_mask) == 280);
    assert!(offset_of!(OsVersionInfoExW, product_type) == 282);
    assert!(offset_of!(OsVersionInfoExW, reserved) == 283);

    assert!(size_of::<SystemMemoryListCommand>() == 4);
};

// ---------------------------------------------------------------------------
// FFI declarations (signatures checked against the Windows SDK / ntapi.h).
// ---------------------------------------------------------------------------

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CloseHandle(object: Handle) -> i32;
    fn GetLastError() -> u32;
    fn GlobalMemoryStatusEx(buffer: *mut MemoryStatusEx) -> i32;
    // PSAPI_VERSION >= 2. Kernel32 exports K32GetPerformanceInfo on Windows 7+.
    #[link_name = "K32GetPerformanceInfo"]
    fn GetPerformanceInfo(buffer: *mut PerformanceInformation, size: u32) -> i32;
    fn CreateMemoryResourceNotification(notification_type: i32) -> Handle;
    fn QueryMemoryResourceNotification(notification: Handle, state: *mut i32) -> i32;
    fn GetCurrentProcess() -> Handle;
    fn GetCurrentThread() -> Handle;
    fn CreateFileW(
        file_name: *const u16,
        desired_access: u32,
        share_mode: u32,
        security_attributes: *mut c_void,
        creation_disposition: u32,
        flags_and_attributes: u32,
        template_file: Handle,
    ) -> Handle;
    fn FindFirstVolumeW(volume_name: *mut u16, buffer_length: u32) -> Handle;
    fn FindNextVolumeW(find_volume: Handle, volume_name: *mut u16, buffer_length: u32) -> i32;
    fn FindVolumeClose(find_volume: Handle) -> i32;
    fn GetStdHandle(std_handle: u32) -> Handle;
    fn GetConsoleMode(console_handle: Handle, mode: *mut u32) -> i32;
    fn AttachConsole(process_id: u32) -> i32;
    fn LoadLibraryExW(name: *const u16, file: Handle, flags: u32) -> Handle;
    fn GetProcAddress(module: Handle, name: *const c_char) -> Option<ProcAddress>;
    fn FreeLibrary(module: Handle) -> i32;
        fn GetLocaleInfoW(locale: u32, kind: u32, data: *mut u16, count: i32) -> i32;
        fn MultiByteToWideChar(
            code_page: u32,
            flags: u32,
            source: *const u8,
            source_count: i32,
            target: *mut u16,
            target_count: i32,
        ) -> i32;
    fn WriteConsoleW(
        console_handle: Handle,
        buffer: *const c_void,
        chars_to_write: u32,
        chars_written: *mut u32,
        reserved: *mut c_void,
    ) -> i32;
}

#[link(name = "advapi32")]
unsafe extern "system" {
    fn OpenProcessToken(
        process_handle: Handle,
        desired_access: u32,
        token_handle: *mut Handle,
    ) -> i32;
    fn OpenThreadToken(
        thread_handle: Handle,
        desired_access: u32,
        open_as_self: i32,
        token_handle: *mut Handle,
    ) -> i32;
    fn CreateWellKnownSid(
        sid_type: i32,
        domain_sid: *const c_void,
        sid: *mut c_void,
        size: *mut u32,
    ) -> i32;
    fn CheckTokenMembership(token: Handle, sid: *const c_void, member: *mut i32) -> i32;
    fn GetTokenInformation(
        token_handle: Handle,
        token_information_class: u32,
        token_information: *mut c_void,
        token_information_length: u32,
        return_length: *mut u32,
    ) -> i32;
}

#[link(name = "ntdll")]
unsafe extern "system" {
    fn RtlGetVersion(version_information: *mut OsVersionInfoExW) -> NtStatus;
    fn RtlNtStatusToDosError(status: NtStatus) -> u32;
    fn NtQuerySystemInformation(
        system_information_class: u32,
        system_information: *mut c_void,
        system_information_length: u32,
        return_length: *mut u32,
    ) -> NtStatus;
    fn NtSetSystemInformation(
        system_information_class: u32,
        system_information: *mut c_void,
        system_information_length: u32,
    ) -> NtStatus;
    fn NtFlushBuffersFile(
        file_handle: Handle,
        io_status_block: *mut IoStatusBlock,
    ) -> NtStatus;
    fn NtOpenProcessToken(
        process_handle: Handle,
        desired_access: u32,
        token_handle: *mut Handle,
    ) -> NtStatus;
    fn NtAdjustPrivilegesToken(
        token_handle: Handle,
        disable_all_privileges: u8,
        new_state: *mut c_void,
        buffer_length: u32,
        previous_state: *mut c_void,
        return_length: *mut u32,
    ) -> NtStatus;
}

// ---------------------------------------------------------------------------
// HANDLE ownership.
// ---------------------------------------------------------------------------

/// Owns a kernel HANDLE and closes it with `CloseHandle` on drop.
struct OwnedHandle(Handle);

impl OwnedHandle {
    fn new(handle: Handle) -> Option<Self> {
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            None
        } else {
            Some(Self(handle))
        }
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        // SAFETY: we own a live non-null, non-INVALID_HANDLE_VALUE handle.
        unsafe {
            CloseHandle(self.0);
        }
    }
}

/// Owns a search handle returned by `FindFirstVolumeW`; `FindVolumeClose`
/// (not `CloseHandle`) must be used for it.
struct FindVolumeHandle(Handle);

impl Drop for FindVolumeHandle {
    fn drop(&mut self) {
        // SAFETY: we own a live handle returned by FindFirstVolumeW.
        unsafe {
            FindVolumeClose(self.0);
        }
    }
}

fn last_error() -> Win32Error {
    // SAFETY: GetLastError has no preconditions; callers read it directly
    // after the failing call and before any other Win32 call.
    Win32Error(unsafe { GetLastError() })
}

// ---------------------------------------------------------------------------
// 1. Elevation.
// ---------------------------------------------------------------------------

fn process_token_elevation() -> Result<bool, Win32Error> {
    let mut raw_token: Handle = ptr::null_mut();
    // SAFETY: GetCurrentProcess returns the pseudo-handle of this process;
    // raw_token is a valid out pointer and TOKEN_QUERY is sufficient here.
    let ok = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw_token) };
    if ok == 0 {
        return Err(last_error());
    }
    let Some(token) = OwnedHandle::new(raw_token) else {
        return Err(Win32Error(ERROR_INVALID_HANDLE));
    };

    let mut elevation = TokenElevation::default();
    let mut returned = 0u32;
    // SAFETY: token is a live token handle with TOKEN_QUERY, elevation is a
    // valid TOKEN_ELEVATION buffer and returned is a valid out pointer.
    let ok = unsafe {
        GetTokenInformation(
            token.0,
            TOKEN_ELEVATION_CLASS,
            (&mut elevation as *mut TokenElevation).cast(),
            size_of::<TokenElevation>() as u32,
            &mut returned,
        )
    };
    if ok == 0 {
        return Err(last_error());
    }
    Ok(elevation.token_is_elevated != 0)
}

fn administrator_membership() -> Result<bool, Win32Error> {
    // CheckTokenMembership(NULL, ...) uses the thread token when present.
    // Never combine an impersonated identity with the process elevation bit.
    let mut thread_token = ptr::null_mut();
    // SAFETY: the current thread pseudo-handle and output pointer are valid.
    if unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 0, &mut thread_token) } != 0 {
        let _token = OwnedHandle::new(thread_token);
        return Err(Win32Error(ERROR_ACCESS_DENIED));
    }
    let error = last_error();
    if error.code() != ERROR_NO_TOKEN {
        return Err(error);
    }

    // DWORD alignment and room for the largest SID. S-1-5-32-544 is local
    // Administrators in every locale, including on domain-joined machines.
    let mut sid = [0u32; SECURITY_MAX_SID_SIZE / size_of::<u32>()];
    let mut size = SECURITY_MAX_SID_SIZE as u32;
    // SAFETY: this well-known SID takes a null domain and the buffer has size bytes.
    if unsafe {
        CreateWellKnownSid(
            WIN_BUILTIN_ADMINISTRATORS_SID,
            ptr::null(),
            sid.as_mut_ptr().cast(),
            &mut size,
        )
    } == 0 {
        return Err(last_error());
    }
    let mut member = 0;
    // SAFETY: NULL selects the current process in this non-impersonating
    // thread. The SID is initialized above and member is a writable BOOL.
    if unsafe { CheckTokenMembership(ptr::null_mut(), sid.as_ptr().cast(), &mut member) } == 0 {
        return Err(last_error());
    }
    Ok(member != 0)
}

#[derive(Debug, PartialEq, Eq)]
enum TokenAccess {
    Ordinary,
    Elevated,
    Restricted,
}

fn token_access(
    elevation: Result<bool, Win32Error>,
    administrator: Result<bool, Win32Error>,
) -> Result<TokenAccess, Win32Error> {
    Ok(match (elevation?, administrator?) {
        (false, false) => TokenAccess::Ordinary,
        (true, true) => TokenAccess::Elevated,
        _ => TokenAccess::Restricted,
    })
}

/// Cleanup requires both process elevation and enabled Administrators membership.
/// A restricted Basic User token can retain TokenElevation after losing that group.
pub fn try_is_elevated() -> Result<bool, Win32Error> {
    Ok(token_access(process_token_elevation(), administrator_membership())? == TokenAccess::Elevated)
}

/// Lock probes require independent evidence that neither signal is present.
#[cfg(test)]
pub(crate) fn try_is_ordinary_token() -> Result<bool, Win32Error> {
    Ok(token_access(process_token_elevation(), administrator_membership())? == TokenAccess::Ordinary)
}

/// Returns whether the current process has elevated administrator access. A failed query is
/// reported as `false`; callers that must distinguish failure use
/// [`try_is_elevated`]. The user name is never consulted.
pub fn is_elevated() -> bool {
    try_is_elevated().unwrap_or(false)
}

// ---------------------------------------------------------------------------
// 2. Memory snapshot.
// ---------------------------------------------------------------------------

/// An observation-only LowMemoryResourceNotification. Keep one instance for
/// the observation session. Dropping it closes the kernel handle. The type
/// owns no timer or worker and never changes the automatic cleanup policy.
pub struct LowMemoryNotification(OwnedHandle);

impl LowMemoryNotification {
    /// Subscribe without blocking or probing the current state.
    pub fn new() -> Result<Self, Win32Error> {
        const LOW_MEMORY_RESOURCE_NOTIFICATION: i32 = 0;
        // SAFETY: this is a valid MEMORY_RESOURCE_NOTIFICATION_TYPE. A
        // successful call transfers one handle, owned only by OwnedHandle.
        let raw = unsafe { CreateMemoryResourceNotification(LOW_MEMORY_RESOURCE_NOTIFICATION) };
        OwnedHandle::new(raw).map(Self).ok_or_else(last_error)
    }

    /// Read the current signal once, without waiting. Two true readings do
    /// not imply continuous pressure between them. An error is never false.
    pub fn query(&self) -> Result<bool, Win32Error> {
        let mut state = 0;
        // SAFETY: self retains the live notification handle for this call.
        // state is a writable Win32 BOOL. No pointer is retained.
        let ok = unsafe { QueryMemoryResourceNotification(self.0.0, &mut state) };
        Self::decode(ok, state, last_error)
    }

    fn decode(ok: i32, state: i32, error: impl FnOnce() -> Win32Error) -> Result<bool, Win32Error> {
        if ok == 0 { Err(error()) } else { Ok(state != 0) }
    }
}

/// Memory snapshot for `--status`, built from `GlobalMemoryStatusEx`.
///
/// `total_pagefile` / `avail_pagefile` keep the C JSON/field names but are
/// **commit** values (`ullTotalPageFile` / `ullAvailPageFile` in
/// `MEMORYSTATUSEX`): the current commit limit and the available commit.
/// They are not the physical page-file sizes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemoryStatus {
    pub total_phys: u64,
    pub avail_phys: u64,
    pub total_pagefile: u64,
    pub avail_pagefile: u64,
    pub memory_load: u32,
    pub total_virtual: u64,
    pub avail_virtual: u64,
    pub avail_extended_virtual: u64,
}

impl MemoryStatus {
    /// Physical memory in use, `total_phys - avail_phys` (saturating).
    pub fn used_phys(&self) -> u64 {
        self.total_phys.saturating_sub(self.avail_phys)
    }

    /// Valid physical-memory reading for a before/after comparison.
    pub fn checked_used_phys(&self) -> Option<u64> {
        if self.total_phys == 0 {
            return None;
        }
        self.total_phys.checked_sub(self.avail_phys)
    }

    /// Commit limit (C `ullTotalPageFile`).
    pub fn commit_limit(&self) -> u64 {
        self.total_pagefile
    }

    /// Available commit (C `ullAvailPageFile`).
    pub fn available_commit(&self) -> u64 {
        self.avail_pagefile
    }
}

impl From<MemoryStatusEx> for MemoryStatus {
    fn from(raw: MemoryStatusEx) -> Self {
        Self {
            total_phys: raw.total_phys,
            avail_phys: raw.avail_phys,
            total_pagefile: raw.total_pagefile,
            avail_pagefile: raw.avail_pagefile,
            memory_load: raw.memory_load,
            total_virtual: raw.total_virtual,
            avail_virtual: raw.avail_virtual,
            avail_extended_virtual: raw.avail_extended_virtual,
        }
    }
}

/// Read-only call to `GlobalMemoryStatusEx`. On failure returns the Win32
/// error from `GetLastError` at the point of failure.
pub fn global_memory_status() -> Result<MemoryStatus, Win32Error> {
    let mut raw = MemoryStatusEx {
        length: size_of::<MemoryStatusEx>() as u32,
        ..MemoryStatusEx::default()
    };
    // SAFETY: raw is a valid, correctly sized MEMORYSTATUSEX with dwLength set.
    let ok = unsafe { GlobalMemoryStatusEx(&mut raw) };
    if ok == 0 {
        return Err(last_error());
    }
    Ok(MemoryStatus::from(raw))
}

// ---------------------------------------------------------------------------
// 2b. Windows version (OS gates for REGISTRY_CACHE and COMBINE_MEMORY_LISTS).
// ---------------------------------------------------------------------------

/// Kernel version returned by `ntdll!RtlGetVersion`.
///
/// Unlike `GetVersionEx`, `RtlGetVersion` is not shimmed by the application
/// manifest. The C reference (`_r_sys_getwindowsversion`) calls the same API.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct WindowsVersion {
    pub major: u32,
    pub minor: u32,
    pub build: u32,
}

impl WindowsVersion {
    /// Lexicographic `(major, minor)` threshold; `build` is not part of the
    /// gates (the C version code compares `major << 8 | minor`).
    pub const fn at_least(self, major: u32, minor: u32) -> bool {
        self.major > major || (self.major == major && self.minor >= minor)
    }

    /// C `_r_sys_isosversiongreaterorequal(WINDOWS_8_1)`:
    /// Windows 8.1 is 6.3. Anything newer (including 6.4 and 10.x) passes.
    pub const fn is_windows_8_1_or_newer(self) -> bool {
        self.at_least(6, 3)
    }

    /// C `_r_sys_isosversiongreaterorequal(WINDOWS_10)`:
    /// Windows 10 is 10.0. `_r_sys_getwindowsversion` also maps 6.4 (early
    /// Windows 10 builds) to `WINDOWS_10_TH1`, so 6.4 is included.
    pub const fn is_windows_10_or_newer(self) -> bool {
        (self.major == 6 && self.minor == 4) || self.at_least(10, 0)
    }
}

fn ntstatus_to_win32_error(status: NtStatus) -> Win32Error {
    // SAFETY: pure ntdll conversion routine with no pointer arguments.
    let code = unsafe { RtlNtStatusToDosError(status) };
    if code != ERROR_SUCCESS {
        Win32Error(code)
    } else {
        // Defensive fallback: never report "no error" for a failed NTSTATUS.
        Win32Error(status as u32)
    }
}

/// Read-only query of the real Windows kernel version via
/// `ntdll!RtlGetVersion(OSVERSIONINFOEXW)`.
///
/// A failed NTSTATUS is converted to a Win32 error with
/// `RtlNtStatusToDosError`.
pub fn windows_version() -> Result<WindowsVersion, Win32Error> {
    let mut info = OsVersionInfoExW {
        os_version_info_size: size_of::<OsVersionInfoExW>() as u32,
        ..OsVersionInfoExW::default()
    };
    // SAFETY: info is a correctly sized, zero-initialised OSVERSIONINFOEXW
    // with dwOSVersionInfoSize set; RtlGetVersion fills it synchronously.
    let status = unsafe { RtlGetVersion(&mut info) };
    if !nt_success(status) {
        return Err(ntstatus_to_win32_error(status));
    }
    Ok(WindowsVersion {
        major: info.major_version,
        minor: info.minor_version,
        build: info.build_number,
    })
}

/// OS gate for `REDUCT_REGISTRYCACHE` (`SystemRegistryReconciliationInformation`).
///
/// Side effects: none (read-only `RtlGetVersion`). If the query fails, returns
/// `false` — fail-closed, so the caller skips the region as unsupported
/// (C `_r_sys_getwindowsversion` likewise leaves the version "ancient" on a
/// failed `RtlGetVersion`). Unusual versions below 6.3 also return `false`;
/// unknown future versions (major > 10) are newer and return `true`.
pub fn is_windows_8_1_or_newer() -> bool {
    windows_version()
        .map(WindowsVersion::is_windows_8_1_or_newer)
        .unwrap_or(false)
}

/// OS gate for `REDUCT_COMBINEMEMORYLISTS`
/// (`SystemCombinePhysicalMemoryInformation`).
///
/// Side effects: none (read-only `RtlGetVersion`). Fail-closed on error, same
/// as above. 6.4 is accepted as Windows 10 for parity with the C version
/// mapping; 10.0 and any later major are newer.
pub fn is_windows_10_or_newer() -> bool {
    windows_version()
        .map(WindowsVersion::is_windows_10_or_newer)
        .unwrap_or(false)
}

// ---------------------------------------------------------------------------
// 2c. Light physical-memory snapshot (C `_r_sys_getmemoryinfo` parity).
// ---------------------------------------------------------------------------

/// `(ULONG)PR_CALC_PERCENTOF(used, total)` for a valid byte pair.
fn c_memory_usage_percent(used_bytes: u64, total_bytes: u64) -> Option<u32> {
    if total_bytes == 0 {
        return None;
    }
    Some(((used_bytes as f64 / total_bytes as f64) * 100.0) as u32)
}

fn nt_query_error<T>(status: NtStatus) -> Reading<T> {
    Reading::ApiError {
        api: "NtQuerySystemInformation",
        code: status as u32,
    }
}

/// Physical-memory reading built the same way as the C physical section of
/// `_r_sys_getmemoryinfo` (`routine.c:9154-9173`).
///
/// * `total_bytes` = `SystemBasicInformation.NumberOfPhysicalPages * PageSize`.
/// * `available_bytes` = `SystemPerformanceInformation.AvailablePages * PageSize`
///   (C `physical_memory.free_bytes`).
/// * `used_bytes` = `total_bytes - available_bytes`.
/// * `usage_percent` = `(ULONG)PR_CALC_PERCENTOF(used, total)` — the C macro
///   computes `((double)used / (double)total) * 100.0` and the cast truncates
///   toward zero. This is **not** always the same as an exact integer floor
///   (for example, C yields 28 for 29 used of 100 because of double rounding),
///   so the floating-point operation order is kept verbatim.
///
/// Safe boundary values (the C code has no guards here): when `total_bytes` is
/// zero, `usage_percent` is `None` instead of an undefined cast of `NaN`; when
/// `available_bytes > total_bytes`, `used_bytes` saturates to 0 and
/// `usage_percent` is `Some(0)` instead of an unsigned wrap-around. Both cases
/// cannot occur on a consistent kernel reading, and neither can overflow:
/// `u32::MAX * u32::MAX` fits in `u64`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LightMemory {
    pub total_bytes: u64,
    pub available_bytes: u64,
    pub used_bytes: u64,
    pub usage_percent: Option<u32>,
}

impl LightMemory {
    /// Pure formula over kernel page counts, in C field order
    /// (`PageSize`, `NumberOfPhysicalPages`, `AvailablePages`).
    fn from_pages(page_size: u32, total_pages: u32, available_pages: u32) -> Self {
        let total_bytes = u64::from(total_pages) * u64::from(page_size);
        let available_bytes = u64::from(available_pages) * u64::from(page_size);
        let used_bytes = total_bytes.saturating_sub(available_bytes);
        Self {
            total_bytes,
            available_bytes,
            used_bytes,
            usage_percent: c_memory_usage_percent(used_bytes, total_bytes),
        }
    }
}

/// Physical monitoring reading with the original NTSTATUS on query failure.
pub fn light_memory_reading() -> Reading<MemoryMetrics> {
    light_reading_from_result(query_light_memory())
}

fn light_reading_from_result(result: Result<LightMemory, NtStatus>) -> Reading<MemoryMetrics> {
    match result {
        // Preserve the raw low-level snapshot contract, but never let an
        // inconsistent cross-query pair look like a real 0% to G2 or auto.
        Ok(light) if light.total_bytes == 0 || light.available_bytes > light.total_bytes => {
            Reading::Unavailable
        }
        Ok(light) => Reading::Available(MemoryMetrics {
            total_bytes: light.total_bytes,
            available_bytes: light.available_bytes,
            used_bytes: light.used_bytes,
            usage_percent: light.usage_percent,
        }),
        Err(status) => nt_query_error(status),
    }
}

/// Read-only, C-equivalent **light** physical-memory snapshot for the auto
/// threshold (GAP G2-1).
///
/// Reads two `NtQuerySystemInformation` classes on success, matching C:
/// `SystemBasicInformation` (class 0) then `SystemPerformanceInformation`
/// (class 2). No privileges, handles, allocation or other side effects; this
/// is only a query, not the pagefile/file-cache part of `_r_sys_getmemoryinfo`
/// and not a cleanup path.
///
/// Error handling: if either query fails, its NTSTATUS is converted with
/// `RtlNtStatusToDosError` and returned. C keeps going with a zeroed/partial
/// `R_MEMORY_INFO` and reports only the last pagefile-query status, so an
/// unavailable reading here is an explicit `Err` rather than zero bytes.
///
/// A successful call returns `Ok` even if the kernel reports a zero total;
/// `usage_percent` is then `None` (see [`LightMemory`]).
pub fn light_memory_snapshot() -> Result<LightMemory, Win32Error> {
    query_light_memory().map_err(ntstatus_to_win32_error)
}

fn query_light_memory() -> Result<LightMemory, NtStatus> {
    let mut basic = SystemBasicInformation::default();
    // SAFETY: `basic` is a valid, zero-initialised SYSTEM_BASIC_INFORMATION
    // (64 bytes) with matching alignment; class 0 writes at most that size
    // synchronously. NULL return_length is what the C reference passes.
    let status = unsafe {
        NtQuerySystemInformation(
            SYSTEM_BASIC_INFORMATION_CLASS,
            (&mut basic as *mut SystemBasicInformation).cast(),
            size_of::<SystemBasicInformation>() as u32,
            ptr::null_mut(),
        )
    };
    if !nt_success(status) {
        return Err(status);
    }

    let mut performance = SystemPerformanceInformation::default();
    // SAFETY: `performance` is a valid, zero-initialised
    // SYSTEM_PERFORMANCE_INFORMATION (376 bytes) with matching alignment;
    // class 2 writes at most that size synchronously. NULL return_length is
    // what the C reference passes.
    let status = unsafe {
        NtQuerySystemInformation(
            SYSTEM_PERFORMANCE_INFORMATION_CLASS,
            (&mut performance as *mut SystemPerformanceInformation).cast(),
            size_of::<SystemPerformanceInformation>() as u32,
            ptr::null_mut(),
        )
    };
    if !nt_success(status) {
        return Err(status);
    }

    Ok(LightMemory::from_pages(
        basic.page_size,
        basic.number_of_physical_pages,
        performance.available_pages,
    ))
}

// ---------------------------------------------------------------------------
// 2d. Heavy memory readers: pagefile occupancy and system cache.
//
// Physical memory is deliberately not duplicated here: the host takes it from
// `light_memory_snapshot()` (and keeps `LightMemory::usage_percent` verbatim).
// This section adds the non-physical fields from read-only system queries.
// ---------------------------------------------------------------------------

const PAGE_FILE_INITIAL_BUFFER_BYTES: usize = 0x200;
const PAGE_FILE_MAX_BUFFER_BYTES: usize = 64 * 1024;

fn c_memory_metrics_from_total_used(total_bytes: u64, used_bytes: u64) -> MemoryMetrics {
    MemoryMetrics {
        total_bytes,
        available_bytes: total_bytes - used_bytes,
        used_bytes,
        usage_percent: c_memory_usage_percent(used_bytes, total_bytes),
    }
}

/// Parse a `SystemPageFileInformation` linked list and sum its page counts,
/// following C's units (`TotalSize`, `TotalInUse` are pages; multiply by
/// `PageSize`).
///
/// This is the safe version of the C loop in `routine.c:9203-9218`:
/// * all entries are visited, including when an earlier entry has
///   `TotalSize == 0` (C skips the whole list in that case);
/// * `TotalInUse > TotalSize` is clamped per entry instead of wrapping the
///   32-bit subtraction;
/// * malformed links (offset below the entry size, out of the buffer, or an
///   overflowing offset/aggregate) return `None` rather than reading out of
///   bounds or panicking.
///
/// `Some(zero metrics)` means a successful query reported no pagefile.
fn pagefile_metrics_from_buffer(buffer: &[u8], page_size: u32) -> Option<MemoryMetrics> {
    const ENTRY_SIZE: usize = size_of::<SystemPageFileInformation>();
    if buffer.is_empty() {
        return Some(c_memory_metrics_from_total_used(0, 0));
    }

    let mut offset = 0usize;
    let mut total_pages: u64 = 0;
    let mut used_pages: u64 = 0;
    loop {
        if offset.checked_add(ENTRY_SIZE)? > buffer.len() {
            return None;
        }
        // SAFETY: `offset + ENTRY_SIZE <= buffer.len()` is established before
        // every iteration; `read_unaligned` does not require buffer alignment.
        let entry = unsafe {
            ptr::read_unaligned(
                buffer
                    .as_ptr()
                    .add(offset)
                    .cast::<SystemPageFileInformation>(),
            )
        };
        total_pages = total_pages.checked_add(u64::from(entry.total_size))?;
        used_pages = used_pages
            .checked_add(u64::from(entry.total_in_use.min(entry.total_size)))?;

        let next = entry.next_entry_offset as usize;
        if next == 0 {
            break;
        }
        if next < ENTRY_SIZE {
            return None;
        }
        offset = offset.checked_add(next)?;
    }

    if page_size == 0 && total_pages != 0 {
        return None;
    }
    let total_bytes = total_pages.checked_mul(u64::from(page_size))?;
    let used_bytes = used_pages.checked_mul(u64::from(page_size))?;
    Some(c_memory_metrics_from_total_used(total_bytes, used_bytes))
}

/// Reusable buffer for `SystemPageFileInformation` queries.
///
/// Starts at 0x200 bytes like `_r_sys_getmemoryinfo` and doubles on
/// `STATUS_INFO_LENGTH_MISMATCH` until the query succeeds or reaches 64 KiB.
/// This allows up to eight queries on the first reading. Keeping an instance
/// in the UI state reuses the allocation between heavy ticks.
#[derive(Debug, Clone)]
pub struct PagefileBuffer {
    bytes: Vec<u8>,
}

impl PagefileBuffer {
    /// Reserve the initial 0x200 bytes. A failed allocation is retried at read time.
    pub fn new() -> Self {
        let mut buffer = Self { bytes: Vec::new() };
        buffer.resize_for_query(PAGE_FILE_INITIAL_BUFFER_BYTES);
        buffer
    }

    /// Read pagefile occupancy into this buffer (reusing its allocation).
    ///
    /// Sum page counts across the returned list, convert to bytes and use
    /// the C percentage formula. An empty successful query has zero bytes
    /// and no percentage. Query failures, including a final length mismatch,
    /// retain the raw NTSTATUS. Allocation failures and malformed data are
    /// [`Reading::Unavailable`].
    pub fn reading(&mut self) -> Reading<MemoryMetrics> {
        let mut basic = SystemBasicInformation::default();
        // SAFETY: `basic` is a valid zero-initialised
        // SYSTEM_BASIC_INFORMATION (64 bytes), matching alignment; class 0
        // writes at most that size synchronously.
        let status = unsafe {
            NtQuerySystemInformation(
                SYSTEM_BASIC_INFORMATION_CLASS,
                (&mut basic as *mut SystemBasicInformation).cast(),
                size_of::<SystemBasicInformation>() as u32,
                ptr::null_mut(),
            )
        };
        if !nt_success(status) {
            return nt_query_error(status);
        }

        self.reading_with_page_size(basic.page_size)
    }

    fn reading_with_page_size(&mut self, page_size: u32) -> Reading<MemoryMetrics> {
        self.reading_with(page_size, |buffer| {
            let mut returned = u32::MAX;
            // SAFETY: the live buffer holds up to 64 KiB and `returned`
            // is a writable ULONG. The kernel writes both synchronously.
            let status = unsafe {
                NtQuerySystemInformation(
                    SYSTEM_PAGE_FILE_INFORMATION,
                    buffer.as_mut_ptr().cast(),
                    buffer.len() as u32,
                    &mut returned,
                )
            };
            (status, returned)
        })
    }

    fn reading_with(
        &mut self,
        page_size: u32,
        mut query: impl FnMut(&mut [u8]) -> (NtStatus, u32),
    ) -> Reading<MemoryMetrics> {
        if self.bytes.is_empty() && !self.resize_for_query(PAGE_FILE_INITIAL_BUFFER_BYTES) {
            return Reading::Unavailable;
        }

        loop {
            self.bytes.fill(0);
            let (status, returned) = query(&mut self.bytes);
            if nt_success(status) {
                // Limit the linked-list walk to the bytes actually returned.
                return self
                    .bytes
                    .get(..returned as usize)
                    .and_then(|bytes| pagefile_metrics_from_buffer(bytes, page_size))
                    .map_or(Reading::Unavailable, Reading::Available);
            }
            if status != STATUS_INFO_LENGTH_MISMATCH
                || self.bytes.len() == PAGE_FILE_MAX_BUFFER_BYTES
            {
                return nt_query_error(status);
            }
            if !self.resize_for_query(self.bytes.len() * 2) {
                return Reading::Unavailable;
            }
        }
    }

    fn resize_for_query(&mut self, length: usize) -> bool {
        if self.bytes.try_reserve_exact(length - self.bytes.len()).is_err() {
            return false;
        }
        self.bytes.resize(length, 0);
        true
    }
}

impl Default for PagefileBuffer {
    fn default() -> Self {
        Self::new()
    }
}

/// One-shot read of pagefile occupancy with a fresh 0x200-byte buffer.
///
/// Equivalent to `PagefileBuffer::new().reading()`. Use a persistent
/// [`PagefileBuffer`] (or [`heavy_memory_snapshot_with`]) for the repeated
/// heavy ticks so the buffer is reused.
pub fn pagefile_reading() -> Reading<MemoryMetrics> {
    PagefileBuffer::new().reading()
}

/// Build cache metrics from `SystemFileCacheInformation` fields.
///
/// C (`routine.c:9180-9185`): total = `PeakSize`, used = `CurrentSize`,
/// available = `PeakSize - CurrentSize`; the percentage is current/peak. The
/// fields are already bytes (`ULONG_PTR`), not pages. Per G0 D3.3, a peak of
/// zero gives `Available` with `usage_percent = None`, and
/// `CurrentSize > PeakSize` is an anomaly mapped by the caller to
/// `Unavailable` (C would underflow unsigned here).
fn system_cache_metrics_from_fields(
    current_size: usize,
    peak_size: usize,
) -> Option<MemoryMetrics> {
    let current = u64::try_from(current_size).ok()?;
    let peak = u64::try_from(peak_size).ok()?;
    if current > peak {
        return None;
    }
    Some(c_memory_metrics_from_total_used(peak, current))
}

/// Read system file-cache occupancy (`SystemFileCacheInformation`, class 21).
///
/// Read-only, no privileges. C reads `PeakSize`/`CurrentSize` as bytes and
/// computes used = current, total = peak, so the percentage is "current share
/// of the historical peak", not RAM capacity. Errors are explicit:
/// `Reading::ApiError` with the raw NTSTATUS on query failure;
/// `Reading::Unavailable` on `CurrentSize > PeakSize` (anomaly, no fake
/// clamp) or non-representable sizes. `PeakSize == 0` is a valid available
/// reading with `usage_percent = None`.
pub fn system_cache_reading() -> Reading<MemoryMetrics> {
    let mut info = SystemFileCacheInformation::default();
    // SAFETY: `info` is a valid zero-initialised
    // SYSTEM_FILECACHE_INFORMATION (64 bytes), matching alignment; class 21
    // writes at most that size synchronously.
    let status = unsafe {
        NtQuerySystemInformation(
            SYSTEM_FILE_CACHE_INFORMATION,
            (&mut info as *mut SystemFileCacheInformation).cast(),
            size_of::<SystemFileCacheInformation>() as u32,
            ptr::null_mut(),
        )
    };
    if !nt_success(status) {
        return nt_query_error(status);
    }
    match system_cache_metrics_from_fields(info.current_size, info.peak_size) {
        Some(metrics) => Reading::Available(metrics),
        None => Reading::Unavailable,
    }
}

/// A system-wide charge and limit, including when the calling process is
/// restricted by a job. GlobalMemoryStatusEx continues to serve the CLI.
fn query_performance_info() -> Result<PerformanceInformation, Win32Error> {
    let cb = size_of::<PerformanceInformation>() as u32;
    let mut info = PerformanceInformation { cb, ..Default::default() };
    // SAFETY: the aligned writable SDK structure has exactly cb bytes and
    // lives through the synchronous call. The API retains no pointers.
    if unsafe { GetPerformanceInfo(&mut info, cb) } == 0 {
        return Err(last_error());
    }
    Ok(info)
}

fn system_commit(
    result: Result<PerformanceInformation, Win32Error>,
) -> (Reading<CommitMetrics>, Option<u32>) {
    let info = match result {
        Ok(info) => info,
        Err(error) => return (Reading::ApiError {
            api: "GetPerformanceInfo",
            code: error.code(),
        }, None),
    };
    let page_size = info.page_size as u64;
    if info.cb as usize != size_of::<PerformanceInformation>()
        || !CommitMetrics::valid_page_size(page_size)
    {
        return (Reading::Unavailable, None);
    }
    let commit = CommitMetrics::from_system_pages(
        info.commit_total as u64,
        info.commit_limit as u64,
        info.commit_peak as u64,
        page_size,
    ).map_or(Reading::Unavailable, Reading::Available);
    (commit, Some(page_size as u32))
}

/// The non-physical fields of the G2 heavy snapshot.
///
/// Physical memory is intentionally absent: the host combines
/// `win::light_memory_snapshot()` from the same cycle with these fields, so a
/// heavy tick does not issue a second physical query and keeps the C-double
/// `LightMemory::usage_percent`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HeavyMemorySnapshot {
    pub pagefile: Reading<MemoryMetrics>,
    pub commit: Reading<CommitMetrics>,
    pub system_cache: Reading<MemoryMetrics>,
}

/// Read pagefile + commit + system cache. Convenience wrapper that allocates a
/// fresh [`PagefileBuffer`] for this call; use
/// [`heavy_memory_snapshot_with`] with a persistent buffer in the UI state to
/// avoid per-tick pagefile-buffer allocation (g2-ui-design §2).
pub fn heavy_memory_snapshot() -> HeavyMemorySnapshot {
    let mut pagefile = PagefileBuffer::new();
    heavy_memory_snapshot_with(&mut pagefile)
}

/// Same as [`heavy_memory_snapshot`], but reuses `pagefile_buffer` between
/// calls. The snapshot is a plain value and does not borrow the buffer.
pub fn heavy_memory_snapshot_with(
    pagefile_buffer: &mut PagefileBuffer,
) -> HeavyMemorySnapshot {
    let (commit, page_size) = system_commit(query_performance_info());
    // Reuse the page size from the same API call. A failed performance query
    // must not suppress the independent, NT-based pagefile and cache readers.
    let pagefile = match page_size {
        Some(size) => pagefile_buffer.reading_with_page_size(size),
        None => pagefile_buffer.reading(),
    };
    HeavyMemorySnapshot {
        pagefile,
        commit,
        system_cache: system_cache_reading(),
    }
}

// ---------------------------------------------------------------------------
// 3. NtSetSystemInformation ABI and typed wrappers.
//
// All functions below change system state. They are prepared for the explicit
// cleanup executor only; no test, smoke path or library initializer calls
// them. The caller must already hold the privileges enabled by
// `enable_cleanup_privileges`.
// ---------------------------------------------------------------------------

/// `NtSetSystemInformation(SystemMemoryListInformation, &command, 4)`.
///
/// Side effects: empties working sets / flushes or purges page lists depending
/// on `command`. Not called by tests.
pub fn memory_list_command(command: SystemMemoryListCommand) -> NtStatus {
    let mut value = command;
    // SAFETY: pointer/length describe the local 4-byte enum value; the call
    // is synchronous and does not retain the pointer.
    unsafe {
        NtSetSystemInformation(
            SYSTEM_MEMORY_LIST_INFORMATION,
            (&mut value as *mut SystemMemoryListCommand).cast(),
            size_of::<SystemMemoryListCommand>() as u32,
        )
    }
}

/// `NtSetSystemInformation(SystemFileCacheInformationEx, &sfci, 64)`.
///
/// Side effects: changes the system file-cache working-set limits. Not called
/// by tests.
pub fn set_system_file_cache_information(info: &mut SystemFileCacheInformation) -> NtStatus {
    // SAFETY: info is a valid, correctly sized SYSTEM_FILECACHE_INFORMATION
    // supplied by the caller for the duration of the synchronous call.
    unsafe {
        NtSetSystemInformation(
            SYSTEM_FILE_CACHE_INFORMATION_EX,
            (info as *mut SystemFileCacheInformation).cast(),
            size_of::<SystemFileCacheInformation>() as u32,
        )
    }
}

/// Mirrors the C `REDUCT_SYSTEMFILECACHE` call: zeroed
/// `SYSTEM_FILECACHE_INFORMATION`, `MinimumWorkingSet = MaximumWorkingSet =
/// MAXSIZE_T`, `SystemFileCacheInformationEx`.
///
/// Side effects: system file-cache working-set limits are changed. Not called
/// by tests.
pub fn flush_system_file_cache() -> NtStatus {
    let mut info = SystemFileCacheInformation::default();
    info.minimum_working_set = usize::MAX; // MAXSIZE_T
    info.maximum_working_set = usize::MAX; // MAXSIZE_T
    set_system_file_cache_information(&mut info)
}

/// Mirrors the C `REDUCT_REGISTRYCACHE` call:
/// `NtSetSystemInformation(SystemRegistryReconciliationInformation, NULL, 0)`.
///
/// Side effects: flushes registry hives. Not called by tests.
pub fn reconcile_registry_cache() -> NtStatus {
    // SAFETY: the C call passes NULL with length 0; this class takes no input.
    unsafe {
        NtSetSystemInformation(
            SYSTEM_REGISTRY_RECONCILIATION_INFORMATION,
            ptr::null_mut(),
            0,
        )
    }
}

/// `NtSetSystemInformation(SystemCombinePhysicalMemoryInformation, &info,
/// sizeof(MEMORY_COMBINE_INFORMATION_EX))`.
///
/// Side effects: combines physical memory lists. Not called by tests.
pub fn combine_physical_memory(information: &mut MemoryCombineInformationEx) -> NtStatus {
    // SAFETY: information is a valid 24-byte MEMORY_COMBINE_INFORMATION_EX
    // supplied by the caller for the duration of the synchronous call.
    unsafe {
        NtSetSystemInformation(
            SYSTEM_COMBINE_PHYSICAL_MEMORY_INFORMATION,
            (information as *mut MemoryCombineInformationEx).cast(),
            size_of::<MemoryCombineInformationEx>() as u32,
        )
    }
}

/// Mirrors the C `REDUCT_COMBINEMEMORYLISTS` call: a zero-initialised
/// `MEMORY_COMBINE_INFORMATION_EX` passed to `SystemCombinePhysicalMemoryInformation`.
///
/// Side effects: combines physical memory lists. Not called by tests.
pub fn combine_physical_memory_lists() -> NtStatus {
    let mut information = MemoryCombineInformationEx::default();
    combine_physical_memory(&mut information)
}

#[inline]
pub fn empty_working_sets() -> NtStatus {
    memory_list_command(SystemMemoryListCommand::MemoryEmptyWorkingSets)
}

#[inline]
pub fn flush_modified_page_list() -> NtStatus {
    memory_list_command(SystemMemoryListCommand::MemoryFlushModifiedList)
}

#[inline]
pub fn purge_standby_list() -> NtStatus {
    memory_list_command(SystemMemoryListCommand::MemoryPurgeStandbyList)
}

#[inline]
pub fn purge_low_priority_standby_list() -> NtStatus {
    memory_list_command(SystemMemoryListCommand::MemoryPurgeLowPriorityStandbyList)
}

// ---------------------------------------------------------------------------
// 4. Privilege RAII.
// ---------------------------------------------------------------------------

/// Result of enabling the two C cleanup privileges. `STATUS_NOT_ALL_ASSIGNED`
/// is positive (`nt_success` is true, as in C) and means only part of the
/// pair is held/enabled. `status` is kept raw for `privilegesStatus`.
pub struct PrivilegeGuard {
    token: OwnedHandle,
    /// Previous state of each `CLEANUP_PRIVILEGES` entry: `Some(true)` was
    /// enabled, `Some(false)` was present but disabled, `None` absent.
    previous: [Option<bool>; 2],
    status: NtStatus,
    restored: bool,
}

impl PrivilegeGuard {
    /// Raw adjustment status (`STATUS_SUCCESS`, `STATUS_NOT_ALL_ASSIGNED`,
    /// or the NTSTATUS of a failed call if a guard was produced).
    pub fn status(&self) -> NtStatus {
        self.status
    }

    /// True iff both privileges were assigned (status == `STATUS_SUCCESS`).
    pub fn all_assigned(&self) -> bool {
        self.status == STATUS_SUCCESS
    }

    /// Explicitly restores the previous enabled/disabled state and closes the
    /// token. Returns the restore NTSTATUS. Calling this consumes the guard;
    /// on a failure, `Drop` makes one final best-effort restore attempt.
    pub fn restore(mut self) -> NtStatus {
        let status = self.restore_now();
        self.restored = status == STATUS_SUCCESS;
        status
    }

    fn restore_now(&self) -> NtStatus {
        let mut buffer = TokenPrivilegesBuffer::default();
        for (index, previous) in self.previous.iter().enumerate() {
            if let Some(was_enabled) = previous {
                let slot = buffer.privilege_count as usize;
                buffer.privileges[slot] = LuidAndAttributes {
                    luid: CLEANUP_PRIVILEGES[index],
                    attributes: if *was_enabled {
                        SE_PRIVILEGE_ENABLED
                    } else {
                        // Disable instead of SE_PRIVILEGE_REMOVED: REMOVED is
                        // irreversible for this token and cannot be restored.
                        0
                    },
                };
                buffer.privilege_count += 1;
            }
        }
        if buffer.privilege_count == 0 {
            return STATUS_SUCCESS;
        }
        let length = 4 + 12 * buffer.privilege_count;
        // SAFETY: buffer holds `privilege_count` valid LUID_AND_ATTRIBUTES
        // entries (at most 2), length matches, and the token handle is live.
        unsafe {
            NtAdjustPrivilegesToken(
                self.token.0,
                0,
                (&mut buffer as *mut TokenPrivilegesBuffer).cast(),
                length,
                ptr::null_mut(),
                ptr::null_mut(),
            )
        }
    }
}

impl Drop for PrivilegeGuard {
    fn drop(&mut self) {
        if !self.restored {
            // Best-effort restore; Drop cannot report an error.
            let _ = self.restore_now();
            self.restored = true;
        }
    }
}

/// Reads which of `CLEANUP_PRIVILEGES` are present and enabled in the token.
///
/// Uses `GetTokenInformation(TokenPrivileges)` and parses the variable-sized
/// `TOKEN_PRIVILEGES` buffer (count followed by `LUID_AND_ATTRIBUTES`).
fn query_cleanup_privilege_state(token: &OwnedHandle) -> Result<[Option<bool>; 2], NtStatus> {
    let mut needed = 0u32;
    // First call obtains the required byte count (NULL buffer).
    // SAFETY: token is live; NULL/0 is the documented size query.
    let ok = unsafe {
        GetTokenInformation(
            token.0,
            TOKEN_PRIVILEGES_CLASS,
            ptr::null_mut(),
            0,
            &mut needed,
        )
    };
    if ok == 0 {
        let error = last_error();
        if error.code() != ERROR_INSUFFICIENT_BUFFER {
            return Err(ntstatus_from_win32(error.code()));
        }
    }
    if needed == 0 {
        return Err(STATUS_UNSUCCESSFUL);
    }

    let mut words = vec![0u32; (needed as usize).div_ceil(4)];
    // SAFETY: words is large enough for `needed` bytes; the API writes at most
    // `needed` bytes and sets the actual length in `needed`.
    let ok = unsafe {
        GetTokenInformation(
            token.0,
            TOKEN_PRIVILEGES_CLASS,
            words.as_mut_ptr().cast(),
            (words.len() * size_of::<u32>()) as u32,
            &mut needed,
        )
    };
    if ok == 0 {
        return Err(ntstatus_from_win32(last_error().code()));
    }

    let count = words[0] as usize;
    let mut result: [Option<bool>; 2] = [None; 2];
    for index in 0..count {
        let base = 1 + index * 3;
        if base + 2 >= words.len() {
            return Err(STATUS_UNSUCCESSFUL);
        }
        let luid = Luid {
            low_part: words[base],
            high_part: words[base + 1] as i32,
        };
        let attributes = words[base + 2];
        for (slot, wanted) in CLEANUP_PRIVILEGES.iter().enumerate() {
            if luid.low_part == wanted.low_part && luid.high_part == wanted.high_part {
                result[slot] = Some(attributes & SE_PRIVILEGE_ENABLED != 0);
            }
        }
    }
    Ok(result)
}

/// Opens the current process token, records the previous state of
/// `SeProfileSingleProcessPrivilege` and `SeIncreaseQuotaPrivilege`, then
/// enables both — exactly the pair `_app_memoryclean` requests.
///
/// Returns `Err(NTSTATUS)` if the token cannot be opened/adjusted or the
/// privilege list cannot be queried. `STATUS_NOT_ALL_ASSIGNED` is not an
/// error: the guard is returned with `status() == STATUS_NOT_ALL_ASSIGNED`,
/// `all_assigned() == false`, and any granted privileges are still restored on
/// drop. On drop the previous enabled/disabled state is restored
/// (`SE_PRIVILEGE_ENABLED` / zero attributes for disabled).
///
/// Side effects: enables privileges in the current process token. Not called
/// by tests.
pub fn enable_cleanup_privileges() -> Result<PrivilegeGuard, NtStatus> {
    let mut raw_token: Handle = ptr::null_mut();
    // SAFETY: pseudo-handle of this process; raw_token is a valid out pointer.
    let status = unsafe {
        NtOpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &mut raw_token,
        )
    };
    if !nt_success(status) {
        return Err(status);
    }
    let Some(token) = OwnedHandle::new(raw_token) else {
        return Err(STATUS_INVALID_HANDLE);
    };

    let previous = query_cleanup_privilege_state(&token)?;

    let mut buffer = TokenPrivilegesBuffer::default();
    buffer.privilege_count = CLEANUP_PRIVILEGES.len() as u32;
    for (slot, luid) in CLEANUP_PRIVILEGES.iter().enumerate() {
        buffer.privileges[slot] = LuidAndAttributes {
            luid: *luid,
            attributes: SE_PRIVILEGE_ENABLED,
        };
    }
    let length = 4 + 12 * buffer.privilege_count;
    // SAFETY: buffer holds two valid entries, length matches, token is live.
    let status = unsafe {
        NtAdjustPrivilegesToken(
            token.0,
            0,
            (&mut buffer as *mut TokenPrivilegesBuffer).cast(),
            length,
            ptr::null_mut(),
            ptr::null_mut(),
        )
    };
    if status != STATUS_SUCCESS && status != STATUS_NOT_ALL_ASSIGNED {
        return Err(status);
    }

    Ok(PrivilegeGuard {
        token,
        previous,
        status,
        restored: false,
    })
}

// ---------------------------------------------------------------------------
// 5. Volume cache reset (0x80): path normalization and the Windows calls.
// ---------------------------------------------------------------------------

/// Normalizes a volume path returned by `FindFirstVolumeW` for `CreateFileW`.
///
/// `FindFirstVolumeW` returns `\\?\Volume{GUID}\` (with a trailing backslash),
/// but `CreateFileW` opens the volume itself only for
/// `\\?\Volume{GUID}` (without it). Only the exact GUID-volume root form is
/// shortened: drive paths (`C:\`, `\\?\C:\`) and subdirectories are returned
/// unchanged.
pub fn normalize_volume_path(path: &str) -> &str {
    const PREFIX: &str = r"\\?\Volume{";
    if let Some(without_trailing) = path.strip_suffix('\\') {
        if let Some(rest) = without_trailing.strip_prefix(PREFIX) {
            if rest.len() > 1 && rest.ends_with('}') && !rest.contains('\\') {
                return without_trailing;
            }
        }
    }
    path
}

/// Encodes a path as a NUL-terminated UTF-16 buffer for `*W` APIs.
pub fn wide_with_nul(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

pub(crate) struct SystemModule(Handle);

impl SystemModule {
    #[cfg(feature = "gui")]
    pub(crate) fn common_controls() -> Option<Self> {
        Self::load("comctl32.dll")
    }

    fn load(name: &str) -> Option<Self> {
        const LOAD_LIBRARY_SEARCH_SYSTEM32: u32 = 0x800;
        let name = wide_with_nul(name);
        // SAFETY: name is a NUL-terminated library name and the search is
        // limited to the system directory. Success gives us one module ref.
        let module = unsafe {
            LoadLibraryExW(name.as_ptr(), ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32)
        };
        if module.is_null() { None } else { Some(Self(module)) }
    }

    pub(crate) fn symbol(&self, name: &CStr) -> Option<ProcAddress> {
        // SAFETY: self owns a live module reference and name is NUL-terminated.
        unsafe { GetProcAddress(self.0, name.as_ptr()) }
    }
}

impl Drop for SystemModule {
    fn drop(&mut self) {
        // SAFETY: release the module reference acquired by load.
        unsafe { FreeLibrary(self.0) };
    }
}

/// Resolve the same roaming folder as the C profile reader. Load the shell
/// only for the legacy roaming fallback so `--status` stays on its current
/// import and execution path.
pub(crate) fn roaming_appdata() -> Option<PathBuf> {
    #[repr(C)]
    struct Guid(u32, u16, u16, [u8; 8]);

    const ROAMING_APPDATA: Guid =
        Guid(0x3eb685db, 0x65f9, 0x4cf6, [0xa0, 0x3a, 0xe3, 0xef, 0x65, 0x72, 0x9f, 0x3d]);
    const KF_FLAG_DONT_VERIFY: u32 = 0x4000;
    type GetKnownFolder = unsafe extern "system" fn(*const Guid, u32, Handle, *mut *mut u16) -> i32;
    type FreeTaskMemory = unsafe extern "system" fn(*mut c_void);

    let shell = SystemModule::load("shell32.dll")?;
    let ole = SystemModule::load("ole32.dll")?;
    // SAFETY: these are the documented signatures of the named exports.
    // Both modules remain loaded through the lookup and deallocation.
    let get_folder = unsafe {
        std::mem::transmute::<ProcAddress, GetKnownFolder>(shell.symbol(c"SHGetKnownFolderPath")?)
    };
    let free_memory = unsafe {
        std::mem::transmute::<ProcAddress, FreeTaskMemory>(ole.symbol(c"CoTaskMemFree")?)
    };
    let mut buffer = ptr::null_mut();
    // SAFETY: the GUID and out pointer are valid; a null token selects the
    // current user. The API returns a task-allocated, NUL-terminated path on success.
    let status = unsafe { get_folder(&ROAMING_APPDATA, KF_FLAG_DONT_VERIFY, ptr::null_mut(), &mut buffer) };
    let path = if status >= 0 && !buffer.is_null() {
        // SAFETY: the API owns and terminates this buffer until free_memory.
        let mut length = 0;
        unsafe {
            while *buffer.add(length) != 0 {
                length += 1;
            }
            Some(PathBuf::from(OsString::from_wide(std::slice::from_raw_parts(buffer, length))))
        }
    } else {
        None
    };
    // SAFETY: free any path returned by the API, including after an error.
    // CoTaskMemFree accepts a null pointer.
    unsafe { free_memory(buffer.cast()) };
    path.filter(|path| path.is_absolute())
}

// Decode the entire file. GetPrivateProfileSectionW would discard comments,
// line endings and any sections outside [memreduct].
pub(crate) fn decode_legacy_ansi(bytes: &[u8]) -> Option<String> {
    const MB_ERR_INVALID_CHARS: u32 = 8;
    const LOCALE_SYSTEM_DEFAULT: u32 = 0x0800;
    const LOCALE_ANSI_CODEPAGE_AS_NUMBER: u32 = 0x2000_1004;
    if bytes.contains(&0) {
        return None;
    }
    let length = i32::try_from(bytes.len()).ok()?;
    // The executable opts into UTF-8 ACP. An unmarked legacy C file
    // instead uses the ANSI code page of the installed system locale.
    let mut code_page = 0u32;
    // SAFETY: LOCALE_RETURN_NUMBER needs a DWORD with room for two WCHARs.
    if unsafe {
        GetLocaleInfoW(LOCALE_SYSTEM_DEFAULT, LOCALE_ANSI_CODEPAGE_AS_NUMBER,
            (&mut code_page as *mut u32).cast(), 2)
    } != 2 || code_page == 0 {
        return None;
    }
    // SAFETY: source is readable for length bytes. A null destination with
    // zero capacity is the documented size query. Strict flags reject
    // invalid byte sequences instead of replacing their characters.
    let required = unsafe {
        MultiByteToWideChar(code_page, MB_ERR_INVALID_CHARS, bytes.as_ptr(), length, ptr::null_mut(), 0)
    };
    if required <= 0 {
        return None;
    }
    let mut units = vec![0; required as usize];
    // SAFETY: the source is unchanged and target has the queried capacity.
    let written = unsafe {
        MultiByteToWideChar(code_page, MB_ERR_INVALID_CHARS, bytes.as_ptr(), length, units.as_mut_ptr(), required)
    };
    if written != required {
        return None;
    }
    String::from_utf16(&units).ok()
}

/// Result of one `FindFirstVolumeW`/`FindNextVolumeW` enumeration.
///
/// Failures are kept separately: `open_failures` (CreateFileW),
/// `flush_failures` (`NtFlushBuffersFile`), `enumeration_error`
/// (`FindFirstVolumeW`/`FindNextVolumeW`). `first_error` is the first
/// open/flush NTSTATUS, matching C's "first error wins". `status()` mirrors
/// the aggregate C return value: first volume error, else enumeration error,
/// else `STATUS_SUCCESS`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct VolumeFlushReport {
    pub volumes_seen: u32,
    pub volumes_opened: u32,
    pub volumes_flushed: u32,
    pub open_failures: u32,
    pub flush_failures: u32,
    pub first_error: Option<NtStatus>,
    pub enumeration_error: Option<Win32Error>,
}

impl VolumeFlushReport {
    /// The first volume open/flush error wins over an enumeration error.
    /// A failed Win32 call with no last-error code yields `STATUS_UNSUCCESSFUL`.
    pub fn status(&self) -> NtStatus {
        if let Some(error) = self.first_error {
            error
        } else if let Some(error) = self.enumeration_error {
            volume_error_status(error)
        } else {
            STATUS_SUCCESS
        }
    }
}

// Only called after a volume API explicitly failed. A missing last-error
// code cannot turn that failure into a successful region.
fn volume_error_status(error: Win32Error) -> NtStatus {
    match error.code() {
        ERROR_SUCCESS => STATUS_UNSUCCESSFUL,
        code => ntstatus_from_win32(code),
    }
}

fn record_first_error(report: &mut VolumeFlushReport, status: NtStatus) {
    if !nt_success(status) && report.first_error.is_none() {
        report.first_error = Some(status);
    }
}

fn flush_enumerated_volumes<V>(
    mut next_volume: impl FnMut() -> Option<Result<String, Win32Error>>,
    mut open: impl FnMut(&str) -> Result<V, Win32Error>,
    mut flush: impl FnMut(&V) -> NtStatus,
) -> VolumeFlushReport {
    let mut report = VolumeFlushReport::default();
    while let Some(path) = next_volume() {
        let path = match path {
            Ok(path) => path,
            Err(error) => {
                report.enumeration_error = Some(error);
                break;
            }
        };
        report.volumes_seen += 1;
        let volume = match open(normalize_volume_path(&path)) {
            Ok(volume) => volume,
            Err(error) => {
                report.open_failures += 1;
                record_first_error(&mut report, volume_error_status(error));
                continue;
            }
        };
        report.volumes_opened += 1;
        let status = flush(&volume);
        if nt_success(status) {
            report.volumes_flushed += 1;
        } else {
            report.flush_failures += 1;
            record_first_error(&mut report, status);
        }
    }
    report
}

/// Mirrors `_app_flushvolumecache`: enumerates volumes with `FindFirstVolumeW`
/// /`FindNextVolumeW`, opens each normalized GUID path with `CreateFileW`
/// (`FILE_WRITE_DATA | SYNCHRONIZE`, `FILE_SHARE_READ | FILE_SHARE_WRITE`,
/// `OPEN_EXISTING`, `FILE_ATTRIBUTE_NORMAL`), flushes it with
/// `NtFlushBuffersFile` (as `_r_fs_flushfile` does) and closes the handle via
/// RAII. The volume search handle is closed with `FindVolumeClose`.
///
/// Every enumerated local volume is considered, including volumes without a
/// drive letter. Inaccessible, read-only and disconnected volumes are
/// recorded as open or flush failures and processing continues with the next
/// GUID. Enumeration failure ends the scan and preserves earlier outcomes.
///
/// Side effects: this is the real 0x80 operation and may fail without
/// elevation. Tests exercise the scan with simulated operations.
pub fn flush_volume_caches() -> VolumeFlushReport {
    let mut buffer = [0u16; MAX_PATH];
    let mut find: Option<FindVolumeHandle> = None;
    let next_volume = || {
        if let Some(find) = &find {
            // SAFETY: find is a live FindFirstVolumeW handle and buffer is writable.
            if unsafe { FindNextVolumeW(find.0, buffer.as_mut_ptr(), buffer.len() as u32) } == 0 {
                let error = last_error();
                return (error.code() != ERROR_NO_MORE_FILES).then_some(Err(error));
            }
        } else {
            // SAFETY: buffer is a valid writable MAX_PATH UTF-16 buffer.
            let raw = unsafe { FindFirstVolumeW(buffer.as_mut_ptr(), buffer.len() as u32) };
            if raw == INVALID_HANDLE_VALUE {
                return Some(Err(last_error()));
            }
            find = Some(FindVolumeHandle(raw));
        }
        let end = buffer.iter().position(|&unit| unit == 0).unwrap_or(buffer.len());
        Some(Ok(String::from_utf16_lossy(&buffer[..end])))
    };

    flush_enumerated_volumes(next_volume, open_volume_for_flush, flush_open_volume)
}

fn open_volume_for_flush(path: &str) -> Result<OwnedHandle, Win32Error> {
    let wide = wide_with_nul(path);
    // SAFETY: wide is NUL-terminated and the flags are valid for CreateFileW.
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            FILE_WRITE_DATA | SYNCHRONIZE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            ptr::null_mut(),
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        Err(last_error())
    } else {
        OwnedHandle::new(handle).ok_or(Win32Error(ERROR_INVALID_HANDLE))
    }
}

fn flush_open_volume(volume: &OwnedHandle) -> NtStatus {
    let mut iosb = IoStatusBlock::default();
    // SAFETY: volume is live and was opened with synchronous access.
    // iosb is a valid IO_STATUS_BLOCK out pointer for the synchronous call.
    unsafe { NtFlushBuffersFile(volume.0, &mut iosb) }
}

// ---------------------------------------------------------------------------
// Console output adapter for the GUI-subsystem CLI.
// ---------------------------------------------------------------------------
//
// C is linked as a Windows GUI subsystem executable yet still serves the CLI:
// when a standard handle is missing it attaches to the parent console and
// opens `CONOUT$` (`src/main.c:2821-2860`). The Rust binary uses the same
// subsystem, so it needs the same fallback; inherited handles (including
// redirected pipes/files) keep priority. Console handles are written as UTF-16
// with `WriteConsoleW`, as in C's `_app_cli_write`. Non-console streams use
// Rust's stdout/stderr so pipes and files receive the normal UTF-8 bytes.

static ATTACH_ATTEMPTED: AtomicBool = AtomicBool::new(false);
static PARENT_CONSOLE: AtomicPtr<c_void> = AtomicPtr::new(ptr::null_mut());

/// One-time lazy parent-console lookup, like C `_app_cli_getparentconsole`.
fn parent_console() -> Handle {
    if !ATTACH_ATTEMPTED.swap(true, Ordering::SeqCst) {
        // SAFETY: AttachConsole has no memory preconditions. Failure simply
        // leaves the process without a parent console.
        if unsafe { AttachConsole(ATTACH_PARENT_PROCESS) } != 0 {
            let name = wide_with_nul("CONOUT$");
            // SAFETY: `name` is a live NUL-terminated UTF-16 string; all other
            // arguments match the CreateFileW signature.
            let handle = unsafe {
                CreateFileW(
                    name.as_ptr(),
                    GENERIC_READ | GENERIC_WRITE,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    ptr::null_mut(),
                    OPEN_EXISTING,
                    0,
                    ptr::null_mut(),
                )
            };
            if !handle.is_null() && handle != INVALID_HANDLE_VALUE {
                PARENT_CONSOLE.store(handle, Ordering::SeqCst);
            }
        }
    }
    PARENT_CONSOLE.load(Ordering::SeqCst)
}

/// Standard output/error handle adapter for the CLI host.
///
/// Implements [`std::io::Write`]; [`crate::output::emit`] uses it as the
/// binary's stdout/stderr sink. The adapter intentionally never closes an
/// inherited handle or the process-lifetime `CONOUT$` handle (C keeps both
/// until process exit as well).
pub struct ConsoleStream {
    handle: Handle,
    is_console: bool,
    std_id: u32,
}

impl ConsoleStream {
    /// Adapter for `STD_OUTPUT_HANDLE`.
    #[must_use]
    pub fn stdout() -> Self {
        Self::open(STD_OUTPUT_HANDLE_ID)
    }

    /// Adapter for `STD_ERROR_HANDLE`.
    #[must_use]
    pub fn stderr() -> Self {
        Self::open(STD_ERROR_HANDLE_ID)
    }

    fn open(std_id: u32) -> Self {
        // SAFETY: GetStdHandle has no preconditions; null/invalid results are
        // checked explicitly, as in C `_app_cli_openstream`.
        let mut handle = unsafe { GetStdHandle(std_id) };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            handle = parent_console();
        }
        let mut mode = 0u32;
        // SAFETY: `handle` is live (or null, checked first) and `mode` is a
        // valid out-pointer. GetConsoleMode fails cleanly for pipes/files.
        let is_console = !handle.is_null()
            && handle != INVALID_HANDLE_VALUE
            && unsafe { GetConsoleMode(handle, &mut mode) } != 0;
        Self { handle, is_console, std_id }
    }

    fn has_valid_handle(&self) -> bool {
        !self.handle.is_null() && self.handle != INVALID_HANDLE_VALUE
    }
}

impl IoWrite for ConsoleStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if !self.has_valid_handle() {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "no standard handle and no attached parent console",
            ));
        }

        if self.is_console {
            // `output::write_text` always passes the complete bytes of a Rust
            // String, so the buffer is valid UTF-8.
            let text = std::str::from_utf8(buf).map_err(|error| {
                io::Error::new(io::ErrorKind::InvalidData, error)
            })?;
            let wide: Vec<u16> = text.encode_utf16().collect();
            let mut start = 0usize;
            while start < wide.len() {
                let len = console_chunk_len(&wide, start);
                let mut written = 0u32;
                // SAFETY: `wide[start..]` is live for the call, `len` is a
                // whole number of UTF-16 code units, and `written` is a valid
                // out-pointer. The chunk never starts/ends inside a surrogate
                // pair (see console_chunk_len).
                let ok = unsafe {
                    WriteConsoleW(
                        self.handle,
                        wide[start..].as_ptr().cast(),
                        len as u32,
                        &mut written,
                        ptr::null_mut(),
                    )
                };
                if ok == 0 {
                    return Err(io::Error::last_os_error());
                }
                if written == 0 {
                    return Err(io::Error::from(io::ErrorKind::WriteZero));
                }
                start += written as usize;
            }
            Ok(buf.len())
        } else {
            if self.std_id == STD_ERROR_HANDLE_ID {
                io::stderr().write(buf)
            } else {
                io::stdout().write(buf)
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.is_console || !self.has_valid_handle() {
            Ok(())
        } else if self.std_id == STD_ERROR_HANDLE_ID {
            io::stderr().flush()
        } else {
            io::stdout().flush()
        }
    }
}

/// Length of the next console chunk, keeping a UTF-16 surrogate pair together.
fn console_chunk_len(wide: &[u16], start: usize) -> usize {
    let remaining = wide.len() - start;
    let mut len = remaining.min(0x4000);
    if len < remaining && len > 0 && (0xD800..=0xDBFF).contains(&wide[start + len - 1]) {
        len -= 1;
    }
    len
}

// ---------------------------------------------------------------------------
// Unit tests: no mutating system call is executed here.
// ---------------------------------------------------------------------------

#[cfg(all(test, target_pointer_width = "64"))]
mod tests {
    use super::*;
    use std::mem::{align_of, offset_of};

    /// One synthetic `SystemPageFileInformation` per tuple:
    /// `(TotalSize, TotalInUse, NextEntryOffset)`, all in pages/bytes.
    fn pagefile_test_buffer(entries: &[(u32, u32, u32)]) -> Vec<u8> {
        let entry_size = size_of::<SystemPageFileInformation>();
        let mut buffer = vec![0u8; entry_size * entries.len()];
        for (index, &(total_size, total_in_use, next_entry_offset)) in entries.iter().enumerate() {
            let offset = index * entry_size;
            // SAFETY: the vector has entry_size bytes per tuple and offsets
            // 0/4/8..12 are inside the first 16 bytes of each entry.
            unsafe {
                std::ptr::write_unaligned(
                    buffer.as_mut_ptr().add(offset).cast::<u32>(),
                    next_entry_offset,
                );
                std::ptr::write_unaligned(
                    buffer.as_mut_ptr().add(offset + 4).cast::<u32>(),
                    total_size,
                );
                std::ptr::write_unaligned(
                    buffer.as_mut_ptr().add(offset + 8).cast::<u32>(),
                    total_in_use,
                );
            }
        }
        buffer
    }

    #[test]
    fn console_chunk_never_splits_a_surrogate_pair() {
        let mut wide: Vec<u16> = "a".repeat(0x3FFF).encode_utf16().collect();
        wide.push(0xD83D);
        wide.push(0xDE00);
        assert_eq!(console_chunk_len(&wide, 0), 0x3FFF);
        assert_eq!(console_chunk_len(&wide, 0x3FFF), 2);

        let short: Vec<u16> = "hello".encode_utf16().collect();
        assert_eq!(console_chunk_len(&short, 0), short.len());
    }

    #[test]
    fn memory_status_ex_layout_x64() {
        assert_eq!(size_of::<MemoryStatusEx>(), 64);
        assert_eq!(align_of::<MemoryStatusEx>(), 8);
        assert_eq!(offset_of!(MemoryStatusEx, length), 0);
        assert_eq!(offset_of!(MemoryStatusEx, memory_load), 4);
        assert_eq!(offset_of!(MemoryStatusEx, total_phys), 8);
        assert_eq!(offset_of!(MemoryStatusEx, avail_phys), 16);
        assert_eq!(offset_of!(MemoryStatusEx, total_pagefile), 24);
        assert_eq!(offset_of!(MemoryStatusEx, avail_pagefile), 32);
        assert_eq!(offset_of!(MemoryStatusEx, total_virtual), 40);
        assert_eq!(offset_of!(MemoryStatusEx, avail_virtual), 48);
        assert_eq!(offset_of!(MemoryStatusEx, avail_extended_virtual), 56);
    }

    #[test]
    fn system_file_cache_information_layout_x64() {
        assert_eq!(size_of::<SystemFileCacheInformation>(), 64);
        assert_eq!(align_of::<SystemFileCacheInformation>(), 8);
        assert_eq!(offset_of!(SystemFileCacheInformation, current_size), 0);
        assert_eq!(offset_of!(SystemFileCacheInformation, peak_size), 8);
        assert_eq!(offset_of!(SystemFileCacheInformation, page_fault_count), 16);
        assert_eq!(offset_of!(SystemFileCacheInformation, minimum_working_set), 24);
        assert_eq!(offset_of!(SystemFileCacheInformation, maximum_working_set), 32);
        assert_eq!(
            offset_of!(
                SystemFileCacheInformation,
                current_size_including_transition_in_pages
            ),
            40
        );
        assert_eq!(
            offset_of!(
                SystemFileCacheInformation,
                peak_size_including_transition_in_pages
            ),
            48
        );
        assert_eq!(
            offset_of!(SystemFileCacheInformation, transition_repurpose_count),
            56
        );
        assert_eq!(offset_of!(SystemFileCacheInformation, flags), 60);
    }

    #[test]
    fn system_page_file_information_layout_x64() {
        assert_eq!(size_of::<UnicodeString>(), 16);
        assert_eq!(align_of::<UnicodeString>(), 8);
        assert_eq!(offset_of!(UnicodeString, length), 0);
        assert_eq!(offset_of!(UnicodeString, maximum_length), 2);
        assert_eq!(offset_of!(UnicodeString, buffer), 8);

        assert_eq!(size_of::<SystemPageFileInformation>(), 32);
        assert_eq!(align_of::<SystemPageFileInformation>(), 8);
        assert_eq!(offset_of!(SystemPageFileInformation, next_entry_offset), 0);
        assert_eq!(offset_of!(SystemPageFileInformation, total_size), 4);
        assert_eq!(offset_of!(SystemPageFileInformation, total_in_use), 8);
        assert_eq!(offset_of!(SystemPageFileInformation, peak_usage), 12);
        assert_eq!(offset_of!(SystemPageFileInformation, page_file_name), 16);
        assert_eq!(
            offset_of!(
                SystemPageFileInformation,
                page_file_name.buffer
            ),
            24
        );
    }

    #[test]
    fn system_basic_information_layout_x64() {
        assert_eq!(size_of::<SystemBasicInformation>(), 64);
        assert_eq!(align_of::<SystemBasicInformation>(), 8);
        assert_eq!(offset_of!(SystemBasicInformation, reserved), 0);
        assert_eq!(offset_of!(SystemBasicInformation, timer_resolution), 4);
        assert_eq!(offset_of!(SystemBasicInformation, page_size), 8);
        assert_eq!(offset_of!(SystemBasicInformation, number_of_physical_pages), 12);
        assert_eq!(offset_of!(SystemBasicInformation, lowest_physical_page_number), 16);
        assert_eq!(offset_of!(SystemBasicInformation, highest_physical_page_number), 20);
        assert_eq!(offset_of!(SystemBasicInformation, allocation_granularity), 24);
        assert_eq!(offset_of!(SystemBasicInformation, minimum_user_mode_address), 32);
        assert_eq!(offset_of!(SystemBasicInformation, maximum_user_mode_address), 40);
        assert_eq!(
            offset_of!(SystemBasicInformation, active_processors_affinity_mask),
            48
        );
        assert_eq!(offset_of!(SystemBasicInformation, number_of_processors), 56);
    }

    #[test]
    fn system_performance_information_layout_x64() {
        assert_eq!(size_of::<SystemPerformanceInformation>(), 376);
        assert_eq!(align_of::<SystemPerformanceInformation>(), 8);
        assert_eq!(offset_of!(SystemPerformanceInformation, idle_process_time), 0);
        assert_eq!(offset_of!(SystemPerformanceInformation, io_read_transfer_count), 8);
        assert_eq!(offset_of!(SystemPerformanceInformation, io_write_transfer_count), 16);
        assert_eq!(offset_of!(SystemPerformanceInformation, io_other_transfer_count), 24);
        assert_eq!(offset_of!(SystemPerformanceInformation, io_read_operation_count), 32);
        assert_eq!(offset_of!(SystemPerformanceInformation, io_write_operation_count), 36);
        assert_eq!(offset_of!(SystemPerformanceInformation, io_other_operation_count), 40);
        assert_eq!(offset_of!(SystemPerformanceInformation, available_pages), 44);
        assert_eq!(offset_of!(SystemPerformanceInformation, committed_pages), 48);
        assert_eq!(offset_of!(SystemPerformanceInformation, commit_limit), 52);
        assert_eq!(offset_of!(SystemPerformanceInformation, peak_commitment), 56);
        assert_eq!(offset_of!(SystemPerformanceInformation, resident_system_driver_page), 172);
        assert_eq!(offset_of!(SystemPerformanceInformation, cc_fast_read_no_wait), 176);
        assert_eq!(offset_of!(SystemPerformanceInformation, system_calls), 308);
        assert_eq!(offset_of!(SystemPerformanceInformation, cc_total_dirty_pages), 312);
        assert_eq!(offset_of!(SystemPerformanceInformation, cc_dirty_page_threshold), 320);
        assert_eq!(
            offset_of!(SystemPerformanceInformation, resident_available_pages),
            328
        );
        assert_eq!(offset_of!(SystemPerformanceInformation, shared_committed_pages), 336);
        assert_eq!(offset_of!(SystemPerformanceInformation, mdl_pages_allocated), 344);
        assert_eq!(
            offset_of!(SystemPerformanceInformation, pfn_database_committed_pages),
            352
        );
        assert_eq!(
            offset_of!(
                SystemPerformanceInformation,
                system_page_table_committed_pages
            ),
            360
        );
        assert_eq!(
            offset_of!(SystemPerformanceInformation, contiguous_pages_allocated),
            368
        );
    }

    #[test]
    fn memory_combine_layouts_x64() {
        assert_eq!(size_of::<MemoryCombineInformation>(), 16);
        assert_eq!(align_of::<MemoryCombineInformation>(), 8);
        assert_eq!(offset_of!(MemoryCombineInformation, handle), 0);
        assert_eq!(offset_of!(MemoryCombineInformation, pages_combined), 8);

        assert_eq!(size_of::<MemoryCombineInformationEx>(), 24);
        assert_eq!(align_of::<MemoryCombineInformationEx>(), 8);
        assert_eq!(offset_of!(MemoryCombineInformationEx, handle), 0);
        assert_eq!(offset_of!(MemoryCombineInformationEx, pages_combined), 8);
        assert_eq!(offset_of!(MemoryCombineInformationEx, flags), 16);

        assert_eq!(size_of::<MemoryCombineInformationEx2>(), 32);
        assert_eq!(align_of::<MemoryCombineInformationEx2>(), 8);
        assert_eq!(offset_of!(MemoryCombineInformationEx2, process_handle), 24);
    }

    #[test]
    fn token_and_privilege_layouts_x64() {
        assert_eq!(size_of::<TokenElevation>(), 4);
        assert_eq!(align_of::<TokenElevation>(), 4);
        assert_eq!(offset_of!(TokenElevation, token_is_elevated), 0);

        assert_eq!(size_of::<Luid>(), 8);
        assert_eq!(align_of::<Luid>(), 4);
        assert_eq!(offset_of!(Luid, low_part), 0);
        assert_eq!(offset_of!(Luid, high_part), 4);

        assert_eq!(size_of::<LuidAndAttributes>(), 12);
        assert_eq!(align_of::<LuidAndAttributes>(), 4);
        assert_eq!(offset_of!(LuidAndAttributes, luid), 0);
        assert_eq!(offset_of!(LuidAndAttributes, attributes), 8);

        assert_eq!(size_of::<TokenPrivileges>(), 16);
        assert_eq!(align_of::<TokenPrivileges>(), 4);
        assert_eq!(offset_of!(TokenPrivileges, privilege_count), 0);
        assert_eq!(offset_of!(TokenPrivileges, privileges), 4);

        assert_eq!(size_of::<TokenPrivilegesBuffer>(), 28);
        assert_eq!(offset_of!(TokenPrivilegesBuffer, privilege_count), 0);
        assert_eq!(offset_of!(TokenPrivilegesBuffer, privileges), 4);
    }

    #[test]
    fn io_status_block_layout_x64() {
        assert_eq!(size_of::<IoStatusBlock>(), 16);
        assert_eq!(align_of::<IoStatusBlock>(), 8);
        assert_eq!(offset_of!(IoStatusBlock, status), 0);
        assert_eq!(offset_of!(IoStatusBlock, information), 8);
    }

    #[test]
    fn os_version_info_ex_layout_x64() {
        assert_eq!(size_of::<OsVersionInfoExW>(), 284);
        assert_eq!(align_of::<OsVersionInfoExW>(), 4);
        assert_eq!(offset_of!(OsVersionInfoExW, os_version_info_size), 0);
        assert_eq!(offset_of!(OsVersionInfoExW, major_version), 4);
        assert_eq!(offset_of!(OsVersionInfoExW, minor_version), 8);
        assert_eq!(offset_of!(OsVersionInfoExW, build_number), 12);
        assert_eq!(offset_of!(OsVersionInfoExW, platform_id), 16);
        assert_eq!(offset_of!(OsVersionInfoExW, csd_version), 20);
        assert_eq!(offset_of!(OsVersionInfoExW, service_pack_major), 276);
        assert_eq!(offset_of!(OsVersionInfoExW, service_pack_minor), 278);
        assert_eq!(offset_of!(OsVersionInfoExW, suite_mask), 280);
        assert_eq!(offset_of!(OsVersionInfoExW, product_type), 282);
        assert_eq!(offset_of!(OsVersionInfoExW, reserved), 283);
    }

    #[test]
    fn windows_version_thresholds_match_c_gates() {
        let version = |major, minor| WindowsVersion {
            major,
            minor,
            build: 0,
        };

        // WINDOWS_8_1 = 6.3; WINDOWS_10 = 10.0 (6.4 is mapped to 10.0 by C).
        assert!(!version(6, 1).is_windows_8_1_or_newer()); // Windows 7
        assert!(!version(6, 2).is_windows_8_1_or_newer()); // Windows 8
        assert!(version(6, 3).is_windows_8_1_or_newer()); // Windows 8.1
        assert!(version(6, 4).is_windows_8_1_or_newer()); // early Windows 10
        assert!(version(10, 0).is_windows_8_1_or_newer());
        assert!(version(11, 0).is_windows_8_1_or_newer());

        assert!(!version(6, 1).is_windows_10_or_newer());
        assert!(!version(6, 2).is_windows_10_or_newer());
        assert!(!version(6, 3).is_windows_10_or_newer());
        assert!(version(6, 4).is_windows_10_or_newer());
        assert!(version(10, 0).is_windows_10_or_newer());
        assert!(version(10, 1).is_windows_10_or_newer());
        assert!(version(11, 0).is_windows_10_or_newer());
        // Build is not part of the gate decision.
        assert!(WindowsVersion {
            major: 10,
            minor: 0,
            build: 0,
        }
        .is_windows_10_or_newer());
    }

    #[test]
    fn windows_version_reports_current_os() {
        let version = windows_version().expect("RtlGetVersion must succeed");
        assert!(version.major > 0 && version.build > 0, "unexpected version: {version:?}");
        assert_eq!(is_windows_8_1_or_newer(), version.is_windows_8_1_or_newer());
        assert_eq!(is_windows_10_or_newer(), version.is_windows_10_or_newer());
    }

    #[test]
    fn constants_match_c_header() {
        assert_eq!(STD_OUTPUT_HANDLE_ID, 0xFFFF_FFF5);
        assert_eq!(STD_ERROR_HANDLE_ID, 0xFFFF_FFF4);

        // SYSTEM_INFORMATION_CLASS values, counted from routine/src/ntapi.h.
        assert_eq!(SYSTEM_BASIC_INFORMATION_CLASS, 0);
        assert_eq!(SYSTEM_PERFORMANCE_INFORMATION_CLASS, 2);
        assert_eq!(SYSTEM_PAGE_FILE_INFORMATION, 18);
        assert_eq!(SYSTEM_FILE_CACHE_INFORMATION, 21);
        assert_eq!(SYSTEM_MEMORY_LIST_INFORMATION, 80);
        assert_eq!(SYSTEM_FILE_CACHE_INFORMATION_EX, 81);
        assert_eq!(SYSTEM_COMBINE_PHYSICAL_MEMORY_INFORMATION, 130);
        assert_eq!(SYSTEM_REGISTRY_RECONCILIATION_INFORMATION, 155);

        // SYSTEM_MEMORY_LIST_COMMAND values and 4-byte enum size.
        assert_eq!(size_of::<SystemMemoryListCommand>(), 4);
        assert_eq!(SystemMemoryListCommand::MemoryCaptureAccessedBits.raw(), 0);
        assert_eq!(
            SystemMemoryListCommand::MemoryCaptureAndResetAccessedBits.raw(),
            1
        );
        assert_eq!(SystemMemoryListCommand::MemoryEmptyWorkingSets.raw(), 2);
        assert_eq!(SystemMemoryListCommand::MemoryFlushModifiedList.raw(), 3);
        assert_eq!(SystemMemoryListCommand::MemoryPurgeStandbyList.raw(), 4);
        assert_eq!(
            SystemMemoryListCommand::MemoryPurgeLowPriorityStandbyList.raw(),
            5
        );
        assert_eq!(SystemMemoryListCommand::MemoryCommandMax.raw(), 6);

        // Privileges and token classes from ntapi.h / the SDK.
        assert_eq!(SE_PROF_SINGLE_PROCESS_PRIVILEGE, 13);
        assert_eq!(SE_INCREASE_QUOTA_PRIVILEGE, 5);
        assert_eq!(CLEANUP_PRIVILEGES[0].low_part, 13);
        assert_eq!(CLEANUP_PRIVILEGES[0].high_part, 0);
        assert_eq!(CLEANUP_PRIVILEGES[1].low_part, 5);
        assert_eq!(CLEANUP_PRIVILEGES[1].high_part, 0);
        assert_eq!(SE_PRIVILEGE_ENABLED, 0x2);
        assert_eq!(SE_PRIVILEGE_REMOVED, 0x4);
        assert_eq!(TOKEN_ELEVATION_CLASS, 20);
        assert_eq!(TOKEN_PRIVILEGES_CLASS, 3);
        assert_eq!(TOKEN_QUERY, 0x8);
        assert_eq!(TOKEN_ADJUST_PRIVILEGES, 0x20);
        assert_eq!(MEMORY_COMBINE_FLAGS_COMMON_PAGES_ONLY, 0x4);

        // CreateFileW / volume enumeration arguments from `_app_flushvolumecache`.
        assert_eq!(FILE_WRITE_DATA, 0x2);
        assert_eq!(SYNCHRONIZE, 0x0010_0000);
        assert_eq!(FILE_SHARE_READ | FILE_SHARE_WRITE, 0x3);
        assert_eq!(OPEN_EXISTING, 3);
        assert_eq!(FILE_ATTRIBUTE_NORMAL, 0x80);
        assert_eq!(MAX_PATH, 260);
        assert_eq!(ERROR_NO_MORE_FILES, 18);
    }

    #[test]
    fn ntstatus_mapping_and_success() {
        assert_eq!(ntstatus_from_win32(0), 0);
        assert_eq!(ntstatus_from_win32(ERROR_ACCESS_DENIED) as u32, 0xC007_0005);
        assert_eq!(ntstatus_from_win32(ERROR_NOT_ALL_ASSIGNED) as u32, 0xC007_0514);
        // Already-negative values are passed through unchanged (C macro).
        assert_eq!(ntstatus_from_win32(0xC000_0005) as u32, 0xC000_0005);

        assert!(nt_success(STATUS_SUCCESS));
        // C's NT_SUCCESS treats STATUS_NOT_ALL_ASSIGNED (0x107) as success.
        assert!(nt_success(STATUS_NOT_ALL_ASSIGNED));
        assert_eq!(STATUS_NOT_ALL_ASSIGNED as u32, 0x107);
        assert!(!nt_success(ntstatus_from_win32(ERROR_ACCESS_DENIED)));
        assert!(!nt_success(STATUS_INVALID_HANDLE));
    }

    #[test]
    fn volume_path_normalization_fixtures() {
        let guid = r"\\?\Volume{11111111-2222-3333-4444-555555555555}";
        let with_slash = format!("{guid}\\");
        assert_eq!(normalize_volume_path(&with_slash), guid);
        assert_eq!(normalize_volume_path(guid), guid);

        // Drive-letter, UNC, device and already-rooted paths stay intact.
        assert_eq!(normalize_volume_path(r"C:\"), r"C:\");
        assert_eq!(normalize_volume_path(r"C:"), r"C:");
        assert_eq!(normalize_volume_path(r"\\?\C:\"), r"\\?\C:\");
        assert_eq!(normalize_volume_path(r"\\.\PhysicalDrive0"), r"\\.\PhysicalDrive0");
        assert_eq!(normalize_volume_path(r"\\server\share\"), r"\\server\share\");

        // Not a GUID volume root: no stripping.
        assert_eq!(
            normalize_volume_path(r"\\?\Volume{11111111-2222-3333-4444-555555555555}\sub\"),
            r"\\?\Volume{11111111-2222-3333-4444-555555555555}\sub\"
        );
        assert_eq!(
            normalize_volume_path(r"\\?\Volume{11111111-2222-3333-4444-555555555555}\\"),
            r"\\?\Volume{11111111-2222-3333-4444-555555555555}\\"
        );
        assert_eq!(normalize_volume_path(""), "");
    }

    #[test]
    fn wide_encoding_terminates_with_nul() {
        let wide = wide_with_nul(r"C:\test");
        assert_eq!(
            wide,
            vec![b'C' as u16, b':' as u16, b'\\' as u16, b't' as u16, b'e' as u16, b's' as u16, b't' as u16, 0]
        );
        let unicode = wide_with_nul("том");
        assert_eq!(unicode.len(), 4);
        assert_eq!(*unicode.last().unwrap(), 0);
        assert!(unicode[..3].iter().all(|&unit| unit != 0));
    }

    #[test]
    fn read_only_memory_status_is_consistent() {
        let status = global_memory_status().expect("GlobalMemoryStatusEx must succeed");
        assert!(status.total_phys > 0);
        assert!(status.avail_phys <= status.total_phys);
        assert!(status.memory_load <= 100);
        assert_eq!(status.commit_limit(), status.total_pagefile);
        assert_eq!(status.available_commit(), status.avail_pagefile);
        assert_eq!(status.used_phys(), status.total_phys - status.avail_phys);
    }

    #[test]
    fn light_memory_formula_matches_c_physical_section() {
        // 16 pages of 4 KiB with half available.
        let half = LightMemory::from_pages(4096, 16, 8);
        assert_eq!(half.total_bytes, 65_536);
        assert_eq!(half.available_bytes, 32_768);
        assert_eq!(half.used_bytes, 32_768);
        assert_eq!(half.usage_percent, Some(50));

        let full = LightMemory::from_pages(4096, 16, 0);
        assert_eq!(full.used_bytes, full.total_bytes);
        assert_eq!(full.usage_percent, Some(100));

        let empty = LightMemory::from_pages(4096, 16, 16);
        assert_eq!(empty.used_bytes, 0);
        assert_eq!(empty.usage_percent, Some(0));

        // AvailablePages is an absolute page count, not "free bytes".
        let odd = LightMemory::from_pages(4096, 3, 2);
        assert_eq!(odd.total_bytes, 12_288);
        assert_eq!(odd.available_bytes, 8_192);
        assert_eq!(odd.used_bytes, 4_096);
        assert_eq!(odd.usage_percent, Some(33));

        // C uses double arithmetic and truncates; these are the values printed
        // by an MSVC probe of the identical PR_CALC_PERCENTOF expression:
        // 29/100 -> 28 (not the exact integer floor 29), 1/3 -> 33,
        // 7/10 -> 70, 999999999/1000000000 -> 99.
        assert_eq!(LightMemory::from_pages(1, 100, 71).usage_percent, Some(28));
        assert_eq!(LightMemory::from_pages(1, 3, 2).usage_percent, Some(33));
        assert_eq!(LightMemory::from_pages(1, 10, 3).usage_percent, Some(70));
        assert_eq!(
            LightMemory::from_pages(1, 1_000_000_000, 1).usage_percent,
            Some(99)
        );
    }

    #[test]
    fn light_memory_formula_boundaries_do_not_panic() {
        // A zero page size or zero physical pages gives no valid percentage.
        let zero_page_size = LightMemory::from_pages(0, 16, 4);
        assert_eq!(zero_page_size.total_bytes, 0);
        assert_eq!(zero_page_size.available_bytes, 0);
        assert_eq!(zero_page_size.used_bytes, 0);
        assert_eq!(zero_page_size.usage_percent, None);

        let zero_total = LightMemory::from_pages(4096, 0, 4);
        assert_eq!(zero_total.total_bytes, 0);
        assert_eq!(zero_total.available_bytes, 16_384);
        assert_eq!(zero_total.used_bytes, 0);
        assert_eq!(zero_total.usage_percent, None);

        // An inconsistent kernel report (available > total) saturates instead
        // of wrapping like the unsigned C subtraction would.
        let over = LightMemory::from_pages(4096, 4, 8);
        assert_eq!(over.total_bytes, 16_384);
        assert_eq!(over.available_bytes, 32_768);
        assert_eq!(over.used_bytes, 0);
        assert_eq!(over.usage_percent, Some(0));

        // Maximum u32 page counts/size fit into u64 without overflow.
        let max_total = u64::from(u32::MAX) * u64::from(u32::MAX);
        let full = LightMemory::from_pages(u32::MAX, u32::MAX, 0);
        assert_eq!(full.total_bytes, max_total);
        assert_eq!(full.used_bytes, max_total);
        assert_eq!(full.usage_percent, Some(100));

        let idle = LightMemory::from_pages(u32::MAX, u32::MAX, u32::MAX);
        assert_eq!(idle.available_bytes, max_total);
        assert_eq!(idle.used_bytes, 0);
        assert_eq!(idle.usage_percent, Some(0));
    }

    #[test]
    fn monitoring_matches_msvc_c_percentage_matrix() {
        let mut checksum = 0u64;
        // The C probe uses /O2 /fp:precise and the expression from routine.h:
        // (ULONG)(((DOUBLE)used / (DOUBLE)total) * 100.0)
        // Its checksum covers these 8,384 byte pairs in the same order.
        for total_pages in 1..=128 {
            for used_pages in 0..=total_pages {
                let light = LightMemory::from_pages(4096, total_pages, total_pages - used_pages);
                let buffer = pagefile_test_buffer(&[(total_pages, used_pages, 0)]);
                let pagefile = pagefile_metrics_from_buffer(&buffer, 4096).unwrap();
                let cache = system_cache_metrics_from_fields(
                    (used_pages * 4096) as usize,
                    (total_pages * 4096) as usize,
                )
                .unwrap();
                let Reading::Available(physical) = light_reading_from_result(Ok(light)) else {
                    panic!("valid physical reading");
                };
                assert_eq!(physical, pagefile, "{used_pages}/{total_pages}");
                assert_eq!(cache, pagefile, "{used_pages}/{total_pages}");
                checksum = checksum
                    .wrapping_mul(1_099_511_628_211)
                    .wrapping_add(u64::from(pagefile.usage_percent.unwrap()));
            }
        }
        assert_eq!(checksum, 0x3cf7_07ab_3a22_7982);
    }

    #[test]
    #[ignore = "requires the C oracle built by scripts/test-monitoring-reference.ps1"]
    fn monitoring_matches_pinned_c_routine() {
        let oracle = std::env::var_os("MEMREDUCT_MONITORING_REFERENCE")
            .expect("run scripts/test-monitoring-reference.ps1 to build the pinned C oracle");
        let entry_size = size_of::<SystemPageFileInformation>() as u32;
        let cases = [
            // name, page size, physical (total, available), two pagefiles
            // (total, used), and cache (current, peak) in bytes.
            ("rounding", 4096, (100, 71), (40, 9), (60, 20), (29, 100)),
            ("zero-occupancy", 8192, (500, 500), (10, 0), (15, 0), (0, 900)),
            ("full-occupancy", 4096, (500, 0), (10, 10), (15, 15), (90, 90)),
            (
                "wide",
                16384,
                (4_000_001, 999_999),
                (800_000, 500_000),
                (700_000, 25_001),
                (6_000_000_001, 9_000_000_033),
            ),
        ];
        for (name, page_size, (phys_total, phys_free), first, second, (cache_used, cache_peak)) in cases {
            let args = [
                page_size, phys_total, phys_free, first.0, first.1, second.0, second.1,
            ];
            let c = std::process::Command::new(&oracle)
                .args(args.map(|value| value.to_string()))
                .args([cache_used, cache_peak].map(|value| value.to_string()))
                .output()
                .expect("start the pinned C monitoring oracle");
            assert!(c.status.success(), "{name}: {c:?}");

            let physical = LightMemory::from_pages(page_size, phys_total, phys_free);
            let entries =
                pagefile_test_buffer(&[(first.0, first.1, entry_size), (second.0, second.1, 0)]);
            let pagefile = PagefileBuffer::new().reading_with(page_size, |buffer| {
                buffer[..entries.len()].copy_from_slice(&entries);
                (STATUS_SUCCESS, entries.len() as u32)
            });
            let cache = system_cache_metrics_from_fields(cache_used, cache_peak).unwrap();
            let metrics = [
                ("physical", light_reading_from_result(Ok(physical))),
                ("pagefile", pagefile),
                ("cache", Reading::Available(cache)),
            ];
            let rust_lines: Vec<String> = metrics
                .into_iter()
                .map(|(metric, reading)| {
                    let Reading::Available(values) = reading else {
                        panic!("{name} {metric} unavailable: {reading:?}");
                    };
                    format!(
                        "{metric} {} {} {} {}",
                        values.total_bytes,
                        values.available_bytes,
                        values.used_bytes,
                        values.usage_percent.unwrap()
                    )
                })
                .collect();
            let c_output = std::str::from_utf8(&c.stdout).expect("ASCII metrics from C oracle");
            assert_eq!(c_output.lines().collect::<Vec<_>>(), rust_lines, "{name}");
            println!("{name}: {}", rust_lines.join(", "));
        }
    }

    #[test]
    fn light_monitoring_preserves_the_raw_ntstatus() {
        let denied = 0xC000_0022u32 as NtStatus;
        assert_eq!(
            light_reading_from_result(Err(denied)),
            Reading::ApiError {
                api: "NtQuerySystemInformation",
                code: 0xC000_0022,
            }
        );
    }

    #[test]
    fn read_only_light_memory_snapshot_is_consistent() {
        let light = light_memory_snapshot().expect("NtQuerySystemInformation light reader must succeed");
        let status = global_memory_status().expect("GlobalMemoryStatusEx must succeed");
        println!(
            "light: total_bytes={} available_bytes={} used_bytes={} usage_percent={:?}; \
             GlobalMemoryStatusEx: total_phys={} avail_phys={} memory_load={}",
            light.total_bytes,
            light.available_bytes,
            light.used_bytes,
            light.usage_percent,
            status.total_phys,
            status.avail_phys,
            status.memory_load
        );

        assert!(light.total_bytes > 0, "zero total from light reader: {light:?}");
        assert!(
            light.available_bytes <= light.total_bytes,
            "available exceeds total: {light:?}"
        );
        assert_eq!(
            light.used_bytes,
            light.total_bytes - light.available_bytes,
            "used must be total - available: {light:?}"
        );
        assert_eq!(
            light.usage_percent,
            Some(
                (((light.used_bytes as f64) / (light.total_bytes as f64)) * 100.0)
                    as u32
            ),
            "percent must use the C double formula: {light:?}"
        );
        assert!(
            light.usage_percent.is_some_and(|percent| percent <= 100),
            "percent out of range: {light:?}"
        );
        // Both sources read the same machine; the total should agree even
        // though the available values are computed differently by Windows.
        assert_eq!(
            light.total_bytes, status.total_phys,
            "light and GlobalMemoryStatusEx disagree on total physical memory"
        );
    }

    #[test]
    fn pagefile_metrics_sum_all_entries_and_use_pages_times_page_size() {
        let buffer = pagefile_test_buffer(&[(100, 40, 32), (200, 150, 0)]);
        let metrics = pagefile_metrics_from_buffer(&buffer, 4096).expect("valid pagefile list");
        assert_eq!(metrics.total_bytes, 300 * 4096);
        assert_eq!(metrics.used_bytes, 190 * 4096);
        assert_eq!(metrics.available_bytes, 110 * 4096);
        assert_eq!(metrics.usage_percent, Some(63));
        assert_eq!(
            metrics.usage_percent,
            crate::status::usage_percent(metrics.used_bytes, metrics.total_bytes)
        );
        assert_eq!(metrics, MemoryMetrics::from_total_used(300 * 4096, 190 * 4096));
    }

    #[test]
    fn pagefile_metrics_walk_zero_first_entry_and_clamp_overuse_per_entry() {
        // C stops at a zero-sized first entry; the Rust reader must not hide
        // the pagefile in the second entry.
        let buffer = pagefile_test_buffer(&[(0, 0, 32), (10, 4, 0)]);
        let metrics = pagefile_metrics_from_buffer(&buffer, 4096).unwrap();
        assert_eq!(metrics.total_bytes, 10 * 4096);
        assert_eq!(metrics.used_bytes, 4 * 4096);
        assert_eq!(metrics.usage_percent, Some(40));

        // TotalInUse > TotalSize is clamped per entry (10 used, not 15), then
        // combined with the next entry: 12 used of 20 total = 60%.
        let buffer = pagefile_test_buffer(&[(10, 15, 32), (10, 2, 0)]);
        let metrics = pagefile_metrics_from_buffer(&buffer, 4096).unwrap();
        assert_eq!(metrics.total_bytes, 20 * 4096);
        assert_eq!(metrics.used_bytes, 12 * 4096);
        assert_eq!(metrics.available_bytes, 8 * 4096);
        assert_eq!(metrics.usage_percent, Some(60));
    }

    #[test]
    fn pagefile_metrics_success_with_no_files_is_available_zero_without_percent() {
        let zero = vec![0u8; size_of::<SystemPageFileInformation>()];
        let metrics = pagefile_metrics_from_buffer(&zero, 4096).unwrap();
        assert_eq!(
            metrics,
            MemoryMetrics {
                total_bytes: 0,
                available_bytes: 0,
                used_bytes: 0,
                usage_percent: None,
            }
        );

        // A nonempty pagefile cannot be expressed in bytes without a page size.
        let buffer = pagefile_test_buffer(&[(100, 40, 0)]);
        assert!(pagefile_metrics_from_buffer(&buffer, 0).is_none());
    }

    #[test]
    fn pagefile_metrics_reject_bad_links_and_overflow() {
        // Too short for even one header.
        assert!(pagefile_metrics_from_buffer(&[0u8; 31], 4096).is_none());
        // A positive link smaller than one entry cannot make progress.
        let buffer = pagefile_test_buffer(&[(10, 5, 1)]);
        assert!(pagefile_metrics_from_buffer(&buffer, 4096).is_none());
        // A link beyond the buffer.
        let buffer = pagefile_test_buffer(&[(10, 5, 4096)]);
        assert!(pagefile_metrics_from_buffer(&buffer, 4096).is_none());
        // A link that leaves only a partial second header.
        let mut buffer = pagefile_test_buffer(&[(10, 5, 32)]);
        buffer.truncate(32 + 16);
        assert!(pagefile_metrics_from_buffer(&buffer, 4096).is_none());
        // Pages*PageSize aggregate overflows u64 with extreme synthetic input.
        let buffer = pagefile_test_buffer(&[(u32::MAX, 0, 32), (u32::MAX, 0, 0)]);
        assert!(pagefile_metrics_from_buffer(&buffer, u32::MAX).is_none());
    }

    #[test]
    fn pagefile_retry_exhaustion_preserves_the_raw_ntstatus() {
        let mut buffer = PagefileBuffer::new();
        let mut sizes = Vec::new();
        let reading = buffer.reading_with(4096, |bytes| {
            sizes.push(bytes.len());
            (STATUS_INFO_LENGTH_MISMATCH, 0)
        });
        assert_eq!(sizes, [512, 1024, 2048, 4096, 8192, 16384, 32768, 65536]);
        assert_eq!(
            reading,
            Reading::ApiError {
                api: "NtQuerySystemInformation",
                code: 0xC000_0004,
            }
        );

        let reading = buffer.reading_with(4096, |bytes| {
            assert_eq!(bytes.len(), PAGE_FILE_MAX_BUFFER_BYTES);
            (0xC000_0022u32 as NtStatus, 0)
        });
        assert_eq!(
            reading,
            Reading::ApiError {
                api: "NtQuerySystemInformation",
                code: 0xC000_0022,
            }
        );
    }

    #[test]
    fn pagefile_scan_distinguishes_empty_success_from_invalid_return_lengths() {
        let mut buffer = PagefileBuffer::default();
        let reading = buffer.reading_with(4096, |_| (0, 0));
        assert_eq!(
            reading,
            Reading::Available(c_memory_metrics_from_total_used(0, 0))
        );

        assert_eq!(
            buffer.reading_with(4096, |bytes| (0, bytes.len() as u32 + 1)),
            Reading::Unavailable
        );

        // Bytes after ReturnLength cannot be interpreted as a second entry,
        // even when the allocated buffer could hold it.
        let linked = pagefile_test_buffer(&[(10, 5, 32), (20, 1, 0)]);
        assert_eq!(
            buffer.reading_with(4096, |bytes| {
                bytes[..linked.len()].copy_from_slice(&linked);
                (0, 32)
            }),
            Reading::Unavailable
        );
        let mut query_sizes = Vec::new();
        let reading = buffer.reading_with(4096, |bytes| {
            query_sizes.push(bytes.len());
            if bytes.len() == PAGE_FILE_INITIAL_BUFFER_BYTES {
                (STATUS_INFO_LENGTH_MISMATCH, 0)
            } else {
                bytes[..linked.len()].copy_from_slice(&linked);
                (0, linked.len() as u32)
            }
        });
        assert_eq!(query_sizes, [512, 1024]);
        assert_eq!(
            reading,
            Reading::Available(c_memory_metrics_from_total_used(30 * 4096, 6 * 4096))
        );
    }

    #[test]
    fn system_cache_metrics_use_peak_as_total_current_as_used_and_c_percent() {
        let metrics = system_cache_metrics_from_fields(250_000, 1_000_000).unwrap();
        assert_eq!(metrics.total_bytes, 1_000_000);
        assert_eq!(metrics.used_bytes, 250_000);
        assert_eq!(metrics.available_bytes, 750_000);
        assert_eq!(metrics.usage_percent, Some(25));
        assert_eq!(metrics, MemoryMetrics::from_total_used(1_000_000, 250_000));

        for (used, expected) in [(0, 0), (29, 28), (57, 56), (58, 57), (100, 100)] {
            assert_eq!(
                system_cache_metrics_from_fields(used, 100)
                    .unwrap()
                    .usage_percent,
                Some(expected)
            );
        }
        assert_eq!(
            system_cache_metrics_from_fields(usize::MAX - 1, usize::MAX)
                .unwrap()
                .usage_percent,
            Some(100)
        );

        // PeakSize == 0, CurrentSize == 0: valid zero reading, no percent.
        let zero = system_cache_metrics_from_fields(0, 0).unwrap();
        assert_eq!(zero.total_bytes, 0);
        assert_eq!(zero.available_bytes, 0);
        assert_eq!(zero.usage_percent, None);

        // CurrentSize > PeakSize is an anomaly (C would underflow).
        assert!(system_cache_metrics_from_fields(5, 4).is_none());
        assert!(system_cache_metrics_from_fields(1, 0).is_none());
    }

    #[test]
    fn read_only_pagefile_reader_is_consistent_and_reuses_its_buffer() {
        let mut buffer = PagefileBuffer::new();
        let mut readings = Vec::new();
        for _ in 0..2 {
            let reading = buffer.reading();
            println!("pagefile: {reading:?}; buffer_len={}", buffer.bytes.len());
            readings.push(reading);
        }
        for reading in readings {
            match reading {
                Reading::Available(metrics) => {
                    assert!(metrics.used_bytes <= metrics.total_bytes);
                    assert_eq!(
                        metrics.available_bytes,
                        metrics.total_bytes - metrics.used_bytes
                    );
                    assert_eq!(
                        metrics.usage_percent,
                        c_memory_usage_percent(metrics.used_bytes, metrics.total_bytes)
                    );
                }
                other => panic!("pagefile reading unexpectedly unavailable: {other:?}"),
            }
        }
        assert!(buffer.bytes.len() >= PAGE_FILE_INITIAL_BUFFER_BYTES);
        assert!(buffer.bytes.len() <= PAGE_FILE_MAX_BUFFER_BYTES);
        let one_shot = pagefile_reading();
        println!("pagefile (one-shot): {one_shot:?}");
        assert!(matches!(one_shot, Reading::Available(_)));
    }

    #[test]
    fn read_only_system_cache_reader_is_consistent() {
        let reading = system_cache_reading();
        println!("system_cache: {reading:?}");
        match reading {
            Reading::Available(metrics) => {
                assert!(metrics.used_bytes <= metrics.total_bytes);
                assert_eq!(
                    metrics.available_bytes,
                    metrics.total_bytes - metrics.used_bytes
                );
                assert_eq!(
                    metrics.usage_percent,
                    c_memory_usage_percent(metrics.used_bytes, metrics.total_bytes)
                );
            }
            other => panic!("system cache reading unexpectedly unavailable: {other:?}"),
        }
    }

    #[test]
    fn low_memory_notification_never_converts_failed_queries_to_false_or_true() {
        for state in [0, 1, -1] {
            assert_eq!(LowMemoryNotification::decode(0, state, || Win32Error(5)), Err(Win32Error(5)));
            assert_eq!(LowMemoryNotification::decode(1, state, || panic!("success must not read last error")),
                Ok(state != 0));
        }
    }

    #[test]
    fn read_only_low_memory_notification_can_be_queried_and_dropped() {
        let notification = LowMemoryNotification::new().expect("create low memory notification");
        notification.query().expect("query low memory notification");
        drop(notification);
    }

    #[test]
    fn monitoring_rejects_bad_ram_pairs_without_changing_c_rounding() {
        for bad in [LightMemory::from_pages(4096, 0, 0), LightMemory::from_pages(4096, 4, 5)] {
            assert_eq!(light_reading_from_result(Ok(bad)), Reading::Unavailable);
        }
        let valid = light_reading_from_result(Ok(LightMemory::from_pages(4096, 100, 71)));
        assert_eq!(valid.available().unwrap().usage_percent, Some(28));
    }

    #[test]
    fn sdk_performance_info_validates_layout_errors_and_fields_separately() {
        let info = PerformanceInformation {
            cb: 104, commit_total: 100, commit_limit: 500, commit_peak: 200,
            page_size: 4096, ..Default::default()
        };
        assert_eq!(system_commit(Err(Win32Error(5))), (
            Reading::ApiError { api: "GetPerformanceInfo", code: 5 }, None,
        ));
        let (reading, size) = system_commit(Ok(info));
        assert_eq!(size, Some(4096));
        let values = reading.available().unwrap();
        assert_eq!(values.available_bytes, 400 * 4096);
        assert_eq!(values.peak_bytes, Some(200 * 4096));
        for bad in [PerformanceInformation { cb: 0, ..info },
            PerformanceInformation { page_size: 3, ..info }]
        {
            assert_eq!(system_commit(Ok(bad)), (Reading::Unavailable, None));
        }
        for bad in [PerformanceInformation { commit_limit: 0, ..info },
            PerformanceInformation { commit_total: 501, ..info },
            PerformanceInformation { commit_limit: usize::MAX, ..info }]
        {
            assert_eq!(system_commit(Ok(bad)), (Reading::Unavailable, Some(4096)));
        }
    }

    #[test]
    fn read_only_system_commit_alongside_nt_and_process_view() {
        let before = query_performance_info().expect("system commit before NT sample");
        let mut nt = SystemPerformanceInformation::default();
        // SAFETY: this test uses the same sized, writable class-2 buffer as
        // the light physical reader. No names, handles or per-process data.
        let result = unsafe {
            NtQuerySystemInformation(
                SYSTEM_PERFORMANCE_INFORMATION_CLASS,
                (&mut nt as *mut SystemPerformanceInformation).cast(),
                size_of::<SystemPerformanceInformation>() as u32,
                ptr::null_mut(),
            )
        };
        assert!(nt_success(result));
        let process = global_memory_status().expect("GlobalMemoryStatusEx");
        let after = query_performance_info().expect("system commit after NT sample");
        let system = system_commit(Ok(after)).0.available().expect("valid GetPerformanceInfo");
        assert_eq!(system.available_bytes, system.limit_bytes - system.committed_bytes);
        // Limit and charge can both change between the three calls. The NT
        // counters are narrower. Compare the limit only on a stable bracket.
        if before.commit_limit == after.commit_limit && after.commit_limit <= u32::MAX as usize {
            assert_eq!(nt.commit_limit as usize, after.commit_limit);
        }
        println!("commit comparison: page_bytes={} system_limit={} system_used={} system_free={} \
            nt_limit_pages={} nt_used_pages={} process_limit={} process_free={}",
            after.page_size, system.limit_bytes, system.committed_bytes, system.available_bytes,
            nt.commit_limit, nt.committed_pages, process.commit_limit(), process.available_commit());
    }

    #[test]
    fn read_only_heavy_memory_snapshot_combines_pagefile_commit_and_cache_without_physical() {
        let mut buffer = PagefileBuffer::new();
        let reused = heavy_memory_snapshot_with(&mut buffer);
        let one_shot = heavy_memory_snapshot();
        println!("heavy (reused buffer): {reused:?}");
        println!("heavy (one-shot): {one_shot:?}");
        for snapshot in [reused, one_shot] {
            assert!(matches!(snapshot.pagefile, Reading::Available(_)));
            assert!(matches!(snapshot.system_cache, Reading::Available(_)));
            match snapshot.commit {
                Reading::Available(commit) => {
                    assert!(commit.available_bytes <= commit.limit_bytes);
                    assert_eq!(commit.usage_percent, crate::status::usage_percent(
                        commit.committed_bytes,
                        commit.limit_bytes,
                    ));
                }
                other => panic!("commit reading unexpectedly unavailable: {other:?}"),
            }
        }
    }

    #[test]
    fn elevation_requires_both_signals_and_restricted_is_not_ordinary() {
        use TokenAccess::*;
        for (elevated, administrator, access) in [
            (false, false, Ordinary),
            (true, false, Restricted), // Windows Basic User
            (false, true, Restricted),
            (true, true, Elevated),
        ] {
            assert_eq!(token_access(Ok(elevated), Ok(administrator)), Ok(access));
        }
    }

    #[test]
    fn elevation_query_errors_never_become_an_access_decision() {
        let error = Win32Error(ERROR_ACCESS_DENIED);
        for signal in [false, true] {
            assert_eq!(token_access(Err(error), Ok(signal)), Err(error));
            assert_eq!(token_access(Ok(signal), Err(error)), Err(error));
        }
    }

    #[test]
    fn elevation_query_is_read_only() {
        let elevation = process_token_elevation().unwrap();
        let administrator = administrator_membership().unwrap();
        assert_eq!(try_is_elevated(), Ok(elevation && administrator));
        assert_eq!(try_is_ordinary_token(), Ok(!elevation && !administrator));
        assert_eq!(is_elevated(), elevation && administrator);
    }

    #[test]
    fn volume_report_aggregate_status_prefers_first_volume_error() {
        let mut report = VolumeFlushReport::default();
        assert_eq!(report.status(), STATUS_SUCCESS);
        report.enumeration_error = Some(Win32Error(ERROR_ACCESS_DENIED));
        assert_eq!(report.status() as u32, 0xC007_0005);
        record_first_error(&mut report, 0xC000_0022u32 as i32);
        assert_eq!(report.status() as u32, 0xC000_0022);
        // A later error never replaces the first one.
        record_first_error(&mut report, 0xC000_0001u32 as i32);
        assert_eq!(report.first_error, Some(0xC000_0022u32 as i32));
        assert!(report.open_failures + report.flush_failures == 0);
    }

    #[test]
    fn volume_scan_continues_after_open_and_flush_failures() {
        let guid = |id| format!(r"\\?\Volume{{00000000-0000-0000-0000-{id:012}}}");
        let mut paths = (1..=4)
            .map(|id| Ok(format!("{}\\", guid(id))))
            .chain(std::iter::once(Err(Win32Error(ERROR_ACCESS_DENIED))));
        let mut opens = Vec::new();
        let mut flushes = Vec::new();
        let write_protected = Win32Error(19);
        let volume_dismounted = 0xC000_026Eu32 as i32;

        let report = flush_enumerated_volumes(
            || paths.next(),
            |path| {
                opens.push(path.to_owned());
                match path {
                    path if path == guid(1) => Err(write_protected),
                    path if path == guid(2) => Ok(2),
                    path if path == guid(3) => Ok(3),
                    path if path == guid(4) => Ok(4),
                    _ => panic!("unexpected volume path: {path}"),
                }
            },
            |volume| {
                flushes.push(*volume);
                if *volume == 2 { volume_dismounted } else { STATUS_SUCCESS }
            },
        );

        assert_eq!(opens, (1..=4).map(guid).collect::<Vec<_>>());
        assert_eq!(flushes, [2, 3, 4]);
        assert_eq!(
            report,
            VolumeFlushReport {
                volumes_seen: 4,
                volumes_opened: 3,
                volumes_flushed: 2,
                open_failures: 1,
                flush_failures: 1,
                first_error: Some(ntstatus_from_win32(write_protected.code())),
                enumeration_error: Some(Win32Error(ERROR_ACCESS_DENIED)),
            },
        );
        assert_eq!(report.status(), ntstatus_from_win32(write_protected.code()));
    }

    #[test]
    fn volume_scan_open_failure_without_last_error_is_still_the_first_failure() {
        let mut paths = [
            Ok(r"\\?\Volume{00000000-0000-0000-0000-000000000001}\".to_owned()),
            Ok(r"\\?\Volume{00000000-0000-0000-0000-000000000002}\".to_owned()),
            Err(Win32Error(ERROR_ACCESS_DENIED)),
        ]
        .into_iter();
        let report = flush_enumerated_volumes(
            || paths.next(),
            |path| {
                if path.ends_with("1}") {
                    Err(Win32Error(ERROR_SUCCESS))
                } else {
                    Ok(())
                }
            },
            |_| STATUS_SUCCESS,
        );
        assert_eq!(report.volumes_seen, 2);
        assert_eq!(report.open_failures, 1);
        assert_eq!(report.volumes_flushed, 1);
        assert_eq!(report.first_error, Some(STATUS_UNSUCCESSFUL));
        assert_eq!(report.enumeration_error, Some(Win32Error(ERROR_ACCESS_DENIED)));
        assert_eq!(report.status(), STATUS_UNSUCCESSFUL);
    }

    #[test]
    fn volume_scan_enumeration_failure_without_last_error_is_not_an_empty_scan() {
        let mut paths = [Err(Win32Error(ERROR_SUCCESS))].into_iter();
        let report = flush_enumerated_volumes(
            || paths.next(),
            |_| -> Result<(), Win32Error> { panic!("no enumerated volume") },
            |_| panic!("no opened volume"),
        );
        assert_eq!(report.enumeration_error, Some(Win32Error(ERROR_SUCCESS)));
        assert_eq!(report.status(), STATUS_UNSUCCESSFUL);
    }

    #[test]
    fn volume_scan_distinguishes_first_enumeration_error_from_empty_scan() {
        let error = Win32Error(ERROR_ACCESS_DENIED);
        let mut paths = [Err(error)].into_iter();
        let report = flush_enumerated_volumes(
            || paths.next(),
            |_| -> Result<(), Win32Error> { panic!("no enumerated volume") },
            |_| panic!("no opened volume"),
        );
        assert_eq!(
            report,
            VolumeFlushReport {
                enumeration_error: Some(error),
                ..VolumeFlushReport::default()
            },
        );
        assert_eq!(report.status(), ntstatus_from_win32(error.code()));

        let empty = flush_enumerated_volumes(
            || None,
            |_| -> Result<(), Win32Error> { panic!("no enumerated volume") },
            |_| panic!("no opened volume"),
        );
        assert_eq!(empty, VolumeFlushReport::default());
        assert_eq!(empty.status(), STATUS_SUCCESS);
    }
}
