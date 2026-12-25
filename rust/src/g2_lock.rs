//! G2 interprocess cleanup lock (GAP G2-3).
//!
//! The authoritative object is the named mutex
//! `Global\MemReduct.RsDev.Cleanup.v1`; the pair event
//! `Global\MemReduct.RsDev.CleanupBusy.v1` is signalled while the mutex is
//! owned and is readable by a normal token (`SYNCHRONIZE|EVENT_QUERY_STATE`).
//! Only an elevated caller creates the Global objects; Windows does not
//! require `SeCreateGlobalPrivilege` for named mutex/event objects (that
//! privilege is for file mappings and symbolic links), so the actual Win32
//! open/create result decides. Production entry points use those Global names
//! only; the Local namespace is used by unit tests, not by a production
//! fallback.
//!
//! A non-blocking second attempt by the thread that already owns the same
//! mutex is refused as [`AcquireOutcome::Busy`] instead of recursively
//! acquiring the Windows mutex: the first guard must stay the only owner
//! while its busy event is signalled.
//!
//! All unsafe code is confined to this module; the public surface is a safe
//! RAII [`CleanupLock`] plus outcome/probe enums.

#![cfg(windows)]

use std::cell::RefCell;
use std::collections::HashSet;
use std::ffi::c_void;
use std::fmt;
use std::mem::size_of;
use std::ptr;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::win::wide_with_nul;

/// Versioned G2 mutex name (working name, separate from the C application).
pub const CLEANUP_MUTEX_NAME: &str = r"Global\MemReduct.RsDev.Cleanup.v1";
/// Auxiliary event signalled while `CLEANUP_MUTEX_NAME` is owned.
pub const CLEANUP_BUSY_EVENT_NAME: &str = r"Global\MemReduct.RsDev.CleanupBusy.v1";

const ERROR_FILE_NOT_FOUND: u32 = 2;
const ERROR_ACCESS_DENIED: u32 = 5;

const WAIT_OBJECT_0: u32 = 0;
const WAIT_ABANDONED: u32 = 0x80;
const WAIT_TIMEOUT: u32 = 0x102;
const WAIT_FAILED: u32 = 0xFFFF_FFFF;

const SYNCHRONIZE: u32 = 0x0010_0000;
const MUTEX_MODIFY_STATE: u32 = 0x0001;
const EVENT_MODIFY_STATE: u32 = 0x0002;
// Windows event objects define query access as bit 0 (`EVENT_ALL_ACCESS`
// contains `0x3`: query|modify). 0x0004 is not an event access right and
// made `OpenEventW` fail with access denied.
const EVENT_QUERY_STATE: u32 = 0x0001;

const TOKEN_QUERY: u32 = 0x0008;
const TOKEN_USER_CLASS: u32 = 1;
const SDDL_REVISION_1: u32 = 1;

thread_local! {
    /// Mutex names currently owned by this thread. Windows mutexes are
    /// recursive, so without this bookkeeping a second non-blocking wait in
    /// the same thread would return `WAIT_OBJECT_0` and create a second
    /// guard. Releasing that guard would reset the busy event while the first
    /// guard still owns the mutex.
    static HELD_LOCK_NAMES: RefCell<HashSet<String>> = RefCell::new(HashSet::new());
}

fn lock_name_key(name: &str) -> String {
    // CreateMutexW/CreateEventW document case-sensitive name comparison.
    // Do not merge distinct names that differ only by case.
    name.to_owned()
}

fn thread_holds_lock(name: &str) -> bool {
    let key = lock_name_key(name);
    HELD_LOCK_NAMES.with(|held| held.borrow().contains(&key))
}

fn mark_thread_lock(name: &str) {
    let key = lock_name_key(name);
    HELD_LOCK_NAMES.with(|held| {
        held.borrow_mut().insert(key);
    });
}

fn unmark_thread_lock(name: &str) {
    let key = lock_name_key(name);
    HELD_LOCK_NAMES.with(|held| {
        held.borrow_mut().remove(&key);
    });
}

/// `SECURITY_ATTRIBUTES` from the Windows SDK.
#[repr(C)]
struct SecurityAttributes {
    length: u32,
    security_descriptor: *mut c_void,
    inherit_handle: i32,
}

type Handle = *mut c_void;
type Bool = i32;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetLastError() -> u32;
    fn GetCurrentThreadId() -> u32;
    fn GetCurrentProcess() -> Handle;
    fn CloseHandle(h_object: Handle) -> Bool;
    fn CreateMutexW(
        lp_mutex_attributes: *const SecurityAttributes,
        b_initial_owner: Bool,
        lp_name: *const u16,
    ) -> Handle;
    fn OpenMutexW(dw_desired_access: u32, b_inherit_handle: Bool, lp_name: *const u16) -> Handle;
    fn CreateEventW(
        lp_event_attributes: *const SecurityAttributes,
        b_manual_reset: Bool,
        b_initial_state: Bool,
        lp_name: *const u16,
    ) -> Handle;
    fn OpenEventW(dw_desired_access: u32, b_inherit_handle: Bool, lp_name: *const u16) -> Handle;
    fn WaitForSingleObject(h_handle: Handle, dw_milliseconds: u32) -> u32;
    fn ReleaseMutex(h_mutex: Handle) -> Bool;
    fn SetEvent(h_event: Handle) -> Bool;
    fn ResetEvent(h_event: Handle) -> Bool;
    fn LocalFree(h_mem: *mut c_void) -> *mut c_void;
    fn OutputDebugStringW(lp_output_string: *const u16);
}

#[link(name = "advapi32")]
unsafe extern "system" {
    fn OpenProcessToken(process_handle: Handle, desired_access: u32, token_handle: *mut Handle)
        -> Bool;
    fn GetTokenInformation(
        token_handle: Handle,
        token_information_class: u32,
        token_information: *mut c_void,
        token_information_length: u32,
        return_length: *mut u32,
    ) -> Bool;
    fn ConvertSidToStringSidW(sid: *mut c_void, string_sid: *mut *mut u16) -> Bool;
    fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
        string_security_descriptor: *const u16,
        string_sd_revision: u32,
        security_descriptor: *mut *mut c_void,
        security_descriptor_size: *mut u32,
    ) -> Bool;
}

/// Error from the lock layer. Ordinary contention (`Busy`) and access
/// denial on open (`BusyOrUnknown`) are outcomes, not errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockError {
    /// A Win32 call failed; `code` is `GetLastError()`.
    Win32 { operation: &'static str, code: u32 },
    /// `WaitForSingleObject` returned an unexpected value.
    UnexpectedWait(u32),
    /// `release` was called on a thread that does not own the mutex.
    NotOwner,
    /// A successful API returned a null buffer/pointer.
    InvalidData { operation: &'static str },
    /// The mutex exists but the busy event must be created and the global
    /// creation gate is closed. Fail closed instead of skipping the event.
    EventCreationNotAllowed,
}

impl LockError {
    fn win32(operation: &'static str, code: u32) -> Self {
        Self::Win32 { operation, code }
    }

    fn invalid_data(operation: &'static str) -> Self {
        Self::InvalidData { operation }
    }
}

impl fmt::Display for LockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Win32 { operation, code } => {
                write!(f, "{operation} failed with Win32 error {code}")
            }
            Self::UnexpectedWait(value) => write!(f, "unexpected wait result 0x{value:08X}"),
            Self::NotOwner => write!(f, "cleanup lock can only be released by its owning thread"),
            Self::InvalidData { operation } => write!(f, "{operation} returned a null result"),
            Self::EventCreationNotAllowed => {
                write!(f, "busy event is absent and Global object creation is not permitted")
            }
        }
    }
}

impl std::error::Error for LockError {}

/// Total number of failures observed while [`CleanupLock`]'s `Drop` tried to
/// release an owned cleanup lock. `Drop` cannot return an error, so failures
/// are counted and logged instead of being silently discarded.
static DROP_RELEASE_FAILURES: AtomicU64 = AtomicU64::new(0);

thread_local! {
    /// Last error recorded by `CleanupLock::drop` on this thread. Explicit
    /// [`CleanupLock::release`] calls return their error to the caller and do
    /// not write here.
    static LAST_DROP_RELEASE_ERROR: RefCell<Option<LockError>> = const { RefCell::new(None) };
}

/// Number of release errors observed while dropping cleanup-lock guards.
/// A non-zero value means a guard's `Drop` left mutex ownership (or the busy
/// event state) unresolved; production callers should record it in their
/// diagnostics. Tests use it to prove that failures are not silent.
pub fn drop_release_failures() -> u64 {
    DROP_RELEASE_FAILURES.load(Ordering::Relaxed)
}

/// Take (and clear) the last error recorded by `CleanupLock::drop` on the
/// current thread. The error is consumed so a later diagnostic does not
/// attribute the same failure twice.
pub fn take_last_drop_release_error() -> Option<LockError> {
    LAST_DROP_RELEASE_ERROR.with(|slot| slot.borrow_mut().take())
}

