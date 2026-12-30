//! Windows desktop integration for the G2 preview host.

#![cfg(windows)]

use std::cell::Cell;
use std::ffi::{OsStr, OsString, c_void};
use std::io;
use std::mem::{size_of, size_of_val, zeroed};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::ptr;
use std::thread;
use std::time::{Duration, Instant};

use crate::g2_win_gui::{self as gui, Hwnd, HwndRaw, WM_APP, post_message, register_window_message};
use crate::win::{Win32Error, wide_with_nul};

pub const ACTIVATE_MESSAGE: u32 = WM_APP + 3;
pub const ELEVATED_HANDOFF_ARG: &str = "--elevated-handoff";
pub const HANDOFF_PREFIX: &str = "--handoff-intent=";
#[cfg(not(test))]
const HANDOFF_CLASS: &str = "MemReduct.Preview.Handoff.v1";
#[cfg(test)]
const HANDOFF_CLASS: &str = "MemReduct.Preview.Test.Handoff.v1";
pub const AUTOSTART_VALUE_NAME: &str = "MemReduct.RsGui.Preview";
const AUTOSTART_ARG: &str = "--start-minimized";
const TRAY_CALLBACK_MESSAGE: u32 = WM_APP + 1;
const INSTANCE_MUTEX_NAME: &str = r"Local\MemReduct.RsGui.Preview.Instance.v1";
const RUN_KEY_PATH: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const INSTANCE_WAIT_MS: u32 = 10_000;
const COMMIT_WAIT: Duration = Duration::from_secs(2);
const ACTIVATION_WAIT: Duration = Duration::from_secs(2);
const ACTIVATION_RETRY: Duration = Duration::from_millis(25);

const ERROR_FILE_NOT_FOUND: i32 = 2;
const ERROR_ACCESS_DENIED: i32 = 5;
const ERROR_MORE_DATA: i32 = 234;
const ERROR_CANCELLED: i32 = 1223;
const ERROR_INVALID_WINDOW_HANDLE: i32 = 1400;
const MUTEX_ACCESS: u32 = 0x0010_0001; // SYNCHRONIZE | MUTEX_MODIFY_STATE
const WAIT_OBJECT_0: u32 = 0;
const WAIT_ABANDONED: u32 = 0x80;
const WAIT_TIMEOUT: u32 = 0x102;
const WAIT_FAILED: u32 = u32::MAX;
const MSGFLT_ALLOW: u32 = 1;
const SEE_MASK_NOCLOSEPROCESS: u32 = 0x40;
const SEE_MASK_NOASYNC: u32 = 0x100;
const SEE_MASK_FLAG_NO_UI: u32 = 0x400;
const SW_SHOWNORMAL: i32 = 1;
const SDDL_REVISION_1: u32 = 1;
const KEY_QUERY_VALUE: u32 = 1;
const KEY_SET_VALUE: u32 = 2;
const REG_SZ: u32 = 1;
const MAX_RUN_COMMAND_CHARS: usize = 260;

type Handle = *mut c_void;
type Hkey = *mut c_void;
const HKEY_CURRENT_USER: Hkey = 0x8000_0001_u32 as i32 as isize as Hkey;

#[repr(C)]
struct SecurityAttributes {
    length: u32,
    descriptor: *mut c_void,
    inherit_handle: i32,
}

#[repr(C)]
struct ShellExecuteInfo {
    size: u32,
    mask: u32,
    owner: HwndRaw,
    verb: *const u16,
    file: *const u16,
    parameters: *const u16,
    directory: *const u16,
    show: i32,
    instance: Handle,
    id_list: *mut c_void,
    class: *const u16,
    class_key: Hkey,
    hot_key: u32,
    icon_or_monitor: Handle,
    process: Handle,
}

#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(size_of::<ShellExecuteInfo>() == 112);
    assert!(std::mem::offset_of!(ShellExecuteInfo, process) == 104);
    assert!(size_of::<SecurityAttributes>() == 24);
};

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateMutexExW(
        attributes: *const SecurityAttributes,
        name: *const u16,
        flags: u32,
        access: u32,
    ) -> Handle;
    fn WaitForSingleObject(handle: Handle, milliseconds: u32) -> u32;
    fn CreateEventW(attributes: *const SecurityAttributes, manual: i32, initial: i32, name: *const u16) -> Handle;
    fn OpenEventW(access: u32, inherit: i32, name: *const u16) -> Handle;
    fn SetEvent(event: Handle) -> i32;
    fn ReleaseMutex(handle: Handle) -> i32;
    fn CloseHandle(handle: Handle) -> i32;
    fn LocalFree(memory: *mut c_void) -> *mut c_void;
    fn GetSystemDirectoryW(path: *mut u16, len: u32) -> u32;
    fn GetProcessId(process: Handle) -> u32;
    fn GetCurrentProcess() -> Handle;
    fn OpenProcess(access: u32, inherit: i32, pid: u32) -> Handle;
    fn QueryFullProcessImageNameW(process: Handle, flags: u32, path: *mut u16, len: *mut u32) -> i32;
}

#[link(name = "bcrypt")]
unsafe extern "system" {
    fn BCryptGenRandom(algorithm: Handle, buffer: *mut u8, size: u32, flags: u32) -> i32;
    fn BCryptHash(algorithm: Handle, secret: *const u8, secret_size: u32, data: *const u8,
                  size: u32, digest: *mut u8, digest_size: u32) -> i32;
}

/// Open the Windows Task Manager from the system directory.
pub fn open_task_manager() -> io::Result<()> {
    let mut buffer = vec![0u16; 32_768];
    // SAFETY: the buffer is writable for the supplied capacity.
    let length = unsafe { GetSystemDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) } as usize;
    if length == 0 {
        return Err(io::Error::last_os_error());
    }
    if length >= buffer.len() {
        return Err(io::Error::other("The system directory path is too long."));
    }
    let directory = PathBuf::from(OsString::from_wide(&buffer[..length]));
    Command::new(directory.join("Taskmgr.exe")).spawn()?;
    Ok(())
}

pub fn taskbar_dpi() -> u32 {
    let class = wide_with_nul("Shell_TrayWnd");
    // SAFETY: class is terminated and FindWindowW does not retain it.
    let taskbar = Hwnd::from_raw(unsafe { FindWindowW(class.as_ptr(), ptr::null()) });
    if taskbar.is_null() {
        return crate::g2_win_gui::get_dpi_for_system();
    }
    crate::g2_win_gui::get_dpi_for_window(taskbar)
}

