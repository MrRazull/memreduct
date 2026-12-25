//! Windows desktop integration for the G2 preview host.

#![cfg(windows)]

use std::cell::Cell;
use std::ffi::{OsStr, OsString, c_void};
use std::io;
use std::mem::{size_of, size_of_val, zeroed};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;
use std::process::Command;
use std::ptr;
use std::thread;
use std::time::{Duration, Instant};

use crate::g2_win_gui::{Hwnd, HwndRaw, WM_APP, post_message, register_window_message};
use crate::win::{Win32Error, wide_with_nul};

pub const ACTIVATE_MESSAGE: u32 = WM_APP + 3;
pub const ELEVATED_HANDOFF_ARG: &str = "--elevated-handoff";
pub const AUTOSTART_VALUE_NAME: &str = "MemReduct.RsGui.Preview";
const AUTOSTART_ARG: &str = "--start-minimized";
const TRAY_CALLBACK_MESSAGE: u32 = WM_APP + 1;
const INSTANCE_MUTEX_NAME: &str = r"Local\MemReduct.RsGui.Preview.Instance.v1";
const RUN_KEY_PATH: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const INSTANCE_WAIT_MS: u32 = 10_000;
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
    fn ReleaseMutex(handle: Handle) -> i32;
    fn CloseHandle(handle: Handle) -> i32;
    fn LocalFree(memory: *mut c_void) -> *mut c_void;
    fn GetSystemDirectoryW(path: *mut u16, len: u32) -> u32;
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
            "Invalid preview window or TaskbarCreated message",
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

/// Relaunch the current executable with the Windows consent prompt. Invoke
/// only for a user-selected elevation action, never directly from IPC.
pub fn request_elevated_handoff(
    owner: Hwnd,
    previous_args: impl IntoIterator<Item = OsString>,
) -> io::Result<ElevationOutcome> {
    let exe = nul_terminated(std::env::current_exe()?.as_os_str())?;
    let parameters = handoff_parameters(previous_args)?;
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
    let _process = OwnedHandle::new(info.process)
        .ok_or_else(|| io::Error::other("ShellExecuteExW succeeded without a process handle"))?;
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
            "Preview command exceeds the HKCU Run length limit",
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
                "The preview Run value contains a different command",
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