/// Result of one non-blocking attempt to become the cleanup lock owner.
#[derive(Debug)]
pub enum AcquireOutcome {
    /// `WAIT_OBJECT_0`: the mutex was free, now owned by this guard.
    Acquired(CleanupLock),
    /// `WAIT_ABANDONED`: the previous owner died; the mutex is now owned by
    /// this guard. The caller may proceed, with its own diagnostics.
    Abandoned(CleanupLock),
    /// `WAIT_TIMEOUT`, or the current thread already owns this mutex (a
    /// recursive acquisition is refused). No handle is retained.
    Busy,
    /// `OpenMutexW`/`CreateMutexW` returned `ERROR_ACCESS_DENIED`: a cleaner
    /// must treat this as busy/unknown, never as free. No handle is retained.
    BusyOrUnknown,
    /// The mutex does not exist and this caller is not allowed to create a
    /// Global object (privilege gate closed). Never falls back to `Local\`.
    NotPresent,
}

impl AcquireOutcome {
    /// True for the two outcomes that carry ownership.
    pub fn owns_lock(&self) -> bool {
        matches!(self, Self::Acquired(_) | Self::Abandoned(_))
    }

    /// Consume the outcome and return the guard, if ownership was acquired.
    pub fn into_lock(self) -> Option<CleanupLock> {
        match self {
            Self::Acquired(lock) | Self::Abandoned(lock) => Some(lock),
            Self::Busy | Self::BusyOrUnknown | Self::NotPresent => None,
        }
    }
}

/// Result of the read-only busy-event probe available to an ordinary token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BusyState {
    /// Event exists and is currently non-signalled.
    NotBusy,
    /// Event exists and is signalled (a cleaner owns the mutex).
    Busy,
    /// Event object does not exist. This never authorises a cleaner to
    /// assume the mutex is free; `try_acquire_cleanup()` is authoritative.
    NotPresent,
    /// Access denied or any other probe failure; report busy/unknown.
    Unknown,
}

impl BusyState {
    /// Map to `Some(true)` for Busy and `Some(false)` for NotBusy; absence or
    /// uncertain access returns `None` (unknown), never a fabricated "free".
    pub fn as_optional_bool(self) -> Option<bool> {
        match self {
            Self::Busy => Some(true),
            Self::NotBusy => Some(false),
            Self::NotPresent | Self::Unknown => None,
        }
    }
}

struct OwnedHandle(Handle);

impl OwnedHandle {
    fn new(handle: Handle) -> Option<Self> {
        if handle.is_null() {
            None
        } else {
            Some(Self(handle))
        }
    }

    fn raw(&self) -> Handle {
        self.0
    }
}

impl fmt::Debug for OwnedHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("OwnedHandle").field(&self.0).finish()
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: this is a kernel handle we own; CloseHandle is its
            // matching close operation.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

struct LocalMemory(*mut c_void);

impl Drop for LocalMemory {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: pointer was returned by a LocalAlloc-family API
            // (ConvertSidToStringSidW / ConvertStringSecurityDescriptor...).
            unsafe {
                LocalFree(self.0);
            }
        }
    }
}

struct SecurityDescriptor(*mut c_void);

impl Drop for SecurityDescriptor {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: ConvertStringSecurityDescriptor... allocated this block
            // with LocalAlloc; LocalFree is the matching release.
            unsafe {
                LocalFree(self.0);
            }
        }
    }
}

fn last_error() -> u32 {
    // SAFETY: GetLastError has no preconditions.
    unsafe { GetLastError() }
}

fn current_thread_id() -> u32 {
    // SAFETY: GetCurrentThreadId has no preconditions and no side effects.
    unsafe { GetCurrentThreadId() }
}

/// SDDL for the mutex: owner = TokenUser SID, protected DACL granting
/// SYSTEM and BUILTIN\Administrators all access and the user
/// `SYNCHRONIZE|MUTEX_MODIFY_STATE` (enough to wait and release).
fn mutex_sddl(user_sid: &str) -> String {
    // 0x00100001 = SYNCHRONIZE (0x100000) | MUTEX_MODIFY_STATE (0x1).
    format!("O:{user_sid}D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;0x00100001;;;{user_sid})")
}

/// SDDL for the auxiliary event: owner = TokenUser SID, SYSTEM/Administrators
/// get all access, the user only `SYNCHRONIZE|EVENT_QUERY_STATE`. The user
/// intentionally does **not** get `EVENT_MODIFY_STATE`; the elevated cleaner
/// sets/resets the event through its Administrators/SYSTEM access.
fn busy_event_sddl(user_sid: &str) -> String {
    // 0x00100001 = SYNCHRONIZE (0x100000) | EVENT_QUERY_STATE (0x1): enough
    // to wait/query, intentionally without EVENT_MODIFY_STATE (0x2).
    format!("O:{user_sid}D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;0x00100001;;;{user_sid})")
}

/// TokenUser SID as an `S-1-...` string. Deliberately `TokenUser`, not
/// `TokenOwner` (the design requires the user's SID as object owner).
fn current_user_sid_string() -> Result<String, LockError> {
    let mut token: Handle = ptr::null_mut();
    // SAFETY: token is a valid out-pointer; GetCurrentProcess returns a
    // pseudo-handle that need not be closed.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(LockError::win32("OpenProcessToken", last_error()));
    }
    let token = OwnedHandle::new(token).ok_or_else(|| LockError::invalid_data("OpenProcessToken"))?;

    let mut needed: u32 = 0;
    // First call is expected to fail with ERROR_INSUFFICIENT_BUFFER and
    // report the required size.
    // SAFETY: null buffer with zero length is the documented size query.
    unsafe {
        GetTokenInformation(
            token.raw(),
            TOKEN_USER_CLASS,
            ptr::null_mut(),
            0,
            &mut needed,
        );
    }
    if needed == 0 {
        return Err(LockError::win32("GetTokenInformation(size)", last_error()));
    }
    let mut buffer = vec![0u8; needed as usize];
    // SAFETY: buffer is valid for `needed` bytes, written synchronously.
    if unsafe {
        GetTokenInformation(
            token.raw(),
            TOKEN_USER_CLASS,
            buffer.as_mut_ptr().cast(),
            needed,
            &mut needed,
        )
    } == 0
    {
        return Err(LockError::win32("GetTokenInformation(TokenUser)", last_error()));
    }

    // TOKEN_USER starts with SID_AND_ATTRIBUTES whose first field is PSID.
    // SAFETY: GetTokenInformation wrote a TOKEN_USER; read_unaligned avoids
    // imposing an alignment requirement on the byte buffer.
    let sid = unsafe { ptr::read_unaligned(buffer.as_ptr().cast::<*mut c_void>()) };
    if sid.is_null() {
        return Err(LockError::invalid_data("GetTokenInformation(TokenUser)"));
    }

    let mut raw_string: *mut u16 = ptr::null_mut();
    // SAFETY: sid is a valid SID inside our buffer; out-pointer is valid.
    if unsafe { ConvertSidToStringSidW(sid, &mut raw_string) } == 0 {
        return Err(LockError::win32("ConvertSidToStringSidW", last_error()));
    }
    if raw_string.is_null() {
        return Err(LockError::invalid_data("ConvertSidToStringSidW"));
    }
    let _guard = LocalMemory(raw_string.cast());

    // ConvertSidToStringSidW returns a NUL-terminated UTF-16 string in a
    // LocalAlloc block. Scan its length; it is ASCII in practice.
    let mut len = 0usize;
    // SAFETY: raw_string points to a NUL-terminated wide string owned by
    // _guard; we stop at the terminator.
    unsafe {
        while *raw_string.add(len) != 0 {
            len += 1;
        }
        let units = std::slice::from_raw_parts(raw_string, len);
        Ok(String::from_utf16_lossy(units))
    }
}

fn build_security_descriptor(sddl: &str) -> Result<SecurityDescriptor, LockError> {
    let wide = wide_with_nul(sddl);
    let mut raw: *mut c_void = ptr::null_mut();
    // SAFETY: wide is NUL-terminated; raw is a valid out-pointer.
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            wide.as_ptr(),
            SDDL_REVISION_1,
            &mut raw,
            ptr::null_mut(),
        )
    } == 0
    {
        return Err(LockError::win32(
            "ConvertStringSecurityDescriptorToSecurityDescriptorW",
            last_error(),
        ));
    }
    if raw.is_null() {
        return Err(LockError::invalid_data(
            "ConvertStringSecurityDescriptorToSecurityDescriptorW",
        ));
    }
    Ok(SecurityDescriptor(raw))
}

fn security_attributes(descriptor: &SecurityDescriptor) -> SecurityAttributes {
    SecurityAttributes {
        length: size_of::<SecurityAttributes>() as u32,
        security_descriptor: descriptor.0,
        inherit_handle: 0,
    }
}

fn open_mutex(wide_name: &[u16], desired_access: u32) -> Result<OwnedHandle, u32> {
    // SAFETY: name is NUL-terminated; the returned handle is checked.
    let handle = unsafe { OpenMutexW(desired_access, 0, wide_name.as_ptr()) };
    OwnedHandle::new(handle).ok_or_else(last_error)
}

fn open_event(wide_name: &[u16], desired_access: u32) -> Result<OwnedHandle, u32> {
    // SAFETY: name is NUL-terminated; the returned handle is checked.
    let handle = unsafe { OpenEventW(desired_access, 0, wide_name.as_ptr()) };
    OwnedHandle::new(handle).ok_or_else(last_error)
}

fn create_mutex(wide_name: &[u16], descriptor: &SecurityDescriptor) -> Result<OwnedHandle, u32> {
    let attributes = security_attributes(descriptor);
    // SAFETY: attributes/security descriptor and name are valid for the
    // synchronous call; b_initial_owner=0 means we wait explicitly below.
    let handle = unsafe { CreateMutexW(&attributes, 0, wide_name.as_ptr()) };
    OwnedHandle::new(handle).ok_or_else(last_error)
}