#[link(name = "user32")]
unsafe extern "system" {
    fn FindWindowW(class_name: *const u16, title: *const u16) -> HwndRaw;
    fn GetWindowThreadProcessId(window: HwndRaw, process_id: *mut u32) -> u32;
    fn MsgWaitForMultipleObjectsEx(count: u32, handles: *const Handle, timeout: u32, mask: u32, flags: u32) -> u32;
    fn PeekMessageW(msg: *mut gui::Msg, window: HwndRaw, first: u32, last: u32, remove: u32) -> i32;
    fn TranslateMessage(msg: *const gui::Msg) -> i32;
    fn DispatchMessageW(msg: *const gui::Msg) -> isize;
    fn AllowSetForegroundWindow(process_id: u32) -> i32;
    fn ChangeWindowMessageFilterEx(
        window: HwndRaw,
        message: u32,
        action: u32,
        change_info: *mut c_void,
    ) -> i32;
}

#[link(name = "shell32")]
unsafe extern "system" {
    fn ShellExecuteExW(info: *mut ShellExecuteInfo) -> i32;
}

#[link(name = "advapi32")]
unsafe extern "system" {
    fn OpenProcessToken(process: Handle, access: u32, token: *mut Handle) -> i32;
    fn GetTokenInformation(token: Handle, class: u32, data: *mut c_void, len: u32, used: *mut u32) -> i32;
    fn EqualSid(first: *const c_void, second: *const c_void) -> i32;
    fn SetKernelObjectSecurity(handle: Handle, info: u32, descriptor: *const c_void) -> i32;
    fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
        string: *const u16,
        revision: u32,
        descriptor: *mut *mut c_void,
        size: *mut u32,
    ) -> i32;
    fn RegOpenKeyExW(
        parent: Hkey,
        subkey: *const u16,
        options: u32,
        access: u32,
        result: *mut Hkey,
    ) -> i32;
    fn RegCreateKeyExW(
        parent: Hkey,
        subkey: *const u16,
        reserved: u32,
        class: *mut u16,
        options: u32,
        access: u32,
        security: *const SecurityAttributes,
        result: *mut Hkey,
        disposition: *mut u32,
    ) -> i32;
    fn RegQueryValueExW(
        key: Hkey,
        name: *const u16,
        reserved: *mut u32,
        value_type: *mut u32,
        data: *mut u8,
        data_size: *mut u32,
    ) -> i32;
    fn RegSetValueExW(
        key: Hkey,
        name: *const u16,
        reserved: u32,
        value_type: u32,
        data: *const u8,
        data_size: u32,
    ) -> i32;
    fn RegDeleteValueW(key: Hkey, name: *const u16) -> i32;
    fn RegCloseKey(key: Hkey) -> i32;
    fn RegGetValueW(
        key: Hkey, subkey: *const u16, value: *const u16, flags: u32,
        kind: *mut u32, data: *mut c_void, byte_len: *mut u32,
    ) -> i32;
}

pub fn windows_prefers_dark_apps() -> bool {
    let path = wide_with_nul(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize");
    let name = wide_with_nul("AppsUseLightTheme");
    let mut light = 1u32;
    let mut size = size_of::<u32>() as u32;
    // SAFETY: strings are terminated and the output has room for a REG_DWORD.
    let status = unsafe {
        RegGetValueW(HKEY_CURRENT_USER, path.as_ptr(), name.as_ptr(), 0x10,
            ptr::null_mut(), (&mut light as *mut u32).cast(), &mut size)
    };
    status == 0 && light == 0
}

fn io_win32(error: Win32Error) -> io::Error {
    io::Error::from_raw_os_error(error.0 as i32)
}

#[derive(Debug)]
struct OwnedHandle(Handle);

impl OwnedHandle {
    fn new(raw: Handle) -> Option<Self> {
        if raw.is_null() {
            None
        } else {
            Some(Self(raw))
        }
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        // SAFETY: this wrapper owns one valid kernel handle.
        unsafe { CloseHandle(self.0) };
    }
}

struct SecurityDescriptor(*mut c_void);

impl Drop for SecurityDescriptor {
    fn drop(&mut self) {
        // SAFETY: the conversion API allocated this descriptor with LocalAlloc.
        unsafe { LocalFree(self.0) };
    }
}

thread_local! {
    static INSTANCE_HELD: Cell<bool> = const { Cell::new(false) };
}

/// Owns the GUI instance mutex on the acquiring thread until dropped.
/// The owned raw handle makes this type `!Send` and `!Sync`.
#[derive(Debug)]
pub struct SingleInstanceGuard {
    mutex: OwnedHandle,
}

impl SingleInstanceGuard {
    /// Attempt immediately on an ordinary launch. The elevated successor waits
    /// for the old UI to close and release ownership, up to 10 seconds.
    pub fn acquire(elevated_handoff: bool) -> io::Result<Option<Self>> {
        let milliseconds = if elevated_handoff { INSTANCE_WAIT_MS } else { 0 };
        Self::acquire_named(INSTANCE_MUTEX_NAME, milliseconds)
    }

    fn acquire_named(name: &str, milliseconds: u32) -> io::Result<Option<Self>> {
        // Windows mutexes are recursive. The GUI has one guard per UI thread.
        if INSTANCE_HELD.with(Cell::get) {
            return Ok(None);
        }

        let name = wide_with_nul(name);
        // The object's namespace scopes it to this login session. Both split
        // token levels can wait and release it even when the elevated token
        // creates it first. No caller receives a broadly writable handle.
        let sddl = wide_with_nul("D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;0x00100001;;;IU)S:(ML;;NW;;;ME)");
        let mut descriptor = ptr::null_mut();
        // SAFETY: sddl is NUL terminated and descriptor is a valid out pointer.
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                ptr::null_mut(),
            )
        } == 0 {
            return Err(io::Error::last_os_error());
        }
        let descriptor = SecurityDescriptor(descriptor);
        let attributes = SecurityAttributes {
            length: size_of::<SecurityAttributes>() as u32,
            descriptor: descriptor.0,
            inherit_handle: 0,
        };
        // SAFETY: attributes and name outlive the call. CreateMutexExW opens
        // or creates atomically with precisely the access needed by the guard.
        let handle = unsafe { CreateMutexExW(&attributes, name.as_ptr(), 0, MUTEX_ACCESS) };
        let mutex = OwnedHandle::new(handle).ok_or_else(io::Error::last_os_error)?;
        // SAFETY: mutex is a valid handle with SYNCHRONIZE access.
        match unsafe { WaitForSingleObject(mutex.0, milliseconds) } {
            WAIT_OBJECT_0 | WAIT_ABANDONED => {
                INSTANCE_HELD.with(|held| held.set(true));
                Ok(Some(Self { mutex }))
            }
            WAIT_TIMEOUT => Ok(None),
            WAIT_FAILED => Err(io::Error::last_os_error()),
            other => Err(io::Error::other(format!(
                "Unexpected instance mutex wait: {other:#x}"
            ))),
        }
    }
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        // SAFETY: only the thread that successfully waited can drop this guard.
        unsafe { ReleaseMutex(self.mutex.0) };
        let _ = INSTANCE_HELD.try_with(|held| held.set(false));
    }
}