fn create_busy_event(
    wide_name: &[u16],
    descriptor: &SecurityDescriptor,
) -> Result<OwnedHandle, u32> {
    let attributes = security_attributes(descriptor);
    // Manual-reset event, initially non-signalled.
    // SAFETY: attributes/security descriptor and name are valid.
    let handle = unsafe { CreateEventW(&attributes, 1, 0, wide_name.as_ptr()) };
    OwnedHandle::new(handle).ok_or_else(last_error)
}

/// Only an elevated caller may create the Global objects. Windows does not
/// require `SeCreateGlobalPrivilege` for named mutex/event objects (it is for
/// file mappings and symbolic links), so do not gate creation on that token
/// privilege: an elevated token with it disabled still may create the lock.
/// The actual OpenMutexW/CreateMutexW/CreateEventW result decides success.
fn can_create_global_objects() -> bool {
    crate::win::is_elevated()
}

/// Owned cleanup mutex + signalled busy event. The guard is `!Send` (raw
/// handles) and records the acquiring thread ID; `release` from any other
/// thread fails with [`LockError::NotOwner`] without calling `ReleaseMutex`.
#[derive(Debug)]
pub struct CleanupLock {
    mutex_name: String,
    mutex: OwnedHandle,
    busy_event: OwnedHandle,
    owner_thread_id: u32,
    abandoned: bool,
    released: bool,
}

impl CleanupLock {
    /// Production entry point: try to acquire the `Global\...` cleanup mutex.
    /// Never falls back to `Local\`.
    pub fn try_acquire() -> Result<AcquireOutcome, LockError> {
        try_acquire_cleanup()
    }

    /// True when the previous owner died and the kernel marked this mutex
    /// abandoned (`WAIT_ABANDONED`). The guard is still the owner.
    pub fn was_abandoned(&self) -> bool {
        self.abandoned
    }

    /// Reset the busy event, then release the mutex. Only the owning thread
    /// may call this. Idempotent: a second call (or `Drop` after it) is a
    /// no-op, so double release is safe.
    pub fn release(&mut self) -> Result<(), LockError> {
        self.release_inner()
    }

    fn release_inner(&mut self) -> Result<(), LockError> {
        if self.released {
            return Ok(());
        }
        if self.owner_thread_id != current_thread_id() {
            return Err(LockError::NotOwner);
        }

        // Required order: reset the auxiliary event before releasing mutex.
        // SAFETY: busy_event is a valid handle owned by this guard.
        let reset_ok = unsafe { ResetEvent(self.busy_event.raw()) } != 0;
        let reset_code = if reset_ok { 0 } else { last_error() };
        // SAFETY: mutex is a valid handle; we checked owner thread above.
        let release_ok = unsafe { ReleaseMutex(self.mutex.raw()) } != 0;
        let release_code = if release_ok { 0 } else { last_error() };
        if release_ok {
            // Ownership really ended; ResetEvent failure must not leave a
            // stale thread-local Busy mark for a mutex this thread no longer
            // owns.
            self.released = true;
            unmark_thread_lock(&self.mutex_name);
        }

        if !reset_ok {
            return Err(LockError::win32("ResetEvent", reset_code));
        }
        if !release_ok {
            return Err(LockError::win32("ReleaseMutex", release_code));
        }
        Ok(())
    }
}

/// Roll back ownership after an event error. No guard was constructed, so
/// Drop cannot diagnose this failure. Keep the original error in the log
/// and return the more serious rollback error if ownership is unresolved.
fn release_after_failed_acquire(
    mutex: &OwnedHandle,
    mutex_name: &str,
    cause: LockError,
) -> LockError {
    // SAFETY: the caller owns the mutex on this thread and the handle is live.
    if unsafe { ReleaseMutex(mutex.raw()) } == 0 {
        let error = LockError::win32("ReleaseMutex (acquire rollback)", last_error());
        mark_thread_lock(mutex_name);
        log_release_failure(&format!(
            "memreduct: cleanup lock '{mutex_name}': {cause}, then {error}"
        ));
        return error;
    }
    cause
}

impl Drop for CleanupLock {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        if self.owner_thread_id == current_thread_id() {
            // Drop cannot return an error, but it must not hide one either:
            // record, log and count it before the handle fields close.
            if let Err(error) = self.release_inner() {
                record_drop_release_failure(&self.mutex_name, error);
            }
        }
        // Wrong thread: do not call ReleaseMutex on a mutex we do not own.
        // The OwnedHandle fields still close our handles.
    }
}

/// Make a failed release from `Drop` diagnosable. The guard is already being
/// destroyed, so callers cannot receive a `Result`; keep the per-thread error
/// and a process-wide counter for tests/diagnostics, and emit the message both
/// to stderr (CLI) and to the debugger/ETW debug output (GUI subsystem).
fn record_drop_release_failure(mutex_name: &str, error: LockError) {
    DROP_RELEASE_FAILURES.fetch_add(1, Ordering::Relaxed);
    LAST_DROP_RELEASE_ERROR.with(|slot| {
        *slot.borrow_mut() = Some(error);
    });

    log_release_failure(&format!(
        "memreduct: cleanup lock '{mutex_name}' could not be released on drop: {error}"
    ));
}

fn log_release_failure(message: &str) {
    {
        use std::io::Write;
        // A GUI-subsystem process may have no usable stderr; a diagnostic
        // write failure must never panic inside Drop.
        let _ = writeln!(std::io::stderr(), "{message}");
    }
    let wide_message = wide_with_nul(message);
    // SAFETY: wide_message is NUL-terminated and stays alive for the call.
    unsafe {
        OutputDebugStringW(wide_message.as_ptr());
    }
}

/// Outcome of the read-only busy probe. Uses only
/// `OpenEventW(SYNCHRONIZE|EVENT_QUERY_STATE)`, never opens the mutex and
/// never requests `EVENT_MODIFY_STATE`.
pub fn cleanup_busy_state() -> BusyState {
    probe_busy_event_named(CLEANUP_BUSY_EVENT_NAME)
}

/// Bench-only: open the harness-created Local event, signal it and close our
/// handle. `OpenEventW` (not CreateEventW) makes a name/namespace mismatch
/// fail fast instead of silently creating an unrelated event. The benchmark
/// harness keeps its own handle open, so the event remains signalled for its
/// wait. Normal builds do not compile this.
#[cfg(feature = "bench")]
pub fn signal_bench_event(name: &str) -> Result<(), LockError> {
    if name.trim().is_empty() {
        return Err(LockError::win32("OpenEventW", 87));
    }
    let wide = wide_with_nul(name);
    // SAFETY: name is a live NUL-terminated UTF-16 string; the harness owns
    // the event and we request only modify + synchronize access.
    let raw = unsafe { OpenEventW(EVENT_MODIFY_STATE | SYNCHRONIZE, 0, wide.as_ptr()) };
    let handle = OwnedHandle::new(raw)
        .ok_or_else(|| LockError::win32("OpenEventW", last_error()))?;
    // SAFETY: handle is live and owned by this call until `handle` drops.
    if unsafe { SetEvent(handle.raw()) } == 0 {
        return Err(LockError::win32("SetEvent", last_error()));
    }
    Ok(())
}

fn probe_busy_event_named(event_name: &str) -> BusyState {
    let wide = wide_with_nul(event_name);
    // SAFETY: name is NUL-terminated; requested access is read-only.
    let handle = unsafe { OpenEventW(SYNCHRONIZE | EVENT_QUERY_STATE, 0, wide.as_ptr()) };
    if handle.is_null() {
        return match last_error() {
            ERROR_FILE_NOT_FOUND => BusyState::NotPresent,
            // Access denied or any other failure: busy/unknown, never free.
            _ => BusyState::Unknown,
        };
    }
    let handle = OwnedHandle(handle);
    // SAFETY: valid event handle; zero timeout is non-blocking.
    let wait = unsafe { WaitForSingleObject(handle.raw(), 0) };
    match wait {
        WAIT_OBJECT_0 => BusyState::Busy,
        WAIT_TIMEOUT => BusyState::NotBusy,
        _ => BusyState::Unknown,
    }
}

/// Try to open or create the busy event after the mutex is already owned.
/// If the event is missing and `allow_create` is false, fail closed (the
/// mutex caller releases it) instead of acquiring without a busy signal.
fn open_or_create_busy_event(
    event_name: &str,
    allow_create: bool,
) -> Result<OwnedHandle, LockError> {
    let wide = wide_with_nul(event_name);
    match open_event(&wide, EVENT_MODIFY_STATE | SYNCHRONIZE) {
        Ok(handle) => Ok(handle),
        Err(ERROR_FILE_NOT_FOUND) => {
            if !allow_create {
                return Err(LockError::EventCreationNotAllowed);
            }
            let sid = current_user_sid_string()?;
            let descriptor = build_security_descriptor(&busy_event_sddl(&sid))?;
            create_busy_event(&wide, &descriptor)
                .map_err(|code| LockError::win32("CreateEventW", code))
        }
        Err(code) => Err(LockError::win32("OpenEventW", code)),
    }
}

/// Core open/create/acquire implementation. `allow_create` is true only for
/// the production gate (elevated) or the Local
/// tests; it is never a namespace fallback.
fn try_acquire_named(
    mutex_name: &str,
    event_name: &str,
    allow_create: bool,
) -> Result<AcquireOutcome, LockError> {
    // A second wait in the same thread would recursively acquire the Windows
    // mutex. Refuse it explicitly: the existing guard keeps ownership and the
    // busy event stays signalled.
    if thread_holds_lock(mutex_name) {
        return Ok(AcquireOutcome::Busy);
    }
    let wide_mutex = wide_with_nul(mutex_name);
    let mutex = match open_mutex(&wide_mutex, MUTEX_MODIFY_STATE | SYNCHRONIZE) {
        Ok(handle) => handle,
        Err(ERROR_ACCESS_DENIED) => return Ok(AcquireOutcome::BusyOrUnknown),
        Err(ERROR_FILE_NOT_FOUND) => {
            if !allow_create {
                return Ok(AcquireOutcome::NotPresent);
            }
            let sid = current_user_sid_string()?;
            let descriptor = build_security_descriptor(&mutex_sddl(&sid))?;
            match create_mutex(&wide_mutex, &descriptor) {
                Ok(handle) => handle,
                Err(ERROR_ACCESS_DENIED) => return Ok(AcquireOutcome::BusyOrUnknown),
                Err(code) => return Err(LockError::win32("CreateMutexW", code)),
            }
        }
        Err(code) => return Err(LockError::win32("OpenMutexW", code)),
    };

    // SAFETY: mutex is a valid handle; zero timeout makes this non-blocking.
    let wait = unsafe { WaitForSingleObject(mutex.raw(), 0) };
    let abandoned = match wait {
        WAIT_OBJECT_0 => false,
        WAIT_ABANDONED => true,
        WAIT_TIMEOUT => return Ok(AcquireOutcome::Busy),
        WAIT_FAILED => return Err(LockError::win32("WaitForSingleObject", last_error())),
        other => return Err(LockError::UnexpectedWait(other)),
    };

    // The mutex is now owned by this thread. Any failure below must release
    // it before the raw mutex handle is closed by RAII.
    let event = match open_or_create_busy_event(event_name, allow_create) {
        Ok(handle) => handle,
        Err(error) => return Err(release_after_failed_acquire(&mutex, mutex_name, error)),
    };
    // SAFETY: event is a valid handle; SetEvent reports success/failure.
    if unsafe { SetEvent(event.raw()) } == 0 {
        let error = LockError::win32("SetEvent", last_error());
        return Err(release_after_failed_acquire(&mutex, mutex_name, error));
    }

    let lock = CleanupLock {
        mutex_name: mutex_name.to_owned(),
        mutex,
        busy_event: event,
        owner_thread_id: current_thread_id(),
        abandoned,
        released: false,
    };
    mark_thread_lock(mutex_name);
    Ok(if abandoned {
        AcquireOutcome::Abandoned(lock)
    } else {
        AcquireOutcome::Acquired(lock)
    })
}

/// Production acquire: hard-coded Global names and the global creation gate.
/// `NotPresent` means creation is not allowed; it never retries under Local\.
pub fn try_acquire_cleanup() -> Result<AcquireOutcome, LockError> {
    try_acquire_named(
        CLEANUP_MUTEX_NAME,
        CLEANUP_BUSY_EVENT_NAME,
        can_create_global_objects(),
    )
}

/// Names used only by the self-exiting smoke host for a **Local**-namespace
/// lock. Production paths must use `try_acquire_cleanup()` and the Global
/// names above; this is not a fallback.
#[doc(hidden)]
pub fn smoke_local_names() -> (String, String) {
    let pid = std::process::id();
    (
        format!(r"Local\MemReduct.RsDev.Smoke.{pid}.Cleanup"),
        format!(r"Local\MemReduct.RsDev.Smoke.{pid}.CleanupBusy"),
    )
}