/// Ask the running preview to show its main window. The bounded retry covers
/// concurrent starts, before the first window and its filter have been created.
pub fn signal_existing_instance(window_class: &str, window_title: &str) -> io::Result<bool> {
    let class = wide_with_nul(window_class);
    let title = wide_with_nul(window_title);
    let deadline = Instant::now() + ACTIVATION_WAIT;
    let mut last_post_error = None;
    loop {
        // SAFETY: both UTF-16 strings are NUL terminated.
        let window = Hwnd::from_raw(unsafe { FindWindowW(class.as_ptr(), title.as_ptr()) });
        if !window.is_null() {
            let mut process_id = 0;
            // SAFETY: these APIs use an opaque HWND and an initialized out pointer.
            // Foreground permission is best-effort under the normal Windows rules.
            unsafe {
                if GetWindowThreadProcessId(window.as_raw(), &mut process_id) != 0
                    && process_id != 0
                {
                    AllowSetForegroundWindow(process_id);
                }
            }
            match post_message(window, ACTIVATE_MESSAGE, 0, 0).map_err(io_win32) {
                Ok(()) => return Ok(true),
                Err(error)
                    if matches!(
                        error.raw_os_error(),
                        Some(ERROR_ACCESS_DENIED | ERROR_INVALID_WINDOW_HANDLE)
                    ) =>
                {
                    last_post_error = Some(error);
                }
                Err(error) => return Err(error),
            }
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return last_post_error.map_or(Ok(false), Err);
        }
        thread::sleep(remaining.min(ACTIVATION_RETRY));
    }
}

/// Allow only the three preview notifications expected from a lower integrity
/// process. The host must treat all message payloads as untrusted integers.
pub fn allow_elevated_messages(window: Hwnd, taskbar_created: u32) -> io::Result<()> {
    if window.is_null()
        || taskbar_created != register_window_message("TaskbarCreated").map_err(io_win32)?
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid Mem Reduct window or TaskbarCreated message",
        ));
    }
    let mut first_error = None;
    for message in [ACTIVATE_MESSAGE, TRAY_CALLBACK_MESSAGE, taskbar_created] {
        // SAFETY: this per-window API accepts an opaque HWND and documented
        // numeric message IDs. The optional CHANGEFILTERSTRUCT is unused.
        if unsafe {
            ChangeWindowMessageFilterEx(window.as_raw(), message, MSGFLT_ALLOW, ptr::null_mut())
        } == 0
        {
            let error = io::Error::last_os_error();
            first_error.get_or_insert(error);
        }
    }
    first_error.map_or(Ok(()), Err)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ElevationOutcome {
    Started,
    Cancelled,
}

/// A comparison key only. Neither this path digest nor the command line
/// selects a profile or supplies a cleanup mask to the worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandoffIntent {
    profile: String,
    mask: u32,
    confirm: bool,
    portable: bool,
}

impl HandoffIntent {
    pub fn new(profile: &Path, mask: u32, confirm: bool, portable: bool) -> Self {
        let bytes: Vec<u8> = profile.as_os_str().encode_wide().flat_map(u16::to_le_bytes).collect();
        let mut digest = [0u8; 32];
        // SAFETY: BCRYPT_SHA256_ALG_HANDLE is the Windows 10 SHA-256 pseudo-handle.
        // Both slices outlive the call. Failure leaves an unusable comparison key.
        let ok = !bytes.is_empty() && bytes.len() <= u32::MAX as usize && unsafe {
            BCryptHash(0x41usize as Handle, ptr::null(), 0, bytes.as_ptr(), bytes.len() as u32,
                       digest.as_mut_ptr(), digest.len() as u32)
        } >= 0;
        let profile = if ok { digest.iter().map(|b| format!("{b:02x}")).collect() } else { String::new() };
        Self { profile, mask, confirm, portable }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandoffTicket {
    parent: u32,
    owner: usize,
    nonce: u128,
    intent: HandoffIntent,
}

/// Keep the receipt live until the receiver has acquired the instance mutex.
pub struct HandoffReceipt {
    _marker: (gui::Window, gui::WindowClass),
    completion: OwnedHandle,
}

impl HandoffReceipt {
    /// Check only after acquiring the old instance's mutex. A failed transfer
    /// cannot authorize work if its old window closes at a later time.
    pub fn committed(&self) -> bool {
        // SAFETY: this is a live SYNCHRONIZE-only handle to the private event.
        unsafe { WaitForSingleObject(self.completion.0, 0) == WAIT_OBJECT_0 }
    }
}

/// Accept one canonical representation. The contents are untrusted until the
/// process that launched this PID publishes a matching, live approval.
pub fn parse_handoff_intent(argument: &str) -> Option<HandoffTicket> {
    let mut parts = argument.strip_prefix(HANDOFF_PREFIX)?.split('.');
    let parent = u32::from_str_radix(parts.next()?, 16).ok()?;
    let owner = usize::from_str_radix(parts.next()?, 16).ok()?;
    let nonce = u128::from_str_radix(parts.next()?, 16).ok()?;
    let mask = u32::from_str_radix(parts.next()?, 16).ok()?;
    let flags = u8::from_str_radix(parts.next()?, 16).ok()?;
    let profile = parts.next()?;
    if parent == 0 || owner == 0 || nonce == 0 || flags > 3 || parts.next().is_some()
        || profile.len() != 64 || !profile.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        return None;
    }
    let intent = HandoffIntent { profile: profile.to_owned(), mask, confirm: flags & 1 != 0, portable: flags & 2 != 0 };
    let ticket = HandoffTicket { parent, owner, nonce, intent };
    (ticket.argument() == argument).then_some(ticket)
}

fn window_pid(window: HwndRaw) -> u32 {
    let mut pid = 0;
    // SAFETY: the HWND is opaque. Invalid or destroyed windows fail closed.
    unsafe { GetWindowThreadProcessId(window, &mut pid) };
    pid
}

fn image_name(process: Handle) -> io::Result<Vec<u16>> {
    let mut path = vec![0u16; 32_768];
    let mut len = path.len() as u32;
    // SAFETY: process is a live query handle, and len is the capacity in WCHARs.
    if unsafe { QueryFullProcessImageNameW(process, 0, path.as_mut_ptr(), &mut len) } == 0 {
        return Err(io::Error::last_os_error());
    }
    path.truncate(len as usize);
    Ok(path)
}

fn same_user(first: Handle, second: Handle) -> bool {
    fn query(process: Handle, buffer: &mut [usize; 32]) -> bool {
        let mut raw = ptr::null_mut();
        // SAFETY: TOKEN_QUERY, a live process handle and a writable token output.
        if unsafe { OpenProcessToken(process, 8, &mut raw) } == 0 { return false; }
        let Some(token) = OwnedHandle::new(raw) else { return false; };
        let mut used = 0;
        // SAFETY: TokenUser writes TOKEN_USER and its SID to this aligned buffer.
        unsafe {
            GetTokenInformation(token.0, 1, buffer.as_mut_ptr().cast(), size_of_val(buffer) as u32, &mut used) != 0
        }
    }
    let (mut a, mut b) = ([0usize; 32], [0usize; 32]);
    // SAFETY: TOKEN_USER starts with a pointer to a SID within the same buffer.
    // Both successfully populated buffers remain in place through EqualSid.
    query(first, &mut a) && query(second, &mut b)
        && unsafe { EqualSid(a[0] as *const c_void, b[0] as *const c_void) != 0 }
}

extern "system" fn marker_proc(hwnd: Hwnd, msg: u32, w: usize, l: isize) -> isize {
    if msg == gui::WM_CLOSE { return 0; }
    // SAFETY: forward the original window procedure invocation unchanged.
    unsafe { gui::def_window_proc(hwnd, msg, w, l) }
}

// Class names, unlike window titles, cannot be edited by another process.
// The window is never shown. Drop it before unregistering the private class.
fn marker(name: &str) -> io::Result<(gui::Window, gui::WindowClass)> {
    let class = gui::WindowClass::register(gui::module_handle().map_err(io_win32)?, name,
                                         marker_proc, Default::default()).map_err(io_win32)?;
    let window = gui::create_hidden_window(&class, "").map_err(io_win32)?;
    Ok((window, class))
}

fn find_marker(name: &[u16], pid: u32) -> io::Result<bool> {
    // SAFETY: callers pass a NUL-terminated class name, never a title or a
    // message. No data or commands are sent to a window supplied via argv.
    let hwnd = unsafe { FindWindowW(name.as_ptr(), ptr::null()) };
    if hwnd.is_null() { return Ok(false); }
    if window_pid(hwnd) != pid { return Err(io::Error::other("Unexpected handoff window owner")); }
    Ok(true)
}

impl HandoffTicket {
    fn issue(owner: Hwnd, intent: &HandoffIntent) -> io::Result<Self> {
        let parent = std::process::id();
        if window_pid(owner.as_raw()) != parent || intent.profile.is_empty() {
            return Err(io::Error::other("Invalid handoff origin or profile"));
        }
        let mut bytes = [0u8; 16];
        // SAFETY: BCRYPT_USE_SYSTEM_PREFERRED_RNG with a writable 128-bit buffer.
        if unsafe { BCryptGenRandom(ptr::null_mut(), bytes.as_mut_ptr(), bytes.len() as u32, 2) } < 0
            || bytes == [0; 16]
        {
            return Err(io::Error::other("Cannot create a unique handoff request"));
        }
        Ok(Self { parent, owner: owner.as_raw() as usize, nonce: u128::from_le_bytes(bytes), intent: intent.clone() })
    }

    fn argument(&self) -> String {
        let flags = u8::from(self.intent.confirm) | (u8::from(self.intent.portable) << 1);
        format!("{HANDOFF_PREFIX}{:x}.{:x}.{:032x}.{:x}.{flags}.{}",
                self.parent, self.owner, self.nonce, self.intent.mask, self.intent.profile)
    }

    fn class(&self, pid: u32, role: &str) -> String {
        format!("{HANDOFF_CLASS}.{role}.{pid:x}.{}", self.argument())
    }

    fn event_name(&self) -> Vec<u16> {
        wide_with_nul(&format!(r"Local\{HANDOFF_CLASS}.{:032x}.complete", self.nonce))
    }

    fn create_completion(&self) -> io::Result<OwnedHandle> {
        // Reserve the unpredictable name before sharing the ticket. Keep the
        // only writable handle. Later opens (including the owner) may wait only.
        let name = self.event_name();
        // SAFETY: default noninheritable, manual-reset, initially unsignalled.
        let raw = unsafe { CreateEventW(ptr::null(), 1, 0, name.as_ptr()) };
        let error = io::Error::last_os_error();
        let Some(event) = OwnedHandle::new(raw) else { return Err(error); };
        if error.raw_os_error() == Some(183) { return Err(error); } // ERROR_ALREADY_EXISTS
        let sddl = wide_with_nul("D:P(A;;0x00100000;;;BA)(A;;0x00100000;;;OW)");
        let mut descriptor = ptr::null_mut();
        // SAFETY: sddl is terminated and descriptor is a writable output.
        if unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(), SDDL_REVISION_1, &mut descriptor, ptr::null_mut(),
        ) } == 0 { return Err(io::Error::last_os_error()); }
        let descriptor = SecurityDescriptor(descriptor);
        // SAFETY: DACL_SECURITY_INFORMATION only, on our new event.
        if unsafe { SetKernelObjectSecurity(event.0, 4, descriptor.0) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(event)
    }

    /// Called only after preparing the new UI, before waiting for the old
    /// instance mutex. Never authorize a different account to clean silently.
    pub fn claim(&self) -> io::Result<(Option<HandoffIntent>, HandoffReceipt)> {
        if !crate::win::try_is_elevated().map_err(io_win32)? {
            return Err(io::Error::other("Handoff requires an elevated token"));
        }
        self.claim_live()
    }