/// Smoke-only acquisition on explicitly supplied Local names. It is used by
/// the GUI smoke worker to exercise the same mutex/event protocol without
/// elevation or `Global\` objects. Never call it from production code.
#[doc(hidden)]
pub fn try_acquire_smoke_local(
    mutex_name: &str,
    event_name: &str,
) -> Result<AcquireOutcome, LockError> {
    let expected = smoke_local_names();
    if mutex_name != expected.0 || event_name != expected.1 {
        return Err(LockError::win32("invalid smoke lock name", 87));
    }
    try_acquire_named(mutex_name, event_name, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::os::windows::io::AsRawHandle;
    use std::process::{Child, ChildStdin, Command, Stdio};
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::mpsc;
    use std::time::Duration;

    static NAME_SEQ: AtomicU32 = AtomicU32::new(0);
    const PROCESS_LOCK_STEM_ENV: &str = "MEMREDUCT_G2_LOCK_TEST_STEM";
    const PROCESS_READY_TIMEOUT: Duration = Duration::from_secs(30);
    const PROCESS_EXIT_TIMEOUT_MS: u32 = 5_000;

    /// Local-only test names: PID + an atomic sequence make every test and
    /// every run distinct. No Global namespace, UAC or elevation is used.
    fn local_test_names(tag: &str) -> (String, String) {
        let seq = NAME_SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        (
            format!(r"Local\MemReduct.RsDev.Test.{tag}.{pid}.{seq}.Cleanup"),
            format!(r"Local\MemReduct.RsDev.Test.{tag}.{pid}.{seq}.Busy"),
        )
    }

    fn acquired(outcome: AcquireOutcome) -> CleanupLock {
        match outcome {
            AcquireOutcome::Acquired(lock) => lock,
            other => panic!("expected fresh acquisition, got {other:?}"),
        }
    }

    #[test]
    fn production_names_are_the_versioned_global_pair() {
        assert_eq!(
            CLEANUP_MUTEX_NAME,
            r"Global\MemReduct.RsDev.Cleanup.v1"
        );
        assert_eq!(
            CLEANUP_BUSY_EVENT_NAME,
            r"Global\MemReduct.RsDev.CleanupBusy.v1"
        );
        assert!(CLEANUP_MUTEX_NAME.starts_with(r"Global\"));
        assert!(CLEANUP_BUSY_EVENT_NAME.starts_with(r"Global\"));
    }

    #[test]
    fn sddl_helpers_grant_system_admins_and_restrict_event_to_query_for_user() {
        let sid = "S-1-5-21-1-2-3-1001";
        let mutex = mutex_sddl(sid);
        assert!(mutex.starts_with(&format!("O:{sid}D:P(")));
        assert!(mutex.contains("(A;;GA;;;SY)"));
        assert!(mutex.contains("(A;;GA;;;BA)"));
        assert!(mutex.contains(&format!("(A;;0x00100001;;;{sid})")));

        let event = busy_event_sddl(sid);
        assert!(event.starts_with(&format!("O:{sid}D:P(")));
        assert!(event.contains("(A;;GA;;;SY)"));
        assert!(event.contains("(A;;GA;;;BA)"));
        assert!(event.contains(&format!("(A;;0x00100001;;;{sid})")));
        assert!(!event.contains("(A;;0x00100002;;;"));
        assert!(event.contains("0x00100001"));
    }

    #[test]
    fn token_user_sid_is_a_sid_string() {
        let sid = current_user_sid_string().expect("TokenUser SID must be readable");
        assert!(sid.starts_with("S-1-"), "unexpected SID: {sid}");
        assert!(sid
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-'));
    }

    #[test]
    fn absent_objects_are_not_present_and_are_not_created_without_permission() {
        let (mutex_name, event_name) = local_test_names("absent");
        assert_eq!(probe_busy_event_named(&event_name), BusyState::NotPresent);
        let outcome = try_acquire_named(&mutex_name, &event_name, false)
            .expect("opening a nonexistent mutex is not an API failure");
        assert!(matches!(outcome, AcquireOutcome::NotPresent));
        // The refused attempt must not have created either object.
        assert_eq!(probe_busy_event_named(&event_name), BusyState::NotPresent);
    }

    #[test]
    fn acquire_signals_busy_event_and_release_resets_it_before_mutex_release() {
        let (mutex_name, event_name) = local_test_names("acquire-release");
        assert_eq!(probe_busy_event_named(&event_name), BusyState::NotPresent);

        let mut lock = acquired(
            try_acquire_named(&mutex_name, &event_name, true).expect("Local acquire"),
        );
        assert_eq!(probe_busy_event_named(&event_name), BusyState::Busy);
        assert_eq!(BusyState::Busy.as_optional_bool(), Some(true));

        lock.release().expect("first release");
        assert_eq!(probe_busy_event_named(&event_name), BusyState::NotBusy);
        // Double release and the following Drop must be harmless no-ops.
        lock.release().expect("second release is idempotent");
        drop(lock);
        // Last handle (mutex + event) is closed, so both objects disappear.
        assert_eq!(probe_busy_event_named(&event_name), BusyState::NotPresent);
    }

    #[test]
    fn second_handle_is_busy_and_can_acquire_after_release() {
        let (mutex_name, event_name) = local_test_names("contention");
        let first = acquired(
            try_acquire_named(&mutex_name, &event_name, true).expect("first acquire"),
        );

        // Probe contention from another thread (the production contention
        // case). Same-thread recursion is refused separately below.
        let second_is_busy = std::thread::scope(|scope| {
            scope
                .spawn(|| match try_acquire_named(&mutex_name, &event_name, true) {
                    Ok(AcquireOutcome::Busy) => true,
                    Ok(other) => {
                        // Do not leak a mutex if the kernel unexpectedly
                        // granted recursive ownership to this thread.
                        if let Some(mut lock) = other.into_lock() {
                            let _ = lock.release();
                        }
                        false
                    }
                    Err(error) => panic!("second attempt: {error:?}"),
                })
                .join()
                .expect("second attempt thread")
        });
        assert!(second_is_busy);

        let mut first = first;
        first.release().expect("release first owner");
        // The first guard still holds the object handles, so the event exists
        // and must be non-signalled after ResetEvent.
        assert_eq!(probe_busy_event_named(&event_name), BusyState::NotBusy);

        // The event DACL deliberately gives the plain user only read-only
        // access; a second *elevated* cleaner would open it through the
        // Administrators ACE. A non-elevated test cannot simulate that open,
        // so drop the last handles (objects disappear) and acquire fresh
        // objects via the create path.
        drop(first);
        assert_eq!(probe_busy_event_named(&event_name), BusyState::NotPresent);

        let mut third = acquired(
            try_acquire_named(&mutex_name, &event_name, true).expect("acquire after release"),
        );
        assert_eq!(probe_busy_event_named(&event_name), BusyState::Busy);
        third.release().expect("release third");
        drop(third);
        assert_eq!(probe_busy_event_named(&event_name), BusyState::NotPresent);
    }

    #[test]
    fn same_thread_reacquire_is_busy_and_keeps_the_first_lock_signalled() {
        let (mutex_name, event_name) = local_test_names("same-thread");
        let mut first = acquired(
            try_acquire_named(&mutex_name, &event_name, true).expect("first acquire"),
        );
        assert_eq!(probe_busy_event_named(&event_name), BusyState::Busy);

        // Windows would normally grant the mutex recursively. The guard must
        // refuse this without touching the busy event or mutex ownership.
        let second = try_acquire_named(&mutex_name, &event_name, true)
            .expect("same-thread attempt is a busy outcome");
        assert!(matches!(second, AcquireOutcome::Busy));
        assert_eq!(probe_busy_event_named(&event_name), BusyState::Busy);

        first.release().expect("release first owner");
        assert_eq!(probe_busy_event_named(&event_name), BusyState::NotBusy);
        // The per-user event DACL grants a plain test token only read access,
        // so let the first guard close the last handles before creating the
        // pair again (same reason as in the cross-thread contention test).
        drop(first);
        assert_eq!(probe_busy_event_named(&event_name), BusyState::NotPresent);

        // After a successful release the same thread may acquire a fresh pair.
        let mut again = acquired(
            try_acquire_named(&mutex_name, &event_name, true).expect("acquire after release"),
        );
        assert_eq!(probe_busy_event_named(&event_name), BusyState::Busy);
        again.release().expect("release reacquired lock");
        drop(again);
        assert_eq!(probe_busy_event_named(&event_name), BusyState::NotPresent);
    }

    #[test]
    fn drop_releases_mutex_event_and_thread_owned_mark() {
        let (mutex_name, event_name) = local_test_names("drop-release");
        let lock = acquired(
            try_acquire_named(&mutex_name, &event_name, true).expect("acquire"),
        );
        assert_eq!(probe_busy_event_named(&event_name), BusyState::Busy);
        drop(lock);
        assert_eq!(probe_busy_event_named(&event_name), BusyState::NotPresent);

        let mut again = acquired(
            try_acquire_named(&mutex_name, &event_name, true).expect("acquire after drop"),
        );
        assert_eq!(probe_busy_event_named(&event_name), BusyState::Busy);
        again.release().expect("release after drop");
        drop(again);
        assert_eq!(probe_busy_event_named(&event_name), BusyState::NotPresent);
    }

    #[test]
    fn missing_busy_event_without_create_releases_mutex_and_leaves_no_thread_mark() {
        let (mutex_name, event_name) = local_test_names("event-missing");
        let wide = wide_with_nul(&mutex_name);
        let anchor = OwnedHandle::new(unsafe { CreateMutexW(ptr::null(), 0, wide.as_ptr()) })
            .expect("create anchor mutex");
        // The event does not exist and allow_create=false: acquisition owns
        // the mutex briefly and must release it without leaving a TLS mark.
        let failed = try_acquire_named(&mutex_name, &event_name, false);
        assert!(matches!(failed, Err(LockError::EventCreationNotAllowed)));
        let mut lock = acquired(
            try_acquire_named(&mutex_name, &event_name, true)
                .expect("acquire after failed event creation"),
        );
        assert_eq!(probe_busy_event_named(&event_name), BusyState::Busy);
        lock.release().expect("release");
        drop(lock);
        drop(anchor);
        assert_eq!(probe_busy_event_named(&event_name), BusyState::NotPresent);
    }

    #[test]
    fn abandoned_mutex_is_reacquired_as_abandoned_and_still_signals_busy() {
        let (mutex_name, event_name) = local_test_names("abandoned");
        let wide = wide_with_nul(&mutex_name);
        // Keep one handle open in the main thread so the object (and its
        // abandoned state) survives the owner thread's exit.
        let anchor = OwnedHandle::new(unsafe { CreateMutexW(ptr::null(), 0, wide.as_ptr()) })
            .expect("create Local test mutex");

        let thread_name = mutex_name.clone();
        std::thread::scope(|scope| {
            scope.spawn(move || {
                let wide = wide_with_nul(&thread_name);
                let handle = unsafe { OpenMutexW(MUTEX_MODIFY_STATE | SYNCHRONIZE, 0, wide.as_ptr()) };
                assert!(!handle.is_null(), "worker OpenMutexW failed: {}", last_error());
                assert_eq!(unsafe { WaitForSingleObject(handle, 0) }, WAIT_OBJECT_0);
                // Exit the thread without ReleaseMutex and while the handle is
                // still open: thread termination closes it and marks the mutex
                // abandoned. Closing it explicitly while the thread still runs
                // would not be an abandonment.
            });
        });
        // Under parallel test load the kernel may complete the dead thread's
        // cleanup just after join returns. Give abandonment a brief moment to
        // become visible before probing it.
        std::thread::sleep(std::time::Duration::from_millis(50));

        let mut lock = match try_acquire_named(&mutex_name, &event_name, true)
            .expect("acquire abandoned mutex")
        {
            AcquireOutcome::Abandoned(lock) => lock,
            other => panic!("expected Abandoned, got {other:?}"),
        };
        assert!(lock.was_abandoned());
        assert_eq!(probe_busy_event_named(&event_name), BusyState::Busy);
        lock.release().expect("release abandoned lock");
        drop(lock);
        drop(anchor);
        assert_eq!(probe_busy_event_named(&event_name), BusyState::NotPresent);
    }

    struct LockOwnerProcess(Child);

    impl LockOwnerProcess {
        fn wait_for_exit(&self) -> u32 {
            // SAFETY: the Child owns a live process handle even after exit.
            unsafe { WaitForSingleObject(self.0.as_raw_handle(), PROCESS_EXIT_TIMEOUT_MS) }
        }
    }

    impl Drop for LockOwnerProcess {
        fn drop(&mut self) {
            // The test may have panicked before terminating its child.
            let _ = self.0.kill();
            let _ = self.wait_for_exit();
        }
    }

    #[test]
    #[ignore = "spawned by the Local or unique Global abandonment test"]
    fn local_process_lock_owner() {
        let stem = std::env::var(PROCESS_LOCK_STEM_ENV).expect("parent-provided test names");
        if stem.starts_with(GLOBAL_TEST_PREFIX) {
            let (mutex, _) = global_test_names("reverse-abandoned");
            assert_eq!(format!("{stem}.Cleanup"), mutex);
        } else {
            assert!(stem.starts_with(r"Local\MemReduct.RsDev.Test.process-abandonment."));
        }
        let _lock = acquired(
            try_acquire_named(&format!("{stem}.Cleanup"), &format!("{stem}.Busy"), false)
                .expect("child acquires the Local lock"),
        );
        {
            let mut stdout = std::io::stdout().lock();
            writeln!(stdout, "Test lock ready {}", std::process::id()).expect("notify parent");
            stdout.flush().expect("flush readiness notification");
        }
        // The parent terminates this process while its guard is still live.
        // This timeout also lets the helper exit if its parent disappears.
        std::thread::sleep(PROCESS_READY_TIMEOUT * 2);
        panic!("parent did not terminate the lock owner");
    }

    #[test]
    fn local_lock_contends_across_processes_and_recovers_after_owner_exit() {
        let (mutex_name, event_name) = local_test_names("process-abandonment");
        let mutex_wide = wide_with_nul(&mutex_name);
        let event_wide = wide_with_nul(&event_name);
        // Keep the objects alive across process exit. The Local test uses the
        // default DACL so both processes can modify the event with the same token.
        // SAFETY: the names are NUL-terminated and the handles are non-inheritable.
        let _mutex_anchor =
            OwnedHandle::new(unsafe { CreateMutexW(ptr::null(), 0, mutex_wide.as_ptr()) })
                .expect("create Local mutex without taking ownership");
        let event_anchor =
            OwnedHandle::new(unsafe { CreateEventW(ptr::null(), 1, 0, event_wide.as_ptr()) })
                .expect("create Local manual-reset busy event");
        abandon_rust_child(&mutex_name, &event_name, &event_anchor);
        let mut lock = match try_acquire_named(&mutex_name, &event_name, false)
            .expect("parent acquires the mutex after owner process exit")
        {
            AcquireOutcome::Abandoned(lock) => lock,
            other => panic!("expected WAIT_ABANDONED, got {other:?}"),
        };
        assert!(lock.was_abandoned());
        assert_eq!(probe_busy_event_named(&event_name), BusyState::Busy);
        lock.release().expect("release recovered lock");
        assert_eq!(probe_busy_event_named(&event_name), BusyState::NotBusy);
    }

    fn abandon_rust_child(mutex_name: &str, event_name: &str, event_anchor: &OwnedHandle) {
        let stem = mutex_name.strip_suffix(".Cleanup").expect("test name stem");
        assert_eq!(probe_busy_event_named(event_name), BusyState::NotBusy);

        let mut owner = LockOwnerProcess(
            Command::new(std::env::current_exe().expect("current test executable"))
                .args([
                    "--exact",
                    "g2_lock::tests::local_process_lock_owner",
                    "--ignored",
                    "--nocapture",
                ])
                .env(PROCESS_LOCK_STEM_ENV, stem)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .spawn()
                .expect("spawn test lock owner"),
        );
        let ready_line = format!("Test lock ready {}", owner.0.id());
        let stdout = owner.0.stdout.take().expect("owner stdout pipe");
        let (ready_tx, ready_rx) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                match line {
                    Ok(line) if line.ends_with(&ready_line) => {
                        let _ = ready_tx.send(());
                        return;
                    }
                    Ok(_) => (),
                    Err(_) => return,
                }
            }
        });
        ready_rx
            .recv_timeout(PROCESS_READY_TIMEOUT)
            .expect("owner signals readiness through its stdout pipe");

        assert!(matches!(
            try_acquire_named(mutex_name, event_name, false).expect("parent's contended wait"),
            AcquireOutcome::Busy
        ));
        assert_eq!(probe_busy_event_named(event_name), BusyState::Busy);

        owner.0.kill().expect("terminate the specific owner process");
        assert_eq!(owner.wait_for_exit(), WAIT_OBJECT_0, "owner process exited");
        assert_eq!(probe_busy_event_named(event_name), BusyState::Busy);
        // A killed owner cannot reset the busy event. Clear that stale signal
        // here to prove the abandoned-acquire path actually signals it again.
        // SAFETY: event_anchor owns a live event with modification access.
        assert_ne!(unsafe { ResetEvent(event_anchor.raw()) }, 0);
        assert_eq!(probe_busy_event_named(event_name), BusyState::NotBusy);
    }

    // --- Drop diagnostics (local names, no elevation) -----------------------

    // The failure counter is process-wide while the tests run in parallel.
    // Serialize the two Drop-failure tests so their before/after deltas are
    // isolated from each other.
    static DROP_DIAGNOSTIC_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn default_security_anchors(mutex_name: &str, event_name: &str) -> (OwnedHandle, OwnedHandle) {
        // NULL security attributes: the default DACL lets this same plain-token
        // process open both objects for modify. This models a permissive test
        // pair; production rides on the restricted SDDL created by g2_lock.
        let wide_mutex = wide_with_nul(mutex_name);
        let wide_event = wide_with_nul(event_name);
        // SAFETY: names are NUL-terminated, handles are checked below.
        let mutex = OwnedHandle::new(unsafe { CreateMutexW(ptr::null(), 0, wide_mutex.as_ptr()) })
            .expect("create anchor mutex");
        let event =
            OwnedHandle::new(unsafe { CreateEventW(ptr::null(), 1, 0, wide_event.as_ptr()) })
                .expect("create anchor event");
        (mutex, event)
    }

    fn mutex_is_free(mutex_name: &str) -> bool {
        let wide = wide_with_nul(mutex_name);
        std::thread::scope(|scope| {
            scope
                .spawn(move || {
                    // SAFETY: name is NUL-terminated; handle is checked.
                    let handle = unsafe {
                        OpenMutexW(MUTEX_MODIFY_STATE | SYNCHRONIZE, 0, wide.as_ptr())
                    };
                    if handle.is_null() {
                        return false;
                    }
                    // SAFETY: the handle is valid; zero timeout is non-blocking.
                    let wait = unsafe { WaitForSingleObject(handle, 0) };
                    if wait == WAIT_OBJECT_0 || wait == WAIT_ABANDONED {
                        // SAFETY: this thread owns the mutex after the wait.
                        let released = unsafe { ReleaseMutex(handle) } != 0;
                        unsafe { CloseHandle(handle) };
                        return released;
                    }
                    unsafe { CloseHandle(handle) };
                    false
                })
                .join()
                .expect("mutex probe thread")
        })
    }

    #[test]
    fn smoke_lock_rejects_names_outside_its_own_pair() {
        let (mutex, event) = local_test_names("wrong-smoke-name");
        assert!(try_acquire_smoke_local(&mutex, &event).is_err());
        assert_eq!(probe_busy_event_named(&event), BusyState::NotPresent);
    }

    #[test]
    fn failed_acquire_reports_release_error_and_preserves_thread_mark() {
        let (mutex_name, event_name) = local_test_names("acquire-rollback");
        let (anchor, _event) = default_security_anchors(&mutex_name, &event_name);
        // SAFETY: the anchor owns a live mutex handle. Simulate loss of the
        // acquisition handle while preserving a second one for safe cleanup.
        assert_eq!(unsafe { WaitForSingleObject(anchor.raw(), 0) }, WAIT_OBJECT_0);
        let invalid = OwnedHandle(ptr::null_mut());
        let error = release_after_failed_acquire(
            &invalid,
            &mutex_name,
            LockError::win32("SetEvent", ERROR_ACCESS_DENIED),
        );
        assert!(matches!(error, LockError::Win32 {
            operation: "ReleaseMutex (acquire rollback)", code
        } if code != 0));
        assert!(thread_holds_lock(&mutex_name));
        assert!(!mutex_is_free(&mutex_name));
        // SAFETY: same owning thread and live anchor.
        assert_ne!(unsafe { ReleaseMutex(anchor.raw()) }, 0);
        unmark_thread_lock(&mutex_name);
    }

    #[test]
    fn drop_records_release_mutex_failure_and_keeps_ownership_mark() {
        let _serial = DROP_DIAGNOSTIC_TEST_LOCK
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let (mutex_name, event_name) = local_test_names("drop-release-failure");
        let (mutex_anchor, event_anchor) = default_security_anchors(&mutex_name, &event_name);
        let _ = take_last_drop_release_error();
        let before = drop_release_failures();

        let mut lock = acquired(
            try_acquire_named(&mutex_name, &event_name, true).expect("acquire"),
        );
        assert_eq!(probe_busy_event_named(&event_name), BusyState::Busy);

        // Force a real Win32 failure: close the mutex handle behind the
        // guard's back. ReleaseMutex on the now-invalid handle fails.
        assert_ne!(unsafe { CloseHandle(lock.mutex.raw()) }, 0);
        lock.mutex.0 = ptr::null_mut();
        drop(lock);

        assert_eq!(drop_release_failures(), before + 1);
        match take_last_drop_release_error() {
            Some(LockError::Win32 { operation: "ReleaseMutex", code }) => {
                assert_ne!(code, 0, "ReleaseMutex error must carry GetLastError");
            }
            other => panic!("Drop must record the ReleaseMutex failure, got {other:?}"),
        }
        // Ownership was not ended: the owning thread is still marked and a
        // recursive attempt must be refused as Busy.
        assert!(thread_holds_lock(&mutex_name));
        assert!(matches!(
            try_acquire_named(&mutex_name, &event_name, true).expect("recursive attempt"),
            AcquireOutcome::Busy
        ));
        // ResetEvent ran before the failed ReleaseMutex, so the busy event is
        // no longer signalled although the mutex is still owned.
        assert_eq!(probe_busy_event_named(&event_name), BusyState::NotBusy);

        // The thread still owns the kernel mutex; release it through the anchor
        // handle (same owning thread) to clean up this isolated test name.
        assert_ne!(unsafe { ReleaseMutex(mutex_anchor.raw()) }, 0);
        unmark_thread_lock(&mutex_name);
        drop(event_anchor);
        drop(mutex_anchor);
        assert_eq!(probe_busy_event_named(&event_name), BusyState::NotPresent);
    }

    #[test]
    fn drop_records_reset_event_failure_after_mutex_was_released() {
        let _serial = DROP_DIAGNOSTIC_TEST_LOCK
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let (mutex_name, event_name) = local_test_names("drop-reset-failure");
        let (mutex_anchor, event_anchor) = default_security_anchors(&mutex_name, &event_name);
        let _ = take_last_drop_release_error();
        let before = drop_release_failures();

        let mut lock = acquired(
            try_acquire_named(&mutex_name, &event_name, true).expect("acquire"),
        );
        assert_eq!(probe_busy_event_named(&event_name), BusyState::Busy);

        // Force a real ResetEvent failure: the event handle is gone, the mutex
        // handle stays valid. Drop resets first, then releases the mutex.
        assert_ne!(unsafe { CloseHandle(lock.busy_event.raw()) }, 0);
        lock.busy_event.0 = ptr::null_mut();
        drop(lock);

        assert_eq!(drop_release_failures(), before + 1);
        match take_last_drop_release_error() {
            Some(LockError::Win32 { operation: "ResetEvent", code }) => {
                assert_ne!(code, 0, "ResetEvent error must carry GetLastError");
            }
            other => panic!("Drop must record the ResetEvent failure, got {other:?}"),
        }
        // ReleaseMutex succeeded despite the event error: ownership ended and
        // the thread-local mark must be cleared.
        assert!(!thread_holds_lock(&mutex_name));
        assert!(
            mutex_is_free(&mutex_name),
            "mutex must be free after ReleaseMutex succeeded"
        );
        // The missed reset leaves the busy event signalled.
        assert_eq!(probe_busy_event_named(&event_name), BusyState::Busy);
        assert_ne!(unsafe { ResetEvent(event_anchor.raw()) }, 0);
        assert_eq!(probe_busy_event_named(&event_name), BusyState::NotBusy);

        // The same thread can acquire and release the pair again.
        let mut again = acquired(
            try_acquire_named(&mutex_name, &event_name, true).expect("reacquire"),
        );
        assert_eq!(probe_busy_event_named(&event_name), BusyState::Busy);
        again.release().expect("release reacquired lock");
        assert_eq!(probe_busy_event_named(&event_name), BusyState::NotBusy);
        drop(again);
        drop(event_anchor);
        drop(mutex_anchor);
        assert_eq!(probe_busy_event_named(&event_name), BusyState::NotPresent);
    }

    // --- Unique Global-name protocol checks (scripts/test-rust-lock.ps1) ----
    //
    // These tests never use the production names. The script supplies a fresh
    // random GUID prefix via MEMREDUCT_G2_LOCK_TEST_PREFIX; every generated
    // name is checked to carry that prefix and to differ from production.
    // The C peer includes the exact guard from the patched C snapshot.
    // A separate fixture supplies a writable event for two ordinary tokens.

    const GLOBAL_TEST_PREFIX_ENV: &str = "MEMREDUCT_G2_LOCK_TEST_PREFIX";
    const GLOBAL_TEST_PREFIX: &str = r"Global\MemReduct.RsDev.Test.LockProto.";
    const C_PEER_ENV: &str = "MEMREDUCT_G2_LOCK_PEER";
    const C_ENTRY_ENV: &str = "MEMREDUCT_G2_LOCK_C_ENTRY";

    fn require_ordinary_token() {
        assert!(
            matches!(crate::win::try_is_ordinary_token(), Ok(true)),
            "an ordinary token must be verified before running a lock probe"
        );
    }

    fn global_test_names(tag: &str) -> (String, String) {
        require_ordinary_token();
        let prefix = std::env::var(GLOBAL_TEST_PREFIX_ENV).unwrap_or_else(|_| {
            panic!("{GLOBAL_TEST_PREFIX_ENV} is not set; run scripts/test-rust-lock.ps1")
        });
        let unique = prefix.strip_prefix(GLOBAL_TEST_PREFIX).unwrap_or_else(|| {
            panic!("{GLOBAL_TEST_PREFIX_ENV} must start with {GLOBAL_TEST_PREFIX}: {prefix}")
        });
        assert!(
            unique.len() == 32 && unique.bytes().all(|byte| byte.is_ascii_hexdigit()),
            "unexpected Global test suffix: {unique}"
        );
        let mutex = format!("{prefix}.{tag}.Cleanup");
        let event = format!("{prefix}.{tag}.Busy");
        assert_ne!(mutex, CLEANUP_MUTEX_NAME);
        assert_ne!(event, CLEANUP_BUSY_EVENT_NAME);
        assert!(mutex.starts_with(GLOBAL_TEST_PREFIX));
        assert!(event.starts_with(GLOBAL_TEST_PREFIX));
        (mutex, event)
    }

    fn c_peer_path() -> std::path::PathBuf {
        std::path::PathBuf::from(std::env::var_os(C_PEER_ENV).unwrap_or_else(|| {
            panic!("{C_PEER_ENV} is not set; run scripts/test-rust-lock.ps1")
        }))
    }

    fn run_c_peer(args: &[&str]) -> String {
        let output = Command::new(c_peer_path())
            .args(args)
            .stdin(Stdio::null())
            .output()
            .expect("spawn C lock peer");
        assert!(
            output.status.success(),
            "C peer {args:?} failed: {:?}; stdout={}; stderr={}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout)
            .trim()
            .replace("\r\n", "\n")
    }

    struct CPeer {
        child: Child,
        stdin: ChildStdin,
        stdout: mpsc::Receiver<String>,
    }

    impl CPeer {
        fn hold(mutex: &str, event: &str) -> Self {
            Self::spawn("hold", mutex, event)
        }

        fn hold_restricted(mutex: &str, event: &str) -> Self {
            Self::spawn("hold-restricted", mutex, event)
        }

        fn spawn(command: &str, mutex: &str, event: &str) -> Self {
            let mut child = Command::new(c_peer_path())
                .args([command, "--mutex", mutex, "--event", event])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit())
                .spawn()
                .expect("spawn C peer hold");
            let stdin = child.stdin.take().expect("C peer stdin");
            let pipe = BufReader::new(child.stdout.take().expect("C peer stdout"));
            let (tx, stdout) = mpsc::channel();
            std::thread::spawn(move || {
                for line in pipe.lines().map_while(Result::ok) {
                    if tx.send(line).is_err() {
                        break;
                    }
                }
            });
            Self { child, stdin, stdout }
        }

        fn read_line(&mut self) -> String {
            self.stdout.recv_timeout(PROCESS_READY_TIMEOUT).expect("C peer response")
        }

        fn send(&mut self, line: &str) {
            writeln!(self.stdin, "{line}").expect("write C peer stdin");
            self.stdin.flush().expect("flush C peer stdin");
        }

        fn release(&mut self) {
            self.send("RELEASE");
            let line = self.read_line();
            assert!(
                line.starts_with("RELEASED reset=1 release=1"),
                "unexpected C release line: {line}"
            );
        }

        fn exit(mut self) -> std::process::ExitStatus {
            self.send("EXIT");
            self.child.wait().expect("wait C peer exit")
        }

        fn kill_and_wait(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    impl Drop for CPeer {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    #[test]
    #[ignore = "run scripts/test-rust-lock.ps1 (unique Global names, C protocol peer)"]
    fn global_lock_c_protocol_both_directions_and_reacquire() {
        let (mutex_name, event_name) = global_test_names("bilateral");
        assert_eq!(probe_busy_event_named(&event_name), BusyState::NotPresent);

        // 1. Production-SDDL objects are created by the same Rust path the
        //    elevated cleaner uses (allow_create=true only in this probe).
        let mut lock = acquired(
            try_acquire_named(&mutex_name, &event_name, true).expect("Global create+acquire"),
        );
        assert_eq!(probe_busy_event_named(&event_name), BusyState::Busy);
        // A plain-token process may query the busy event (read-only ACE) and
        // must see contention on the mutex.
        assert_eq!(run_c_peer(&["probe", "--event", &event_name]), "EVENT=BUSY");
        assert_eq!(
            run_c_peer(&["attempt", "--mutex", &mutex_name, "--event", &event_name]),
            "BUSY"
        );

        lock.release().expect("release the created pair");
        assert_eq!(probe_busy_event_named(&event_name), BusyState::NotBusy);
        assert_eq!(
            run_c_peer(&["probe", "--event", &event_name]),
            "EVENT=NOTBUSY"
        );

        // Under a plain token the event DACL (user: SYNCHRONIZE|EVENT_QUERY_STATE
        // only) denies EVENT_MODIFY_STATE. A peer that wins the free mutex then
        // cannot open the event, must release the mutex and fail closed.
        let denied = run_c_peer(&["attempt", "--mutex", &mutex_name, "--event", &event_name]);
        assert_eq!(denied, "EVENT_ACCESS_DENIED\nMUTEX_RELEASED=1");
        assert!(
            mutex_is_free(&mutex_name),
            "peer released the mutex after event denial"
        );

        // The last guard handle still keeps the restricted pair alive until drop.
        drop(lock);
        assert_eq!(probe_busy_event_named(&event_name), BusyState::NotPresent);

        // 2. C creates the mutex. A test-only writable event permits both
        //    ordinary processes to reopen the same event for modification.
        let mut peer = CPeer::hold(&mutex_name, &event_name);
        let ready = peer.read_line();
        assert!(
            ready.starts_with("READY outcome=ACQUIRED"),
            "unexpected READY: {ready}"
        );
        assert!(matches!(
            try_acquire_named(&mutex_name, &event_name, true).expect("contended wait"),
            AcquireOutcome::Busy
        ));
        assert_eq!(probe_busy_event_named(&event_name), BusyState::Busy);

        // C releases, keeps its handles: event must be NotBusy, objects stay.
        peer.release();
        assert_eq!(probe_busy_event_named(&event_name), BusyState::NotBusy);

        // Rust re-acquires the same live pair from the plain token.
        let mut again = acquired(
            try_acquire_named(&mutex_name, &event_name, true)
                .expect("reacquire after C release"),
        );
        assert_eq!(probe_busy_event_named(&event_name), BusyState::Busy);
        again.release().expect("release reacquired lock");
        assert_eq!(probe_busy_event_named(&event_name), BusyState::NotBusy);

        // C re-acquires through the same live pair while Rust's guard handles
        // are still open, then resets/releases and verifies its own event state.
        let c_again = run_c_peer(&["attempt", "--mutex", &mutex_name, "--event", &event_name]);
        assert_eq!(
            c_again,
            "ACQUIRED\nEVENT=BUSY\nRELEASED reset=1 release=1\nEVENT=NOTBUSY"
        );
        assert_eq!(probe_busy_event_named(&event_name), BusyState::NotBusy);

        // Close handles: C exits, Rust drops its guard; the last handles close.
        let status = peer.exit();
        assert!(status.success(), "C peer exit status: {status:?}");
        assert_eq!(probe_busy_event_named(&event_name), BusyState::NotBusy);
        drop(again);
        assert_eq!(probe_busy_event_named(&event_name), BusyState::NotPresent);
    }

    #[test]
    #[ignore = "run scripts/test-rust-lock.ps1 (unique Global names, C protocol peer)"]
    fn global_abandoned_owner_through_external_handles_and_busy_event_reset() {
        let (mutex_name, event_name) = global_test_names("abandoned");
        let mut peer = CPeer::hold(&mutex_name, &event_name);
        let ready = peer.read_line();
        assert!(
            ready.starts_with("READY outcome=ACQUIRED"),
            "unexpected READY: {ready}"
        );

        // External descriptors owned by this process keep both named objects
        // alive after the owner process dies unexpectedly.
        let wide_mutex = wide_with_nul(&mutex_name);
        let wide_event = wide_with_nul(&event_name);
        let mutex_anchor = open_mutex(&wide_mutex, MUTEX_MODIFY_STATE | SYNCHRONIZE)
            .expect("anchor mutex open");
        let event_anchor =
            open_event(&wide_event, EVENT_MODIFY_STATE | SYNCHRONIZE).expect("anchor event open");

        peer.kill_and_wait();
        std::thread::sleep(Duration::from_millis(50));

        // The dead owner leaves the stale busy signal; clear it via the
        // external handle to prove the reacquire path sets it again.
        assert_eq!(probe_busy_event_named(&event_name), BusyState::Busy);
        assert_ne!(unsafe { ResetEvent(event_anchor.raw()) }, 0);
        assert_eq!(probe_busy_event_named(&event_name), BusyState::NotBusy);

        let mut lock = match try_acquire_named(&mutex_name, &event_name, true)
            .expect("abandoned reacquire")
        {
            AcquireOutcome::Abandoned(lock) => lock,
            other => panic!("expected Abandoned, got {other:?}"),
        };
        assert!(lock.was_abandoned());
        assert_eq!(probe_busy_event_named(&event_name), BusyState::Busy);
        lock.release().expect("release abandoned lock");
        assert_eq!(probe_busy_event_named(&event_name), BusyState::NotBusy);
        drop(lock);
        drop(event_anchor);
        drop(mutex_anchor);
        assert_eq!(probe_busy_event_named(&event_name), BusyState::NotPresent);
    }

    #[test]
    #[ignore = "run scripts/test-rust-lock.ps1 (unique Global names, C protocol peer)"]
    fn global_inaccessible_and_missing_busy_event_fail_closed() {
        let (mutex_name, event_name) = global_test_names("inaccessible");
        let wide_mutex = wide_with_nul(&mutex_name);
        let wide_event = wide_with_nul(&event_name);
        let mutex_anchor =
            OwnedHandle::new(unsafe { CreateMutexW(ptr::null(), 0, wide_mutex.as_ptr()) })
                .expect("create mutex anchor");
        let sid = current_user_sid_string().expect("user SID");
        // No ACE for the current user: the plain token cannot open this event.
        let deny_user_sddl = format!("O:{sid}D:P(A;;GA;;;SY)(A;;GA;;;BA)");
        let descriptor = build_security_descriptor(&deny_user_sddl).expect("deny-user SDDL");
        let event_anchor =
            create_busy_event(&wide_event, &descriptor).expect("create deny-user event");

        // The probe maps access denial to Unknown, never to NotBusy.
        assert_eq!(probe_busy_event_named(&event_name), BusyState::Unknown);
        assert_eq!(BusyState::Unknown.as_optional_bool(), None);
        assert_eq!(
            run_c_peer(&["attempt", "--mutex", &mutex_name, "--event", &event_name]),
            "EVENT_ACCESS_DENIED\nMUTEX_RELEASED=1"
        );
        assert!(mutex_is_free(&mutex_name));

        // Acquisition owns the mutex, then fails the event open, and must
        // release the mutex again without leaving any ownership mark.
        let error = try_acquire_named(&mutex_name, &event_name, true)
            .expect_err("event is inaccessible");
        match error {
            LockError::Win32 {
                operation: "OpenEventW",
                code: ERROR_ACCESS_DENIED,
            } => {}
            other => panic!("expected OpenEventW/access denied, got {other:?}"),
        }
        assert!(
            !thread_holds_lock(&mutex_name),
            "failed acquire must not leave a thread mark"
        );
        // Our anchors still hold the event in a non-signalled state.
        assert_eq!(
            unsafe { WaitForSingleObject(event_anchor.raw(), 0) },
            WAIT_TIMEOUT
        );
        assert!(
            mutex_is_free(&mutex_name),
            "failed acquire must release the mutex"
        );

        drop(event_anchor);
        drop(mutex_anchor);
        assert_eq!(probe_busy_event_named(&event_name), BusyState::NotPresent);

        // Missing event with creation not allowed: fail closed and release the
        // mutex; no event is created as a side effect.
        let (missing_mutex, missing_event) = global_test_names("missing-event");
        let wide_missing = wide_with_nul(&missing_mutex);
        let missing_anchor =
            OwnedHandle::new(unsafe { CreateMutexW(ptr::null(), 0, wide_missing.as_ptr()) })
                .expect("create missing-event mutex anchor");
        assert_eq!(probe_busy_event_named(&missing_event), BusyState::NotPresent);
        assert_eq!(
            run_c_peer(&["attempt-existing", "--mutex", &missing_mutex, "--event", &missing_event]),
            "EVENT_NOT_PRESENT\nMUTEX_RELEASED=1"
        );
        assert!(mutex_is_free(&missing_mutex));
        let refused = try_acquire_named(&missing_mutex, &missing_event, false)
            .expect_err("missing event");
        assert!(matches!(refused, LockError::EventCreationNotAllowed));
        assert_eq!(probe_busy_event_named(&missing_event), BusyState::NotPresent);
        assert!(!thread_holds_lock(&missing_mutex));
        assert!(
            mutex_is_free(&missing_mutex),
            "missing-event refusal must release the mutex"
        );
        drop(missing_anchor);
    }

    #[test]
    #[ignore = "run scripts/test-rust-lock.ps1 (unique Global names, C lock guard)"]
    fn global_c_recovers_after_rust_owner_exits() {
        let (mutex, event) = global_test_names("reverse-abandoned");
        let (mutex_anchor, event_anchor) = default_security_anchors(&mutex, &event);
        abandon_rust_child(&mutex, &event, &event_anchor);
        assert_eq!(
            run_c_peer(&["attempt", "--mutex", &mutex, "--event", &event]),
            "ABANDONED\nEVENT=BUSY\nRELEASED reset=1 release=1\nEVENT=NOTBUSY"
        );
        assert!(mutex_is_free(&mutex));
        assert_eq!(probe_busy_event_named(&event), BusyState::NotBusy);
        drop(event_anchor);
        drop(mutex_anchor);
        assert_eq!(probe_busy_event_named(&event), BusyState::NotPresent);
    }

    #[test]
    #[ignore = "run scripts/test-rust-lock.ps1 (unique Global names, C SDDL)"]
    fn global_c_creator_restricts_event_and_rejects_reentry() {
        let (mutex, event) = global_test_names("c-sddl");
        let mut peer = CPeer::hold_restricted(&mutex, &event);
        assert!(peer.read_line().starts_with("READY outcome=ACQUIRED"));
        assert_eq!(probe_busy_event_named(&event), BusyState::Busy);
        assert!(matches!(
            try_acquire_named(&mutex, &event, false).expect("contended restricted mutex"),
            AcquireOutcome::Busy
        ));
        peer.send("REENTER");
        assert_eq!(peer.read_line(), "REENTRY=BUSY");
        assert_eq!(probe_busy_event_named(&event), BusyState::Busy);
        peer.release();
        assert_eq!(probe_busy_event_named(&event), BusyState::NotBusy);
        assert_eq!(
            run_c_peer(&["attempt", "--mutex", &mutex, "--event", &event]),
            "EVENT_ACCESS_DENIED\nMUTEX_RELEASED=1"
        );
        assert!(matches!(
            try_acquire_named(&mutex, &event, false),
            Err(LockError::Win32 { operation: "OpenEventW", code: ERROR_ACCESS_DENIED })
        ));
        assert!(mutex_is_free(&mutex));
        assert!(peer.exit().success());
        assert_eq!(probe_busy_event_named(&event), BusyState::NotPresent);
    }

    #[test]
    #[ignore = "run scripts/test-rust-lock.ps1 (C entry elevation refusal only)"]
    fn c_entry_refuses_cleanup_before_the_lock_under_ordinary_token() {
        require_ordinary_token();
        let entry = std::env::var_os(C_ENTRY_ENV).expect("C entry helper is required");
        let output = Command::new(entry)
            .stdin(Stdio::null())
            .output()
            .expect("run C entry helper");
        assert!(
            output.status.success(),
            "C entry helper failed: {:?}; stderr={}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        let text = String::from_utf8_lossy(&output.stdout).replace("\r\n", "\n");
        assert_eq!(
            text,
            concat!(
                "elevated=0\nreturned=0\nelevation_required=1\ncompleted=0\n",
                "region_count=0\nstats_updated=0\nbytes_before=0\nbytes_after=0\n"
            )
        );
    }
}