    fn claim_live(&self) -> io::Result<(Option<HandoffIntent>, HandoffReceipt)> {
        check_handoff_quit()?;
        if self.parent == std::process::id() || window_pid(self.owner as HwndRaw) != self.parent {
            return Err(io::Error::other("No valid elevated handoff origin"));
        }
        // SAFETY: PROCESS_QUERY_LIMITED_INFORMATION does not grant write access.
        let source = OwnedHandle::new(unsafe { OpenProcess(0x1000, 0, self.parent) });
        let same_account = if let Some(source) = source {
            // SAFETY: borrowed pseudo-handle for this process.
            let current = unsafe { GetCurrentProcess() };
            if image_name(source.0)? != image_name(current)? {
                return Err(io::Error::other("Unexpected handoff executable"));
            }
            same_user(current, source.0)
        } else if io::Error::last_os_error().raw_os_error() == Some(ERROR_ACCESS_DENIED) {
            false
        } else {
            return Err(io::Error::other("Cannot identify the handoff source"));
        };
        let pid = std::process::id();
        let _ready = marker(&self.class(pid, "ready"))?;
        let approval = wide_with_nul(&self.class(pid, "approved"));
        let commit = wide_with_nul(&self.class(pid, "commit"));
        let mut receipt = None;
        let mut end = Instant::now() + Duration::from_millis(INSTANCE_WAIT_MS.into());
        while window_pid(self.owner as HwndRaw) == self.parent && Instant::now() < end {
            check_handoff_quit()?;
            if receipt.is_none() && find_marker(&approval, self.parent)? {
                // SAFETY: SYNCHRONIZE only, no inheritance or creation.
                let completion = OwnedHandle::new(unsafe { OpenEventW(0x0010_0000, 0, self.event_name().as_ptr()) })
                    .ok_or_else(io::Error::last_os_error)?;
                let ack = HandoffReceipt { _marker: marker(&self.class(pid, "received"))?, completion };
                if ack.committed() { return Err(io::Error::other("Stale handoff completion")); }
                receipt = Some(ack);
                end = Instant::now() + COMMIT_WAIT;
            }
            if receipt.is_some() && find_marker(&commit, self.parent)? {
                check_handoff_quit()?;
                if let Some(receipt) = receipt {
                    return Ok((same_account.then(|| self.intent.clone()), receipt));
                }
            }
            thread::sleep(ACTIVATION_RETRY);
        }
        Err(io::Error::other("No active handoff approval"))
    }

    fn await_ready(&self, process: Handle, completion: &OwnedHandle, end: Instant) -> io::Result<()> {
        // SAFETY: the process handle came from this ShellExecuteExW invocation.
        let pid = unsafe { GetProcessId(process) };
        if pid == 0 { return Err(io::Error::last_os_error()); }
        if pid == self.parent { return Err(io::Error::other("Handoff cannot target the sender")); }
        let ready = wide_with_nul(&self.class(pid, "ready"));
        let received = wide_with_nul(&self.class(pid, "received"));
        let mut approval = None;
        while window_pid(self.owner as HwndRaw) == self.parent && Instant::now() < end {
            check_handoff_quit()?;
            // SAFETY: check the actual child's handle, not a PID from argv.
            if unsafe { WaitForSingleObject(process, 0) } != WAIT_TIMEOUT {
                return Err(io::Error::other("The elevated window exited before handoff"));
            }
            if approval.is_some() {
                if find_marker(&received, pid)? && find_marker(&ready, pid)? {
                    check_handoff_quit()?;
                    if Instant::now() >= end || window_pid(self.owner as HwndRaw) != self.parent { break; }
                    let _commit = marker(&self.class(pid, "commit"))?;
                    let finish = Instant::now() + COMMIT_WAIT;
                    while Instant::now() < finish && find_marker(&received, pid)? {
                        check_handoff_quit()?;
                        if !find_marker(&ready, pid)? && find_marker(&received, pid)?
                            && window_pid(self.owner as HwndRaw) == self.parent
                            // SAFETY: the live ShellExecuteExW process handle is still owned.
                            && unsafe { WaitForSingleObject(process, 0) } == WAIT_TIMEOUT
                            && Instant::now() < finish
                        {
                            // SAFETY: only this original handle can signal the event.
                            if unsafe { SetEvent(completion.0) } == 0 { return Err(io::Error::last_os_error()); }
                            return Ok(());
                        }
                        pump_handoff(process)?;
                    }
                    break;
                }
            } else if find_marker(&ready, pid)? {
                approval = Some(marker(&self.class(pid, "approved"))?);
            }
            pump_handoff(process)?;
        }
        Err(io::Error::other("The elevated window did not finish handoff"))
    }
}

fn check_handoff_quit() -> io::Result<()> {
    let mut msg = gui::Msg::default();
    // SAFETY: filter WM_QUIT only, leaving it queued for the normal message loop.
    if unsafe { PeekMessageW(&mut msg, ptr::null_mut(), gui::WM_QUIT, gui::WM_QUIT, 0) } != 0 {
        return Err(io::Error::other("Window closed during handoff"));
    }
    Ok(())
}

// The caller released the host borrow before invoking ShellExecuteExW. Keep
// the original window responsive while the successor prepares its own UI.
fn pump_handoff(process: Handle) -> io::Result<()> {
    // SAFETY: one live process handle, QS_ALLINPUT and MWMO_INPUTAVAILABLE.
    if unsafe { MsgWaitForMultipleObjectsEx(1, &process, 20, 0x04ff, 4) } == WAIT_FAILED {
        return Err(io::Error::last_os_error());
    }
    let mut msg = gui::Msg::default();
    for _ in 0..32 {
        // SAFETY: PM_REMOVE, no message filter, a valid MSG destination.
        if unsafe { PeekMessageW(&mut msg, ptr::null_mut(), 0, 0, 1) } == 0 { break; }
        if msg.message == gui::WM_QUIT {
            gui::post_quit_message(msg.w_param as i32);
            return Err(io::Error::other("Window closed during handoff"));
        }
        // SAFETY: dispatch the unmodified message just obtained from this UI thread.
        unsafe { TranslateMessage(&msg); DispatchMessageW(&msg); }
    }
    Ok(())
}

/// Relaunch the current executable with the Windows consent prompt. Invoke
/// only for a user-selected elevation action, never directly from IPC.
pub fn request_elevated_handoff(
    owner: Hwnd,
    previous_args: impl IntoIterator<Item = OsString>,
    intent: &HandoffIntent,
) -> io::Result<ElevationOutcome> {
    let exe = nul_terminated(std::env::current_exe()?.as_os_str())?;
    let ticket = HandoffTicket::issue(owner, intent)?;
    let completion = ticket.create_completion()?;
    let parameters = handoff_parameters(previous_args.into_iter().chain([OsString::from(ticket.argument())]))?;
    let verb = wide_with_nul("runas");
    // SAFETY: zero is valid for all fields; the remaining optional pointers
    // and handles stay null. All strings outlive the synchronous Shell call.
    let mut info: ShellExecuteInfo = unsafe { zeroed() };
    info.size = size_of::<ShellExecuteInfo>() as u32;
    info.mask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI;
    info.owner = owner.as_raw();
    info.verb = verb.as_ptr();
    info.file = exe.as_ptr();
    info.parameters = parameters.as_ptr();
    info.show = SW_SHOWNORMAL;
    // SAFETY: info is fully initialized, and its pointed-to inputs are valid.
    if unsafe { ShellExecuteExW(&mut info) } == 0 {
        let error = io::Error::last_os_error();
        return if error.raw_os_error() == Some(ERROR_CANCELLED) {
            Ok(ElevationOutcome::Cancelled)
        } else {
            Err(error)
        };
    }
    let process = OwnedHandle::new(info.process)
        .ok_or_else(|| io::Error::other("ShellExecuteExW succeeded without a process handle"))?;
    ticket.await_ready(process.0, &completion, Instant::now() + Duration::from_millis(INSTANCE_WAIT_MS.into()))?;
    Ok(ElevationOutcome::Started)
}

fn nul_terminated(value: &OsStr) -> io::Result<Vec<u16>> {
    let mut wide: Vec<u16> = value.encode_wide().collect();
    if wide.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Embedded NUL in Windows command",
        ));
    }
    wide.push(0);
    Ok(wide)
}

/// Quote one argv element using the Windows CRT rules. Always quote, doubling
/// runs of backslashes before an embedded quote or the closing delimiter.
fn append_quoted_argument(command: &mut Vec<u16>, value: &OsStr) -> io::Result<()> {
    const QUOTE: u16 = b'"' as u16;
    const BACKSLASH: u16 = b'\\' as u16;
    command.push(QUOTE);
    let mut backslashes = 0;
    for unit in value.encode_wide() {
        match unit {
            0 => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Embedded NUL in Windows argument",
                ));
            }
            BACKSLASH => backslashes += 1,
            _ => {
                let count = if unit == QUOTE {
                    2 * backslashes + 1
                } else {
                    backslashes
                };
                command.extend(std::iter::repeat_n(BACKSLASH, count));
                command.push(unit);
                backslashes = 0;
            }
        }
    }
    command.extend(std::iter::repeat_n(BACKSLASH, 2 * backslashes));
    command.push(QUOTE);
    Ok(())
}

fn handoff_parameters(previous_args: impl IntoIterator<Item = OsString>) -> io::Result<Vec<u16>> {
    let mut arguments = Vec::new();
    let handoff_flag = OsStr::new(ELEVATED_HANDOFF_ARG);
    append_quoted_argument(&mut arguments, handoff_flag)?;
    for argument in previous_args {
        if argument != handoff_flag {
            arguments.push(b' ' as u16);
            append_quoted_argument(&mut arguments, &argument)?;
        }
    }
    arguments.push(0);
    Ok(arguments)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutostartState {
    Disabled,
    Enabled,
    OwnershipConflict,
}

struct RunKey(Hkey);

impl Drop for RunKey {
    fn drop(&mut self) {
        // SAFETY: this wrapper owns the key returned by RegOpen/RegCreateKeyExW.
        unsafe { RegCloseKey(self.0) };
    }
}

impl RunKey {
    fn open(access: u32, create: bool) -> io::Result<Option<Self>> {
        let key = wide_with_nul(RUN_KEY_PATH);
        let mut raw = ptr::null_mut();
        // SAFETY: key is NUL terminated, raw is a valid out pointer, and the
        // optional arguments are null. HKCU uses the current user's hive.
        let status = unsafe {
            if create {
                RegCreateKeyExW(
                    HKEY_CURRENT_USER,
                    key.as_ptr(),
                    0,
                    ptr::null_mut(),
                    0,
                    access,
                    ptr::null(),
                    &mut raw,
                    ptr::null_mut(),
                )
            } else {
                RegOpenKeyExW(HKEY_CURRENT_USER, key.as_ptr(), 0, access, &mut raw)
            }
        };
        match status {
            0 => Ok(Some(Self(raw))),
            ERROR_FILE_NOT_FOUND if !create => Ok(None),
            _ => Err(io::Error::from_raw_os_error(status)),
        }
    }

    fn state(&self, name: &[u16], expected: &[u16]) -> io::Result<AutostartState> {
        let mut data = [0u16; MAX_RUN_COMMAND_CHARS + 1];
        let mut bytes = size_of::<[u16; MAX_RUN_COMMAND_CHARS + 1]>() as u32;
        let mut value_type = 0;
        // SAFETY: name is NUL terminated, and data provides the advertised
        // number of bytes. RegQueryValueExW reads raw data without expansion.
        let status = unsafe {
            RegQueryValueExW(
                self.0,
                name.as_ptr(),
                ptr::null_mut(),
                &mut value_type,
                data.as_mut_ptr().cast(),
                &mut bytes,
            )
        };
        match status {
            0 => Ok(classify_run_value(value_type, bytes as usize, &data, expected)),
            ERROR_FILE_NOT_FOUND => Ok(AutostartState::Disabled),
            ERROR_MORE_DATA => Ok(AutostartState::OwnershipConflict),
            _ => Err(io::Error::from_raw_os_error(status)),
        }
    }
}

fn autostart_command(exe: &OsStr, portable: bool) -> io::Result<Vec<u16>> {
    let mut command = Vec::new();
    append_quoted_argument(&mut command, exe)?;
    command.push(b' ' as u16);
    command.extend(AUTOSTART_ARG.encode_utf16());
    if portable {
        command.extend(" --portable".encode_utf16());
    }
    command.push(0);
    Ok(command)
}

fn classify_run_value(
    value_type: u32,
    bytes: usize,
    data: &[u16],
    expected: &[u16],
) -> AutostartState {
    if value_type == REG_SZ
        && bytes == size_of_val(expected)
        && data.get(..expected.len()) == Some(expected)
    {
        AutostartState::Enabled
    } else {
        AutostartState::OwnershipConflict
    }
}

/// Inspect the preview's value in HKCU Run without opening it for writing.
pub fn read_autostart(portable: bool) -> io::Result<AutostartState> {
    let name = wide_with_nul(AUTOSTART_VALUE_NAME);
    let expected = autostart_command(std::env::current_exe()?.as_os_str(), portable)?;
    match RunKey::open(KEY_QUERY_VALUE, false)? {
        Some(key) => key.state(&name, &expected),
        None => Ok(AutostartState::Disabled),
    }
}

/// Write the separate preview entry only after a user changes the setting.
/// A pre-existing different command under the value name is left intact.
pub fn set_autostart_from_user_action(enabled: bool, portable: bool) -> io::Result<()> {
    let name = wide_with_nul(AUTOSTART_VALUE_NAME);
    let command = autostart_command(std::env::current_exe()?.as_os_str(), portable)?;
    if enabled && command.len() > MAX_RUN_COMMAND_CHARS + 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Mem Reduct command exceeds the HKCU Run length limit",
        ));
    }
    let Some(key) = RunKey::open(KEY_QUERY_VALUE | KEY_SET_VALUE, enabled)? else {
        return Ok(());
    };
    let state = key.state(&name, &command)?;
    let status = match (enabled, state) {
        (_, AutostartState::OwnershipConflict) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "The Mem Reduct Run value contains a different command",
            ));
        }
        (true, AutostartState::Disabled) => {
            // SAFETY: name and command are NUL terminated; the byte count is
            // bounded above and includes the REG_SZ terminator.
            unsafe {
                RegSetValueExW(
                    key.0,
                    name.as_ptr(),
                    0,
                    REG_SZ,
                    command.as_ptr().cast(),
                    size_of_val(command.as_slice()) as u32,
                )
            }
        }
        (false, AutostartState::Enabled) => {
            // SAFETY: the live key allows deletion of this NUL-terminated name.
            let status = unsafe { RegDeleteValueW(key.0, name.as_ptr()) };
            if status == ERROR_FILE_NOT_FOUND {
                0
            } else {
                status
            }
        }
        _ => return Ok(()),
    };
    if status == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(status))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quoted(argument: &str) -> String {
        let mut command = Vec::new();
        append_quoted_argument(&mut command, OsStr::new(argument)).unwrap();
        String::from_utf16(&command).unwrap()
    }

    #[test]
    fn windows_argument_quoting_preserves_empty_unicode_quotes_and_backslashes() {
        assert_eq!(quoted(""), "\"\"");
        assert_eq!(quoted(r"C:\Папка с пробелами\"), r#""C:\Папка с пробелами\\""#);
        assert_eq!(quoted(r#"a\"b"#), r#""a\\\"b""#);
        assert_eq!(quoted(r"C:\preview\settings.ini"), r#""C:\preview\settings.ini""#);
        let mut command = Vec::new();
        assert!(append_quoted_argument(&mut command, OsStr::new("a\0b")).is_err());
    }

    #[test]
    fn elevation_arguments_keep_one_handoff_marker() {
        let parameters = handoff_parameters([
            OsString::from(ELEVATED_HANDOFF_ARG),
            OsString::from("--profile"),
            OsString::from(r"C:\Папка с пробелами\"),
            OsString::from(ELEVATED_HANDOFF_ARG),
        ]).unwrap();
        assert_eq!(parameters.last(), Some(&0));
        assert_eq!(
            String::from_utf16(&parameters[..parameters.len() - 1]).unwrap(),
            r#""--elevated-handoff" "--profile" "C:\Папка с пробелами\\""#,
        );
    }

    fn test_ticket() -> HandoffTicket {
        HandoffTicket {
            parent: u32::MAX, owner: usize::MAX, nonce: u128::MAX,
            intent: HandoffIntent::new(Path::new(r"C:\Folder with spaces\профиль.ini"), u32::MAX, true, true),
        }
    }

    #[test]
    fn handoff_binds_the_exact_profile_mask_and_flags_without_a_cleartext_path() {
        assert_eq!(HandoffIntent::new(Path::new("abc"), 0, false, false).profile,
                   "13e228567e8249fce53337f25d7970de3bd68ab2653424c7b8f9fd05e33caedf");
        let mut ticket = test_ticket();
        for mask in [0, 0x18, 0x118, u32::MAX] {
            for flags in 0..4 {
                ticket.intent.mask = mask;
                ticket.intent.portable = flags & 2 != 0;
                ticket.intent.confirm = flags & 1 != 0;
                let argument = ticket.argument();
                assert!(!argument.contains("Folder") && !argument.contains("профиль"));
                assert_eq!(parse_handoff_intent(&argument), Some(ticket.clone()));
                for role in ["ready", "approved", "received", "commit"] {
                    let name = ticket.class(u32::MAX, role);
                    assert!(name.starts_with("MemReduct.Preview.Test."));
                    assert!(name.encode_utf16().count() < 256);
                }
            }
        }
        let name = ticket.class(5, "ready");
        assert_ne!(name, ticket.class(6, "ready"));
        assert_ne!(name, ticket.class(5, "approved"));
        ticket.nonce -= 1;
        assert_ne!(name, ticket.class(5, "ready"));
    }

    #[test]
    fn handoff_rejects_malformed_or_extended_arguments() {
        let ticket = test_ticket();
        let arg = ticket.argument();
        for bad in [
            ELEVATED_HANDOFF_ARG.to_owned(), HANDOFF_PREFIX.to_owned(), arg[1..].to_owned(),
            arg[..arg.len() - 1].to_owned(), format!("{arg}.0"), format!("{arg} "),
            arg.replace(".3.", ".4."), arg.replace(".3.", ".03."),
            arg.replace(&ticket.intent.profile, &"G".repeat(64)),
            arg.replace(&ticket.intent.profile, &"Ω".repeat(32)),
            arg.replace(&"f".repeat(32), &"0".repeat(32)),
            arg.replace("=ffffffff.", "=0."), arg.replace(&format!(".{:x}.", usize::MAX), ".0."),
        ] {
            assert!(parse_handoff_intent(&bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn handoff_checks_live_window_ownership_deadline_and_private_class_collisions() {
        let pid = std::process::id();
        let name = format!("{HANDOFF_CLASS}.owner.{pid}");
        let owner = marker(&name).unwrap();
        assert!(marker(&name).is_err());
        let name = wide_with_nul(&name);
        assert!(find_marker(&name, pid).unwrap());
        assert!(find_marker(&name, pid.wrapping_add(1)).is_err());
        let intent = test_ticket().intent;
        let ticket = HandoffTicket::issue(owner.0.hwnd(), &intent).unwrap();
        assert!(ticket.claim().is_err(), "a process cannot approve its own argv");
        assert!(ticket.claim_live().is_err());
        assert_ne!(ticket, HandoffTicket::issue(owner.0.hwnd(), &intent).unwrap());
        assert!(HandoffTicket::issue(Hwnd::null(), &intent).is_err());
        // SAFETY: query and wait on the unit-test process only.
        let process = OwnedHandle::new(unsafe { OpenProcess(0x0010_1000, 0, pid) }).unwrap();
        assert!(same_user(process.0, process.0));
        assert!(!image_name(process.0).unwrap().is_empty());
        let completion = ticket.create_completion().unwrap();
        assert!(ticket.create_completion().is_err());
        // SAFETY: demonstrate that even the owner cannot reopen EVENT_MODIFY_STATE.
        let writable = OwnedHandle::new(unsafe { OpenEventW(2, 0, ticket.event_name().as_ptr()) });
        assert!(writable.is_none());
        assert!(ticket.await_ready(process.0, &completion, Instant::now() + Duration::from_secs(2)).is_err());
        drop(owner);
        assert!(!find_marker(&name, pid).unwrap());
        assert!(ticket.claim_live().is_err());
    }

    #[test]
    fn handoff_preserves_quit_and_rejects_pending_work() {
        thread::spawn(|| {
            check_handoff_quit().unwrap();
            gui::post_quit_message(42);
            assert!(check_handoff_quit().is_err());
            assert!(check_handoff_quit().is_err(), "WM_QUIT must still be queued");
        }).join().unwrap();
    }

    #[test]
    fn handoff_requires_an_acknowledged_commit_from_the_actual_test_process() {
        use std::os::windows::io::AsRawHandle;
        const CHILD: &str = "MEMREDUCT_TEST_HANDOFF_FIXTURE";
        const TEST: &str = "g2_desktop::tests::handoff_requires_an_acknowledged_commit_from_the_actual_test_process";
        if !crate::win::try_is_ordinary_token().unwrap_or(false) { return; }
        let lock_name = |t: &HandoffTicket| format!(r"Local\{HANDOFF_CLASS}.{:032x}", t.nonce);
        if let Ok(fixture) = std::env::var(CHILD) {
            let (case, argument) = fixture.split_once('|').unwrap();
            let ticket = parse_handoff_intent(argument).unwrap();
            assert!(ticket.claim().is_err(), "ordinary production caller cannot claim");
            let pid = std::process::id();
            if case == "exit" { return; }
            if matches!(case, "no-receipt" | "late") {
                let ready = marker(&ticket.class(pid, "ready")).unwrap();
                let approved = wide_with_nul(&ticket.class(pid, "approved"));
                let end = Instant::now() + Duration::from_secs(5);
                while !find_marker(&approved, ticket.parent).unwrap() {
                    assert!(Instant::now() < end);
                    thread::sleep(Duration::from_millis(5));
                }
                if case == "late" {
                    // Simulate a process that observed the proposed commit but
                    // failed to finish before the sender timed out and exited.
                    // SAFETY: read-only access to the private test event.
                    let completion = OwnedHandle::new(unsafe {
                        OpenEventW(0x0010_0000, 0, ticket.event_name().as_ptr())
                    }).unwrap();
                    let receipt = HandoffReceipt { _marker: marker(&ticket.class(pid, "received")).unwrap(), completion };
                    let proposal = wide_with_nul(&ticket.class(pid, "commit"));
                    while !find_marker(&proposal, ticket.parent).unwrap() {
                        assert!(Instant::now() < end);
                        thread::sleep(Duration::from_millis(5));
                    }
                    let guard = SingleInstanceGuard::acquire_named(&lock_name(&ticket), 5_000).unwrap();
                    assert!(guard.is_some() && !receipt.committed());
                    return;
                }
                drop(ready);
                thread::sleep(Duration::from_millis(100));
                return;
            }
            assert_eq!(case, "ok");
            let (intent, receipt) = ticket.claim_live().unwrap();
            assert_eq!(intent.as_ref(), Some(&ticket.intent));
            let guard = SingleInstanceGuard::acquire_named(&lock_name(&ticket), 5_000).unwrap();
            assert!(guard.is_some() && receipt.committed());
            return;
        }
        let pid = std::process::id();
        let owner = marker(&format!("{HANDOFF_CLASS}.exchange.{pid}")).unwrap();
        for case in ["ok", "exit", "no-receipt", "late"] {
            let ticket = HandoffTicket::issue(owner.0.hwnd(), &test_ticket().intent).unwrap();
            let completion = ticket.create_completion().unwrap();
            let guard = SingleInstanceGuard::acquire_named(&lock_name(&ticket), 0).unwrap().unwrap();
            // The very same libtest binary and test are the only possible peer.
            let child = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST]).env(CHILD, format!("{case}|{}", ticket.argument()))
                .stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).spawn().unwrap();
            let child_pid = child.id();
            assert!(ticket.await_ready(child.as_raw_handle(), &completion, Instant::now()).is_err());
            let outcome = ticket.await_ready(child.as_raw_handle(), &completion, Instant::now() + Duration::from_secs(8));
            drop(guard);
            let output = child.wait_with_output().unwrap();
            assert!(output.status.success(), "{case}: {}", String::from_utf8_lossy(&output.stderr));
            assert_eq!(outcome.is_ok(), case == "ok", "{case}: {outcome:?}");
            for role in ["approved", "commit"] {
                assert!(!find_marker(&wide_with_nul(&ticket.class(child_pid, role)), pid).unwrap());
            }
        }
    }

    #[test]
    fn autostart_only_recognizes_the_exact_preview_command_as_owned() {
        let expected = autostart_command(OsStr::new(r"C:\Папка с пробелами\memreduct-rs-gui.exe"), false).unwrap();
        assert_eq!(
            String::from_utf16(&expected[..expected.len() - 1]).unwrap(),
            r#""C:\Папка с пробелами\memreduct-rs-gui.exe" --start-minimized"#,
        );
        let bytes = size_of_val(expected.as_slice());
        assert_eq!(classify_run_value(REG_SZ, bytes, &expected, &expected), AutostartState::Enabled);
        assert_eq!(classify_run_value(REG_SZ, bytes - 1, &expected, &expected), AutostartState::OwnershipConflict);
        assert_eq!(classify_run_value(2, bytes, &expected, &expected), AutostartState::OwnershipConflict);
        let different = autostart_command(OsStr::new(r"C:\Another\memreduct-rs-gui.exe"), false).unwrap();
        assert_eq!(classify_run_value(REG_SZ, size_of_val(different.as_slice()), &different, &expected), AutostartState::OwnershipConflict);
    }

    #[test]
    fn instance_guard_waits_and_transfers_without_recursive_ownership() {
        let name = format!(r"Local\MemReduct.RsGui.Preview.Test.{}", std::process::id());
        let first = SingleInstanceGuard::acquire_named(&name, 0).unwrap().unwrap();
        assert!(SingleInstanceGuard::acquire_named(&name, 0).unwrap().is_none());
        let (tested_busy, busy_result) = std::sync::mpsc::channel();
        thread::scope(|scope| {
            let successor = scope.spawn(|| {
                assert!(SingleInstanceGuard::acquire_named(&name, 20).unwrap().is_none());
                tested_busy.send(()).unwrap();
                let guard = SingleInstanceGuard::acquire_named(&name, 5_000).unwrap();
                assert!(guard.is_some());
            });
            busy_result.recv_timeout(Duration::from_secs(5)).unwrap();
            drop(first);
            successor.join().unwrap();
        });
    }
}
