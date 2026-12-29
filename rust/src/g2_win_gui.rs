//! G2 Win32 GUI FFI boundary: window class and hidden top-level window,
//! message loop, timers, notification-area icon, tray context menu, hotkeys,
//! DPI/system metrics and the GDI icon surface (DIB + memory DC + `DrawTextW`
//! → `CreateIconIndirect`) for the tray icon.
//!
//! This module is the only place outside [`crate::win`] that is allowed to
//! contain `unsafe`. It mirrors `reports/g2-ui-design.md` §1–2 and §5: the
//! G2.0 slice lives in one process and one UI thread with a hidden top-level
//! window (never `HWND_MESSAGE`, so broadcast messages such as
//! `TaskbarCreated` still arrive), one posted `WM_TIMER` and a `Shell_NotifyIconW`
//! tray icon. It deliberately contains no policy: no memory snapshots, no
//! timers scheduling, no icon cache, no texts and no cleanup decisions.
//!
//! The declarations are local `extern "system"` items on purpose: the pilot
//! stays dependency-free and keeps a small, auditable API surface. All
//! constants and layouts below were checked against the Windows SDK
//! (`shellapi.h`, `winuser.h`, `wingdi.h`); the 64-bit sizes and offsets are
//! compile-time asserted and unit-tested.
//!
//! Safety model:
//!
//! * every Windows call is wrapped in a safe function; raw life-cycle and
//!   partial-initialisation hazards stay inside this file;
//! * [`WindowClass`], [`Window`], [`Icon`], [`DibSection`], [`Font`],
//!   [`MemoryDc`], [`PopupMenu`] and the private bitmap of the icon renderer
//!   own their OS resources and release them in `Drop` on the thread that
//!   created them (`Window`, `WindowClass`, `MemoryDc` and `PopupMenu` are
//!   `!Send`);
//! * [`Hwnd`] is a `Copy` handle that may be sent to a worker so it can call
//!   [`post_message`] (the only cross-thread use intended by the design); a
//!   handle is not a guarantee that the window is still alive;
//! * nothing here shows a window or creates a tray icon by itself — only
//!   explicit calls do; unit tests never register a class, create a window,
//!   touch the tray or run the message loop. The renderer creates only
//!   per-call GDI objects and is exercised by pure colour/layout tests, not by
//!   creating a real icon.

#![cfg(windows)]

use std::ffi::c_void;
use std::fmt;
use std::marker::PhantomData;
use std::mem::{offset_of, size_of};
use std::ptr;
use std::sync::OnceLock;

use crate::g2_icon::{ColorRef, IconPaint};
use crate::win::{Win32Error, WindowsVersion, wide_with_nul, windows_version};

// ---------------------------------------------------------------------------
// Scalar aliases and handles
// ---------------------------------------------------------------------------

/// Raw `HWND`. The public API uses the [`Hwnd`] newtype; this alias exists for
/// `#[repr(C)]` declarations and FFI signatures only.
pub type HwndRaw = *mut c_void;
/// Win32 `HINSTANCE` / `HMODULE`.
pub type Hinstance = *mut c_void;
/// Win32 `HICON`.
pub type Hicon = *mut c_void;
/// Win32 `HCURSOR`.
pub type Hcursor = *mut c_void;
/// Win32 `HBRUSH`.
pub type Hbrush = *mut c_void;
/// Win32 `HBITMAP`.
pub type Hbitmap = *mut c_void;
/// Win32 `HFONT`.
pub type Hfont = *mut c_void;
/// Win32 `HDC`.
pub type Hdc = *mut c_void;
/// Win32 `HMENU`.
pub type Hmenu = *mut c_void;
/// Win32 `HGDIOBJ` (the generic GDI handle type used by `SelectObject`).
pub type HgdiObj = *mut c_void;
/// Win32 `WPARAM` (pointer-sized unsigned).
pub type Wparam = usize;
/// Win32 `LPARAM` (pointer-sized signed).
pub type Lparam = isize;
/// Win32 `LRESULT` (pointer-sized signed).
pub type Lresult = isize;

/// `ERROR_INVALID_PARAMETER` (Win32 error 87), used when a safe wrapper rejects
/// an argument before calling Windows.
const ERROR_INVALID_PARAMETER: u32 = 87;

#[inline]
fn invalid_parameter() -> Win32Error {
    Win32Error(ERROR_INVALID_PARAMETER)
}

#[inline]
fn last_error() -> Win32Error {
    // SAFETY: GetLastError has no preconditions; callers invoke this directly
    // after the failing Win32 call and before any other Win32 call.
    Win32Error(unsafe { GetLastError() })
}

/// A window handle.
///
/// A `Hwnd` is just an opaque value: copying it does not extend the lifetime
/// of the window. The value is `Send + Sync` so the worker can post
/// `WM_APP_JOB_DONE` with [`post_message`]; the owning [`Window`] remains
/// `!Send` and must be dropped on the UI thread.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Hwnd(HwndRaw);

impl Hwnd {
    /// Wraps a raw `HWND` value.
    #[inline]
    pub const fn from_raw(raw: HwndRaw) -> Self {
        Self(raw)
    }

    /// Returns the raw `HWND` value.
    #[inline]
    pub const fn as_raw(self) -> HwndRaw {
        self.0
    }

    /// True for a null handle (no window / thread message).
    #[inline]
    pub const fn is_null(self) -> bool {
        self.0.is_null()
    }

    /// The null handle.
    #[inline]
    pub const fn null() -> Self {
        Self(ptr::null_mut())
    }
}

// SAFETY: an HWND value does not point into Rust-owned memory. Windows permits
// PostMessageW/PostThreadMessageW and the other thread-safe handle APIs from
// any thread; the safe wrappers here only use PostMessageW with Hwnd. Window
// ownership and destruction stay on the UI thread (Window is !Send).
unsafe impl Send for Hwnd {}
unsafe impl Sync for Hwnd {}

/// A safe window procedure.
///
/// The FFI layer passes this function directly to `RegisterClassExW` (the
/// `extern "system"` ABI and the `#[repr(transparent)]` `Hwnd` argument match
/// `WNDPROC`). The function receives arbitrary handles from the OS, so it must
/// only use safe wrappers from this module — which is enough for the G2.0
/// host: `match` on the message, handle `WM_TIMER`/`WM_HOTKEY`/`WM_DESTROY`,
/// and return [`def_window_proc`] for everything else.
///
/// The function must not unwind: Rust aborts on an unwind out of an `extern`
/// function, and the release profile is `panic = "abort"` anyway. `WM_DESTROY`
/// should call [`post_quit_message`] to leave [`run_message_loop`].
pub type WndProc = extern "system" fn(Hwnd, u32, Wparam, Lparam) -> Lresult;

// ---------------------------------------------------------------------------
// Window class (WNDCLASSEXW / RegisterClassExW)
// ---------------------------------------------------------------------------

/// `WNDCLASSEXW` from the Windows SDK (80 bytes on 64-bit Windows).
#[repr(C)]
pub struct WndClassExW {
    pub cb_size: u32,             // UINT cbSize
    pub style: u32,               // UINT style
    pub wnd_proc: Option<WndProc>, // WNDPROC lpfnWndProc
    pub class_extra: i32,         // int cbClsExtra
    pub window_extra: i32,        // int cbWndExtra
    pub instance: Hinstance,      // HINSTANCE hInstance
    pub icon: Hicon,              // HICON hIcon
    pub cursor: Hcursor,          // HCURSOR hCursor
    pub background: Hbrush,       // HBRUSH hbrBackground
    pub menu_name: *const u16,    // LPCWSTR lpszMenuName
    pub class_name: *const u16,   // LPCWSTR lpszClassName
    pub small_icon: Hicon,        // HICON hIconSm
}

/// Optional fields of [`WndClassExW`]; everything else is set by
/// [`WindowClass::register`].
///
/// `Default` is a plain class with no cursor, icon or background: enough for
/// the hidden top-level window of the G2.0 slice. `style` maps to the class
/// style (`CS_*`), not to the window style.
#[derive(Debug, Clone, Copy, Default)]
pub struct WindowClassParams {
    /// Class style (`CS_*`); `0` is fine for a hidden window.
    pub style: u32,
    /// Large class icon (`hIcon`); borrowed, not owned by the class wrapper.
    pub icon: Option<Hicon>,
    /// Small class icon (`hIconSm`); borrowed.
    pub small_icon: Option<Hicon>,
    /// Class cursor (`hCursor`); borrowed.
    pub cursor: Option<Hcursor>,
    /// Class background brush (`hbrBackground`); borrowed.
    pub background: Option<Hbrush>,
}

/// IDI_MAIN in resources/resource.h. The returned icon belongs to the
/// executable module. With hIconSm unset, USER32 selects the matching small
/// image from the same resource for the caption of each desktop window.
#[cfg(feature = "gui")]
pub(crate) fn application_icon(instance: Hinstance) -> Option<Hicon> {
    // SAFETY: MAKEINTRESOURCEW(100) is an integer ID, not a string pointer.
    // LoadIconW returns a shared handle that callers must not destroy.
    let icon = unsafe { LoadIconW(instance, 100usize as *const u16) };
    (!icon.is_null()).then_some(icon)
}

/// A registered window class (one `RegisterClassExW` atom).
///
/// The class name is kept alive for the whole registration, and
/// `UnregisterClassW` is called on drop. The Windows class is unregistered
/// only if no windows of this class remain; dropping [`WindowClass`] while a
/// [`Window`] is still alive therefore leaves the class registered and the
/// drop order should be window first, class second.
pub struct WindowClass {
    instance: Hinstance,
    name: Vec<u16>,
    atom: u16,
    _not_send: PhantomData<*mut ()>,
}

impl WindowClass {
    /// Registers `class_name` with `RegisterClassExW`.
    ///
    /// The class is registered for `instance` (see [`module_handle`]) and uses
    /// `window_proc` for all messages. Empty class names are rejected before
    /// the Win32 call. On failure the Win32 error code is returned; in
    /// particular `ERROR_CLASS_ALREADY_EXISTS` means the same name is already
    /// registered in this process.
    pub fn register(
        instance: Hinstance,
        class_name: &str,
        window_proc: WndProc,
        params: WindowClassParams,
    ) -> Result<Self, Win32Error> {
        if class_name.is_empty() {
            return Err(invalid_parameter());
        }

        let name = wide_with_nul(class_name);
        let class = WndClassExW {
            cb_size: size_of::<WndClassExW>() as u32,
            style: params.style,
            wnd_proc: Some(window_proc),
            class_extra: 0,
            window_extra: 0,
            instance,
            icon: params.icon.unwrap_or(ptr::null_mut()),
            cursor: params.cursor.unwrap_or(ptr::null_mut()),
            background: params.background.unwrap_or(ptr::null_mut()),
            menu_name: ptr::null(),
            class_name: name.as_ptr(),
            small_icon: params.small_icon.unwrap_or(ptr::null_mut()),
        };

        // SAFETY: `class` is a correctly sized WNDCLASSEXW with cbSize set and
        // `class_name` pointing to a NUL-terminated UTF-16 string that stays
        // alive for the duration of the call (and afterwards in `name`).
        // `wnd_proc` is an ABI-compatible safe `extern "system"` function.
        let atom = unsafe { RegisterClassExW(&class) };
        if atom == 0 {
            return Err(last_error());
        }

        Ok(Self {
            instance,
            name,
            atom,
            _not_send: PhantomData,
        })
    }

    /// The class atom returned by `RegisterClassExW`.
    #[inline]
    pub const fn atom(&self) -> u16 {
        self.atom
    }

    /// The module instance this class belongs to.
    #[inline]
    pub const fn instance(&self) -> Hinstance {
        self.instance
    }
}

impl Drop for WindowClass {
    fn drop(&mut self) {
        // SAFETY: `name` is the NUL-terminated string that was registered and
        // is still alive here. If windows of the class are still open Windows
        // refuses to unregister it; a Drop implementation has nowhere to
        // report that error and it is safe to leave the class registered until
        // process exit.
        unsafe {
            UnregisterClassW(self.name.as_ptr(), self.instance);
        }
    }
}

// ---------------------------------------------------------------------------
// Window and message loop
// ---------------------------------------------------------------------------

/// `MSG` from the Windows SDK (48 bytes on 64-bit Windows).
///
/// The SDK header only declares `lPrivate` for `_MAC`, so the trailing four
/// bytes are implicit structure padding here; `size_of::<Msg>() == 48` is
/// asserted. `hwnd` is null for thread messages.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Msg {
    pub hwnd: Hwnd,       // HWND hwnd
    pub message: u32,     // UINT message
    pub w_param: Wparam,  // WPARAM wParam
    pub l_param: Lparam,  // LPARAM lParam
    pub time: u32,        // DWORD time
    pub pt: Point,        // POINT pt
}

impl Default for Msg {
    fn default() -> Self {
        Self {
            hwnd: Hwnd::null(),
            message: 0,
            w_param: 0,
            l_param: 0,
            time: 0,
            pt: Point::default(),
        }
    }
}

/// `POINT` from the Windows SDK (8 bytes).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Point {
    pub x: i32, // LONG x
    pub y: i32, // LONG y
}

/// `RECT` from the Windows SDK (16 bytes).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Rect {
    pub left: i32,   // LONG left
    pub top: i32,    // LONG top
    pub right: i32,  // LONG right
    pub bottom: i32, // LONG bottom
}

impl Rect {
    /// `RECT { left, top, right, bottom }`.
    #[must_use]
    pub const fn new(left: i32, top: i32, right: i32, bottom: i32) -> Self {
        Self { left, top, right, bottom }
    }
}

#[repr(C)]
struct MonitorInfo {
    size: u32,
    monitor: Rect,
    work_area: Rect,
    flags: u32,
}

#[repr(C)]
#[cfg(feature = "gui")]
struct MinMaxInfo {
    reserved: Point,
    max_size: Point,
    max_position: Point,
    min_track: Point,
    max_track: Point,
}

/// `INITCOMMONCONTROLSEX` for `InitCommonControlsEx`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct InitCommonControlsEx {
    pub dw_size: u32,
    pub dw_icc: u32,
}

/// `ICC_LISTVIEW_CLASSES`: init `SysListView32` from comctl32 v6.
pub const ICC_LISTVIEW_CLASSES: u32 = 0x0000_0001;
/// `ICC_TAB_CLASSES`: init `SysTabControl32` from comctl32 v6.
pub const ICC_TAB_CLASSES: u32 = 0x0000_0008;

/// `LVCOLUMNW` (commctrl.h). The pointer-bearing fields are only used for the
/// duration of a synchronous `SendMessageW`; no pointer is posted or retained.
#[repr(C)]
#[allow(dead_code)]
struct LvColumnW {
    mask: u32,
    fmt: i32,
    cx: i32,
    psz_text: *mut u16,
    cch_text_max: i32,
    i_sub_item: i32,
    i_image: i32,
    i_order: i32,
    cx_min: i32,
    cx_default: i32,
    cx_ideal: i32,
}

/// `LVITEMW` (commctrl.h). Full modern layout: offsets are checked by tests on
/// x64 and the fields after `l_param` are zeroed for the calls used here.
#[repr(C)]
#[allow(dead_code)]
struct LvItemW {
    mask: u32,
    i_item: i32,
    i_sub_item: i32,
    state: u32,
    state_mask: u32,
    psz_text: *mut u16,
    cch_text_max: i32,
    i_image: i32,
    l_param: Lparam,
    i_indent: i32,
    i_group_id: i32,
    c_columns: u32,
    pu_columns: *mut u32,
    pi_col_fmt: *mut i32,
    i_group: i32,
}

const WS_BORDER: u32 = 0x0080_0000;
const LVS_REPORT: u32 = 0x0001;
const LVS_SHOWSELALWAYS: u32 = 0x0008;
const LVS_NOSORTHEADER: u32 = 0x8000;
const LVS_EX_FULLROWSELECT: u32 = 0x0000_0020;
const LVS_EX_DOUBLEBUFFER: u32 = 0x0001_0000;
const LVM_FIRST: u32 = 0x1000;
const LVM_GETITEMCOUNT: u32 = LVM_FIRST + 4;
const LVM_SETCOLUMNWIDTH: u32 = LVM_FIRST + 30;
const LVM_INSERTITEMW: u32 = LVM_FIRST + 77;
const LVM_INSERTCOLUMNW: u32 = LVM_FIRST + 97;
const LVM_SETITEMTEXTW: u32 = LVM_FIRST + 116;
const LVM_GETITEMTEXTW: u32 = LVM_FIRST + 115;
const LVM_SETEXTENDEDLISTVIEWSTYLE: u32 = LVM_FIRST + 54;
const LVCF_FMT: u32 = 0x0001;
const LVCF_WIDTH: u32 = 0x0002;
const LVCF_TEXT: u32 = 0x0004;
const LVCF_SUBITEM: u32 = 0x0008;
const LVCFMT_LEFT: i32 = 0x0000;
const LVIF_TEXT: u32 = 0x0001;

/// `TCITEMW` (commctrl.h), used for synchronous `TCM_INSERTITEMW` only.
#[repr(C)]
#[allow(dead_code)]
struct TcItemW {
    mask: u32,
    state: u32,
    state_mask: u32,
    psz_text: *mut u16,
    cch_text: i32,
    i_image: i32,
    l_param: isize,
}

/// `NMHDR` (winuser.h), the prefix of every `WM_NOTIFY` payload. The pointer
/// is only read synchronously by [`notification_header`].
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct NmHdr {
    pub hwnd_from: Hwnd,
    pub id_from: usize,
    pub code: u32,
}

const WS_TABSTOP: u32 = 0x0001_0000;
const BS_PUSHBUTTON: u32 = 0x0000_0000;
const TCM_FIRST: u32 = 0x1300;
const TCM_INSERTITEMW: u32 = TCM_FIRST + 62;
const TCM_SETITEMW: u32 = TCM_FIRST + 61;
/// `TCM_GETITEMCOUNT` / `TabCtrl_GetItemCount`.
pub const TCM_GETITEMCOUNT: u32 = TCM_FIRST + 4;
/// `TCM_GETCURSEL` / `TabCtrl_GetCurSel`.
pub const TCM_GETCURSEL: u32 = TCM_FIRST + 11;
/// `TCM_SETCURSEL`.
pub const TCM_SETCURSEL: u32 = TCM_FIRST + 12;
const TCIF_TEXT: u32 = 0x0001;
/// `TCN_SELCHANGE` (`TCN_FIRST - 1`, represented as the 32-bit unsigned `code`).
pub const TCN_SELCHANGE: u32 = (-551i32) as u32;
/// Split-button arrow notification (commctrl.h: BCN_FIRST + 2).
#[cfg(feature = "gui")]
pub(crate) const BCN_DROPDOWN: u32 = (-1248i32) as u32;

/// Initializes the Common Controls v6 classes used by the visible preview:
/// the ListView and the settings Tab control. The manifest already declares
/// comctl32 v6; without this call `CreateWindowExW("SysListView32")` fails.
pub fn init_common_controls() -> Result<(), Win32Error> {
    let params = InitCommonControlsEx {
        dw_size: size_of::<InitCommonControlsEx>() as u32,
        dw_icc: ICC_LISTVIEW_CLASSES | ICC_TAB_CLASSES | 0x0020, // ICC_PROGRESS_CLASS
    };
    // SAFETY: `params` is a live INITCOMMONCONTROLSEX for this synchronous
    // call and contains plain integers only.
    let ok = unsafe { InitCommonControlsEx(&params) };
    if ok == 0 {
        Err(last_error())
    } else {
        Ok(())
    }
}

/// `WS_OVERLAPPED`: the plain top-level style used for the hidden window.
/// No `WS_VISIBLE`, so `CreateWindowExW` does not show it.
pub const WS_OVERLAPPED: u32 = 0x0000_0000;
/// `WS_OVERLAPPEDWINDOW`: caption, border, system menu, minimize/maximize.
pub const WS_OVERLAPPEDWINDOW: u32 = 0x00CF_0000;
/// `WS_CHILD` and `WS_VISIBLE` for the minimal status label.
pub const WS_CHILD: u32 = 0x4000_0000;
pub const WS_VISIBLE: u32 = 0x1000_0000;
/// `SW_SHOWNOACTIVATE`: show a window without stealing the foreground.
pub const SW_SHOWNOACTIVATE: i32 = 4;
/// `SW_HIDE`: hide a window and activate the next window in Z order.
pub const SW_HIDE: i32 = 0;
/// `SW_SHOW`: show at its current size (does not reset a maximized window).
pub const SW_SHOW: i32 = 5;
/// `SW_RESTORE`: restore a minimized/maximized window to its normal size.
pub const SW_RESTORE: i32 = 9;
/// `COLOR_WINDOW` stock system color used for the class background.
pub const COLOR_WINDOW: i32 = 5;
/// `CW_USEDEFAULT` as a signed `int`.
pub const CW_USEDEFAULT: i32 = 0x8000_0000u32 as i32;

/// A created window owned by this thread; `DestroyWindow` is called on drop.
///
/// The G2.0 slice creates it hidden with [`create_hidden_window`]; callers may
/// show it with [`show_window_no_activate`], [`show_window_activate`] and hide
/// it with [`hide_window`]. Its `HWND` stays valid until the value is dropped
/// or [`Window::destroy`] is called. `Window` is `!Send` on purpose:
/// `DestroyWindow` must run on the thread that created the window.
pub struct Window {
    hwnd: Hwnd,
    destroyed: bool,
    _not_send: PhantomData<*mut ()>,
}

/// Creates the hidden top-level window of the G2.0 slice.
///
/// Calls `CreateWindowExW` with no extended style, `WS_OVERLAPPED`, no parent
/// (a top-level window, not a message-only window) and `CW_USEDEFAULT`
/// geometry. Nothing is shown by this function: the style has no `WS_VISIBLE`.
/// A caller may show the window later through [`show_window_no_activate`] or
/// [`show_window_activate`]. `title` is the window title.
///
/// The class must stay registered; the returned [`Window`] does not borrow
/// [`WindowClass`], so drop the window before the class for a clean
/// `UnregisterClassW`.
pub fn create_hidden_window(class: &WindowClass, title: &str) -> Result<Window, Win32Error> {
    let title = wide_with_nul(title);

    // SAFETY: `class.name` and `title` are live NUL-terminated UTF-16
    // strings; the class is registered for `class.instance`; parent/menu/param
    // are null, so no pointer leaves this call. No WS_VISIBLE is passed.
    let raw = unsafe {
        CreateWindowExW(
            0,
            class.name.as_ptr(),
            title.as_ptr(),
            WS_OVERLAPPED,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            ptr::null_mut(),
            ptr::null_mut(),
            class.instance,
            ptr::null_mut(),
        )
    };
    if raw.is_null() {
        return Err(last_error());
    }

    Ok(Window {
        hwnd: Hwnd::from_raw(raw),
        destroyed: false,
        _not_send: PhantomData,
    })
}

/// Creates the top-level shell for the visible G2 window preview.
///
/// The class must be registered with a background brush
/// ([`system_window_brush`]) for `DefWindowProcW` to paint the client area.
/// The window is created without `WS_VISIBLE`; call
/// [`show_window_no_activate`] after creating its child controls. No layout or
/// settings pages are implied: this is only the first visible-window layer.
pub fn create_main_window(class: &WindowClass, title: &str) -> Result<Window, Win32Error> {
    let title = wide_with_nul(title);
    // SAFETY: class.name/title are live NUL-terminated UTF-16 strings; class
    // is registered for class.instance; no pointer escapes CreateWindowExW.
    let raw = unsafe {
        CreateWindowExW(
            0,
            class.name.as_ptr(),
            title.as_ptr(),
            WS_OVERLAPPEDWINDOW | 0x0200_0000, // WS_CLIPCHILDREN
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            ptr::null_mut(),
            ptr::null_mut(),
            class.instance,
            ptr::null_mut(),
        )
    };
    if raw.is_null() {
        return Err(last_error());
    }
    Ok(Window {
        hwnd: Hwnd::from_raw(raw),
        destroyed: false,
        _not_send: PhantomData,
    })
}

/// Creates the settings top-level window owned by `owner` (the main window).
///
/// `owner` is passed as the parent argument but `WS_CHILD` is not set, so this
/// is an owned top-level window rather than a dialog or a child control. The
/// window is created hidden and can be shown with the normal helpers. The
/// same window class and WndProc handle it; the host distinguishes it by HWND.
pub fn create_settings_window(
    class: &WindowClass,
    owner: Hwnd,
    title: &str,
) -> Result<Window, Win32Error> {
    if owner.is_null() {
        return Err(invalid_parameter());
    }
    let title = wide_with_nul(title);
    // SAFETY: the live class name/title buffers and owner HWND are valid; no
    // pointer escapes CreateWindowExW. WS_OVERLAPPEDWINDOW has no WS_CHILD.
    let raw = unsafe {
        CreateWindowExW(
            0,
            class.name.as_ptr(),
            title.as_ptr(),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            560,
            380,
            owner.as_raw(),
            ptr::null_mut(),
            class.instance,
            ptr::null_mut(),
        )
    };
    if raw.is_null() {
        return Err(last_error());
    }
    Ok(Window {
        hwnd: Hwnd::from_raw(raw),
        destroyed: false,
        _not_send: PhantomData,
    })
}

/// Shows a top-level window without activating it. `ShowWindow` returns the
/// previous visibility; 0 is normal for a previously hidden window and is not
/// an error, so this has no failure return.
pub fn show_window_no_activate(window: &Window) {
    // SAFETY: window.hwnd() is a valid HWND owned by the calling thread.
    unsafe {
        ShowWindow(window.hwnd().as_raw(), SW_SHOWNOACTIVATE);
    }
}

/// Shows the main window for the tray "Показать окно" command and asks for
/// foreground. A minimized window is restored (`SW_RESTORE`); otherwise
/// `SW_SHOW` keeps its current normal/maximized placement (C `_r_wnd_toggle`
/// uses `is_minimized ? SW_RESTORE : SW_SHOW`). Returns `IsWindowVisible`;
/// the foreground request is best-effort (Windows may legitimately refuse it).
pub fn show_window_activate(window: &Window) -> bool {
    let hwnd = window.hwnd().as_raw();
    // SAFETY: hwnd is a valid HWND owned by the calling thread; IsIconic only
    // reads its minimized state.
    let command = if unsafe { IsIconic(hwnd) } != 0 { SW_RESTORE } else { SW_SHOW };
    // SAFETY: window.hwnd() is a valid HWND owned by the calling thread.
    unsafe {
        ShowWindow(hwnd, command);
        let _ = SetForegroundWindow(hwnd);
    }
    is_window_visible(window.hwnd())
}

/// Keep keyboard navigation inside the active window of our UI thread.
/// A background activation refused by Windows must not redirect user input.
#[cfg(feature = "gui")]
pub(crate) fn focus_child(parent: Hwnd, control: Hwnd) -> bool {
    // SAFETY: the USER32 predicates validate the relationship and visibility
    // before setting focus. The caller owns both controls on this thread.
    unsafe {
        if GetActiveWindow() == parent.as_raw()
            && IsChild(parent.as_raw(), control.as_raw()) != 0
            && IsWindowVisible(control.as_raw()) != 0
            && IsWindowEnabled(control.as_raw()) != 0
        {
            SetFocus(control.as_raw());
            return GetFocus() == control.as_raw();
        }
    }
    false
}

#[cfg(feature = "gui")]
pub(crate) fn focused_window() -> Hwnd {
    // SAFETY: GetFocus reads the current thread's input queue. A null result
    // is a valid handle value and fails focus_child's IsChild check.
    Hwnd::from_raw(unsafe { GetFocus() })
}

/// Activate the visible owner before hiding the active modeless settings
/// window. Otherwise SW_HIDE may leave the thread with no active window.
#[cfg(feature = "gui")]
pub(crate) fn return_focus_to_owner(settings: Hwnd, owner: Hwnd, button: Hwnd) {
    // SAFETY: both windows are on the current thread. Do not show a hidden
    // main window or request foreground activation from another application.
    unsafe {
        if GetActiveWindow() == settings.as_raw() && IsWindowVisible(owner.as_raw()) != 0 {
            SetActiveWindow(owner.as_raw());
            focus_child(owner, button);
        }
    }
}

/// Hides the main window for close-to-tray (`ShowWindow(SW_HIDE)`). The
/// process, tray icon and timer keep running; only the explicit tray "Выход"
/// command exits the application. Returns `IsWindowVisible` after the call.
pub fn hide_window(window: &Window) -> bool {
    // SAFETY: window.hwnd() is a valid HWND owned by the calling thread.
    unsafe {
        ShowWindow(window.hwnd().as_raw(), SW_HIDE);
    }
    is_window_visible(window.hwnd())
}

/// `IsWindowVisible(hwnd)` — used as evidence for the visible-window smoke.
pub fn is_window_visible(hwnd: Hwnd) -> bool {
    // SAFETY: plain HWND value; an invalid/stale handle returns false.
    unsafe { IsWindowVisible(hwnd.as_raw()) != 0 }
}

/// Sets window or child-control text (`SetWindowTextW`).
pub fn set_window_text(hwnd: Hwnd, text: &str) -> Result<(), Win32Error> {
    let text = wide_with_nul(text);
    // SAFETY: hwnd is a plain handle; text is a live NUL-terminated UTF-16
    // buffer for the duration of the call.
    if unsafe { SetWindowTextW(hwnd.as_raw(), text.as_ptr()) } == 0 {
        return Err(last_error());
    }
    Ok(())
}

/// Creates a system `STATIC` child label. The handle is owned by its parent
/// and is destroyed together with it; callers must not use it after the
/// parent's `Window` is dropped.
pub fn create_static_text(
    parent: Hwnd,
    text: &str,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
) -> Result<Hwnd, Win32Error> {
    create_display_control(parent, "STATIC", 0, text, 0, (x, y, width, height))
}

#[derive(Clone, Copy)]
#[cfg(feature = "gui")]
pub(crate) enum TextAlignment {
    Start,
    End,
    Wrapped,
}

#[cfg(feature = "gui")]
pub(crate) fn create_display_text(
    parent: Hwnd,
    id: u32,
    alignment: TextAlignment,
) -> Result<Hwnd, Win32Error> {
    const SS_NOPREFIX: u32 = 0x0080;
    const SS_CENTERIMAGE: u32 = 0x0200;
    const SS_ENDELLIPSIS: u32 = 0x4000;
    const SS_RIGHT: u32 = 0x0002;
    let style = match alignment {
        TextAlignment::Start => SS_CENTERIMAGE | SS_ENDELLIPSIS,
        TextAlignment::End => SS_RIGHT | SS_CENTERIMAGE | SS_ENDELLIPSIS,
        TextAlignment::Wrapped => 0,
    };
    create_display_control(parent, "STATIC", id, "", style | SS_NOPREFIX, (0, 0, 0, 0))
}

fn create_display_control(
    parent: Hwnd,
    class_name: &str,
    id: u32,
    text: &str,
    style: u32,
    (x, y, width, height): (i32, i32, i32, i32),
) -> Result<Hwnd, Win32Error> {
    let class_name = wide_with_nul(class_name);
    let text = wide_with_nul(text);
    let instance = module_handle()?;
    // SAFETY: live string buffers, a parent HWND and the integer child ID.
    let raw = unsafe {
        CreateWindowExW(
            0,
            class_name.as_ptr(),
            text.as_ptr(),
            WS_CHILD | WS_VISIBLE | style,
            x,
            y,
            width,
            height,
            parent.as_raw(),
            id as usize as Hmenu,
            instance,
            ptr::null_mut(),
        )
    };
    if raw.is_null() {
        return Err(last_error());
    }
    Ok(Hwnd::from_raw(raw))
}

#[cfg(feature = "gui")]
pub(crate) fn create_memory_bar(parent: Hwnd, id: u32) -> Result<Hwnd, Win32Error> {
    const PBS_SMOOTH: u32 = 0x0001;
    let bar = create_display_control(
        parent, "msctls_progress32", id, "", PBS_SMOOTH, (0, 0, 0, 0),
    )?;
    // SAFETY: empty NUL-terminated strings select the classic renderer for
    // this control, allowing an explicit accent and background via PBM_*.
    unsafe { SetWindowTheme(bar.as_raw(), [0u16].as_ptr(), [0u16].as_ptr()) };
    Ok(bar)
}

#[cfg(feature = "gui")]
pub(crate) fn set_memory_bar(bar: Hwnd, percent: u32) {
    send_message(bar, 0x0402, percent.min(100) as usize, 0); // PBM_SETPOS
}

#[cfg(feature = "gui")]
pub(crate) fn color_memory_bar(bar: Hwnd, fill: ColorRef, track: ColorRef) {
    send_message(bar, 0x0409, 0, fill as Lparam); // PBM_SETBARCOLOR
    send_message(bar, 0x2001, 0, track as Lparam); // PBM_SETBKCOLOR
}

/// Keep the common control (and its range/value provider). Clip only the
/// classic renderer's two-pixel inset and the outside corners of its track.
#[cfg(feature = "gui")]
pub(crate) fn place_memory_bar(
    bar: Hwnd, left: i32, top: i32, width: i32, height: i32,
) -> Result<(), Win32Error> {
    const INSET: i32 = 2;
    place_child(bar, left - INSET, top - INSET, width + 2 * INSET, height + 2 * INSET)?;
    // SAFETY: the region is in window coordinates. On success Windows owns
    // it and releases the previous one. On failure release our copy here.
    unsafe {
        let region = CreateRoundRectRgn(INSET, INSET, INSET + width + 1, INSET + height + 1, height, height);
        if !region.is_null() && SetWindowRgn(bar.as_raw(), region, 0) == 0 {
            DeleteObject(region);
        }
    }
    Ok(())
}

/// Creates a `SysTabControl32` child for the settings scaffold.
pub fn create_tab_control(
    parent: Hwnd,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
) -> Result<Hwnd, Win32Error> {
    let class_name = wide_with_nul("SysTabControl32");
    let text = wide_with_nul("");
    let instance = module_handle()?;
    // SAFETY: live NUL-terminated buffers; parent is valid; menu/param null.
    let raw = unsafe {
        CreateWindowExW(
            0,
            class_name.as_ptr(),
            text.as_ptr(),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | 0x0200, // TCS_MULTILINE
            x,
            y,
            width,
            height,
            parent.as_raw(),
            ptr::null_mut(),
            instance,
            ptr::null_mut(),
        )
    };
    if raw.is_null() {
        return Err(last_error());
    }
    Ok(Hwnd::from_raw(raw))
}

fn insert_tab_item(hwnd: Hwnd, index: usize, title: &str) -> Result<(), Win32Error> {
    let mut title = wide_with_nul(title);
    let item = TcItemW {
        mask: TCIF_TEXT,
        state: 0,
        state_mask: 0,
        psz_text: title.as_mut_ptr(),
        cch_text: title.len() as i32,
        i_image: 0,
        l_param: 0,
    };
    let result = send_message(
        hwnd,
        TCM_INSERTITEMW,
        index,
        &item as *const TcItemW as Lparam,
    );
    if result == -1 {
        Err(last_error())
    } else {
        Ok(())
    }
}

/// Inserts the five read-only settings tabs in C order.
pub fn init_settings_tabs(hwnd: Hwnd, titles: &[&str]) -> Result<(), Win32Error> {
    if titles.is_empty() {
        return Err(invalid_parameter());
    }
    for (index, title) in titles.iter().enumerate() {
        insert_tab_item(hwnd, index, title)?;
    }
    Ok(())
}

pub fn update_settings_tabs(hwnd: Hwnd, titles: &[&str]) -> Result<(), Win32Error> {
    for (index, title) in titles.iter().enumerate() {
        let mut wide = wide_with_nul(title);
        let mut item = TcItemW {
            mask: TCIF_TEXT,
            state: 0,
            state_mask: 0,
            psz_text: wide.as_mut_ptr(),
            cch_text: wide.len() as i32,
            i_image: -1,
            l_param: 0,
        };
        if send_message(hwnd, TCM_SETITEMW, index, (&mut item as *mut TcItemW) as Lparam) == 0 {
            return Err(last_error());
        }
    }
    Ok(())
}

/// Read a tab's live, localized label while painting its native item rectangle.
#[cfg(feature = "gui")]
pub(crate) fn tab_title(hwnd: Hwnd, index: usize, buffer: &mut [u16]) -> bool {
    if buffer.is_empty() {
        return false;
    }
    let mut item = TcItemW {
        mask: TCIF_TEXT,
        state: 0,
        state_mask: 0,
        psz_text: buffer.as_mut_ptr(),
        cch_text: buffer.len().min(i32::MAX as usize) as i32,
        i_image: -1,
        l_param: 0,
    };
    send_message(hwnd, TCM_FIRST + 60, index, (&mut item as *mut TcItemW) as Lparam) != 0
}

/// `TabCtrl_GetItemCount` for smoke evidence.
pub fn tab_item_count(hwnd: Hwnd) -> Result<i32, Win32Error> {
    let count = send_message(hwnd, TCM_GETITEMCOUNT, 0, 0);
    if count < 0 {
        Err(last_error())
    } else {
        Ok(count as i32)
    }
}

/// `TabCtrl_GetCurSel`; `None` means no tab is selected (`-1`).
pub fn tab_selected_index(hwnd: Hwnd) -> Result<Option<i32>, Win32Error> {
    let index = send_message(hwnd, TCM_GETCURSEL, 0, 0);
    if index < -1 {
        Err(last_error())
    } else if index == -1 {
        Ok(None)
    } else {
        Ok(Some(index as i32))
    }
}

/// Programmatic tab selection. The previous index (`-1` if none) is not an
/// error; callers verify the resulting selection with [`tab_selected_index`].
pub fn set_tab_selected_index(hwnd: Hwnd, index: i32) {
    let _ = send_message(hwnd, TCM_SETCURSEL, index as usize, 0);
}

#[cfg(feature = "gui")]
pub(crate) fn tab_display_area(hwnd: Hwnd, width: i32, height: i32, dpi: u32) -> Rect {
    let padding = (scale_for_dpi(7, dpi) << 16) | scale_for_dpi(10, dpi);
    send_message(hwnd, TCM_FIRST + 43, 0, padding as Lparam); // TCM_SETPADDING
    let mut display = Rect { left: 0, top: 0, right: width, bottom: height };
    send_message(hwnd, TCM_FIRST + 40, 0, (&mut display as *mut Rect) as Lparam);
    display
}

/// The main face sends the usual BN_CLICKED. The arrow sends BCN_DROPDOWN.
#[cfg(feature = "gui")]
pub(crate) fn create_split_button(parent: Hwnd, id: u32, text: &str) -> Result<Hwnd, Win32Error> {
    const BS_SPLITBUTTON: u32 = 0x0000_000C;
    create_display_control(parent, "BUTTON", id, text, WS_TABSTOP | BS_SPLITBUTTON, (0, 0, 0, 0))
}

/// Creates a `BUTTON` child with a caller-defined `WM_COMMAND` id.
pub fn create_button(
    parent: Hwnd,
    id: u32,
    text: &str,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
) -> Result<Hwnd, Win32Error> {
    if id == 0 || id > u16::MAX as u32 || text.is_empty() {
        return Err(invalid_parameter());
    }
    let class_name = wide_with_nul("BUTTON");
    let text = wide_with_nul(text);
    let instance = module_handle()?;
    // SAFETY: live class/text buffers; parent valid; the menu argument carries
    // the child control id in its documented integer form; no pointer escapes.
    let raw = unsafe {
        CreateWindowExW(
            0,
            class_name.as_ptr(),
            text.as_ptr(),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_PUSHBUTTON,
            x,
            y,
            width,
            height,
            parent.as_raw(),
            id as usize as Hmenu,
            instance,
            ptr::null_mut(),
        )
    };
    if raw.is_null() {
        return Err(last_error());
    }
    Ok(Hwnd::from_raw(raw))
}

/// Shows or hides a child control (`ShowWindow(SW_SHOW/SW_HIDE)`), returning
/// its resulting `IsWindowVisible` state for smoke assertions.
pub fn set_control_visible(hwnd: Hwnd, visible: bool) -> bool {
    // SAFETY: hwnd is a child control owned by this UI thread; flags are plain.
    unsafe {
        ShowWindow(hwnd.as_raw(), if visible { SW_SHOW } else { SW_HIDE });
    }
    is_window_visible(hwnd)
}

#[cfg(feature = "gui")]
pub(crate) fn style_default_button(button: Hwnd) {
    send_message(button, 0x00F4, 1, 1); // BM_SETSTYLE, BS_DEFPUSHBUTTON
}

/// Reads the common `NMHDR` prefix of a synchronous `WM_NOTIFY` payload.
///
/// # Safety
/// Nonzero `lparam` must point to a readable `NMHDR` throughout this call.
#[cfg(feature = "gui")]
pub(crate) unsafe fn notification_header(lparam: Lparam) -> Option<NmHdr> {
    if lparam == 0 {
        return None;
    }
    // SAFETY: a non-null WM_NOTIFY lParam points to an NMHDR valid for the
    // duration of the window procedure; read_unaligned tolerates any alignment.
    Some(unsafe { ptr::read_unaligned(lparam as *const NmHdr) })
}

// NMCUSTOMDRAW, commctrl.h. Only the prepaint fields and item state are read.
#[cfg(feature = "gui")]
#[repr(C)]
struct CustomDraw {
    header: NmHdr,
    stage: u32,
    dc: Hdc,
    bounds: Rect,
    item: usize,
    state: u32,
    data: Lparam,
}

#[cfg(feature = "gui")]
pub(crate) struct ButtonStyle {
    pub surface: ColorRef,
    pub normal: ColorRef,
    pub hot: ColorRef,
    pub pressed: ColorRef,
    pub edge: ColorRef,
    pub text: ColorRef,
    pub focus: ColorRef,
}

/// Paint a native push button during NM_CUSTOMDRAW. Leave split buttons,
/// disabled controls, high contrast and all input behavior to comctl32.
///
/// # Safety
/// `lparam` must be the current WM_NOTIFY payload from the window procedure.
/// The callback must return a style only for known push buttons.
#[cfg(feature = "gui")]
pub(crate) unsafe fn draw_action_button(
    lparam: Lparam, style_for: impl FnOnce(Hwnd) -> Option<ButtonStyle>,
) -> Option<Lresult> {
    const NM_CUSTOMDRAW: u32 = (-12i32) as u32;
    const CDDS_PREPAINT: u32 = 1;
    const CDRF_SKIPDEFAULT: Lresult = 4;
    const DT_HIDEPREFIX: u32 = 0x0010_0000;
    const DT_END_ELLIPSIS: u32 = 0x0000_8000;
    // SAFETY: the synchronous header is readable by the caller's contract.
    let header = unsafe { notification_header(lparam)? };
    if header.code != NM_CUSTOMDRAW {
        return None;
    }
    let button = header.hwnd_from;
    let style = style_for(button)?;
    // SAFETY: NM_CUSTOMDRAW from this push button contains NMCUSTOMDRAW
    // until we return. Read only the fields defined for CDDS_PREPAINT.
    let draw = unsafe { &*(lparam as *const CustomDraw) };
    if draw.stage != CDDS_PREPAINT || draw.dc.is_null() || draw.state & 0x0004 != 0 {
        return None; // CDIS_DISABLED
    }
    let dc = draw.dc;
    let bounds = draw.bounds;
    let dpi = get_dpi_for_window(button);
    let px = |value| scale_for_dpi(value, dpi);
    let mut title = [0u16; 256];
    // SAFETY: a live child and a writable UTF-16 array of the stated length.
    let len = unsafe { GetWindowTextW(button.as_raw(), title.as_mut_ptr(), title.len() as i32) };
    if len <= 0 || len as usize >= title.len() - 1 {
        return None;
    }
    let state = send_message(button, 0x00F2, 0, 0); // BM_GETSTATE
    let cues = send_message(button, 0x0129, 0, 0); // WM_QUERYUISTATE
    let font = send_message(button, 0x0031, 0, 0) as Hfont; // WM_GETFONT
    let fill = if state & 4 != 0 || draw.state & 1 != 0 { // BST_PUSHED, CDIS_SELECTED
        style.pressed
    } else if state & 0x0200 != 0 || draw.state & 0x0040 != 0 { // BST_HOT, CDIS_HOT
        style.hot
    } else {
        style.normal
    };
    let focused = state & 8 != 0 || draw.state & 0x0010 != 0; // BST_FOCUS, CDIS_FOCUS
    let mut flags = DT_SINGLELINE | DT_VCENTER | DT_CENTER;
    if cues & 2 != 0 {
        flags |= DT_HIDEPREFIX;
    }
    let inset = |gap| Rect {
        left: bounds.left + gap, top: bounds.top + gap,
        right: bounds.right - gap, bottom: bounds.bottom - gap,
    };
    // SAFETY: dc is borrowed until this notification returns, the font is
    // owned by the host, and title remains live throughout DrawTextW.
    // Always restore the DC before returning to the native control.
    unsafe {
        let saved = SaveDC(dc);
        if saved == 0 {
            return None;
        }
        fill_color(dc, &bounds, style.surface);
        if focused {
            round_panel(dc, &bounds, px(6), style.surface, style.focus);
        }
        round_panel(dc, &inset(px(2)), px(4), fill, style.edge);
        if !font.is_null() {
            SelectObject(dc, font);
        }
        SetBkMode(dc, TRANSPARENT);
        SetTextColor(dc, style.text);
        let mut text = inset(px(4));
        DrawTextW(dc, title.as_ptr(), len, &mut text, flags | DT_END_ELLIPSIS);
        RestoreDC(dc, saved);
    }
    Some(CDRF_SKIPDEFAULT)
}

// Only typed control and smoke helpers in this module call this function.
fn send_message(hwnd: Hwnd, message: u32, wparam: Wparam, lparam: Lparam) -> Lresult {
    // SAFETY: callers synthesize the documented payload and keep any local
    // pointer alive until this synchronous dispatch completes.
    unsafe { SendMessageW(hwnd.as_raw(), message, wparam, lparam) }
}

#[cfg(feature = "gui")]
pub(crate) fn send_close(hwnd: Hwnd) {
    send_message(hwnd, WM_CLOSE, 0, 0);
}

#[cfg(feature = "gui")]
pub(crate) fn send_dpi_change(hwnd: Hwnd, dpi: u16, suggested: &Rect) {
    let dpi = usize::from(dpi);
    send_message(hwnd, WM_DPICHANGED, dpi | (dpi << 16), suggested as *const Rect as Lparam);
}

#[cfg(feature = "gui")]
pub(crate) fn send_tab_notification(hwnd: Hwnd, header: &NmHdr) {
    send_message(hwnd, WM_NOTIFY, header.id_from, header as *const NmHdr as Lparam);
}

/// Creates the report-mode `SysListView32` used as the read-only memory table.
/// It has no checkboxes, grouping, colors or sorting; the caller inserts two
/// columns (Region, Value) and nine rows through the helpers below.
pub fn create_listview(
    parent: Hwnd,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
) -> Result<Hwnd, Win32Error> {
    let class_name = wide_with_nul("SysListView32");
    let text = wide_with_nul("");
    let instance = module_handle()?;
    // SAFETY: live NUL-terminated class/text buffers; parent is valid and
    // menu/param are null. The extended report style is a plain flag bitmask.
    let raw = unsafe {
        CreateWindowExW(
            0,
            class_name.as_ptr(),
            text.as_ptr(),
            WS_CHILD
                | WS_VISIBLE
                | WS_BORDER
                | WS_TABSTOP
                | LVS_REPORT
                | LVS_SHOWSELALWAYS
                | LVS_NOSORTHEADER,
            x,
            y,
            width,
            height,
            parent.as_raw(),
            ptr::null_mut(),
            instance,
            ptr::null_mut(),
        )
    };
    if raw.is_null() {
        return Err(last_error());
    }
    let hwnd = Hwnd::from_raw(raw);
    let result = send_message(
        hwnd,
        LVM_SETEXTENDEDLISTVIEWSTYLE,
        0,
        (LVS_EX_FULLROWSELECT | LVS_EX_DOUBLEBUFFER) as Lparam,
    );
    if result == 0 {
        // The style is visual sugar; failure must not discard a usable table,
        // but there is no separate error code guaranteed by comctl32.
    }
    Ok(hwnd)
}

fn insert_listview_column(
    hwnd: Hwnd,
    index: i32,
    title: &str,
    width: i32,
) -> Result<(), Win32Error> {
    let mut title = wide_with_nul(title);
    let column = LvColumnW {
        mask: LVCF_FMT | LVCF_WIDTH | LVCF_TEXT | LVCF_SUBITEM,
        fmt: LVCFMT_LEFT,
        cx: width,
        psz_text: title.as_mut_ptr(),
        cch_text_max: title.len() as i32,
        i_sub_item: index,
        i_image: 0,
        i_order: index,
        cx_min: 0,
        cx_default: 0,
        cx_ideal: 0,
    };
    let result = send_message(
        hwnd,
        LVM_INSERTCOLUMNW,
        index as usize,
        &column as *const LvColumnW as Lparam,
    );
    if result == -1 {
        Err(last_error())
    } else {
        Ok(())
    }
}

/// Inserts the two report columns, in C order: Region then Value.
pub fn init_listview_columns(hwnd: Hwnd) -> Result<(), Win32Error> {
    insert_listview_column(hwnd, 0, "Region", 190)?;
    insert_listview_column(hwnd, 1, "Value", 310)?;
    Ok(())
}

pub fn layout_listview_columns(hwnd: Hwnd, region: i32, value: i32) {
    send_message(hwnd, LVM_SETCOLUMNWIDTH, 0, region as Lparam);
    send_message(hwnd, LVM_SETCOLUMNWIDTH, 1, value as Lparam);
}

/// Inserts one empty report row. Column text is then filled with
/// [`set_listview_cell`]. Returns an error when the row index was rejected.
pub fn insert_listview_row(hwnd: Hwnd, row: i32) -> Result<(), Win32Error> {
    let item = LvItemW {
        mask: LVIF_TEXT,
        i_item: row,
        i_sub_item: 0,
        state: 0,
        state_mask: 0,
        psz_text: ptr::null_mut(),
        cch_text_max: 0,
        i_image: 0,
        l_param: 0,
        i_indent: 0,
        i_group_id: 0,
        c_columns: 0,
        pu_columns: ptr::null_mut(),
        pi_col_fmt: ptr::null_mut(),
        i_group: 0,
    };
    // LVM_INSERTITEMW returns the new item index (or -1 on failure); an empty
    // text pointer is valid and is filled by LVM_SETITEMTEXTW afterwards.
    let result = send_message(
        hwnd,
        LVM_INSERTITEMW,
        0,
        &item as *const LvItemW as Lparam,
    );
    if result == -1 {
        Err(last_error())
    } else {
        Ok(())
    }
}

/// Sets one cell's text (`LVM_SETITEMTEXTW`, synchronous). The UTF-16 buffer is
/// local to this call; only the copied characters are retained by the control.
pub fn set_listview_cell(
    hwnd: Hwnd,
    row: i32,
    column: i32,
    text: &str,
) -> Result<(), Win32Error> {
    let mut text = wide_with_nul(text);
    let item = LvItemW {
        mask: LVIF_TEXT,
        i_item: row,
        i_sub_item: column,
        state: 0,
        state_mask: 0,
        psz_text: text.as_mut_ptr(),
        cch_text_max: text.len() as i32,
        i_image: 0,
        l_param: 0,
        i_indent: 0,
        i_group_id: 0,
        c_columns: 0,
        pu_columns: ptr::null_mut(),
        pi_col_fmt: ptr::null_mut(),
        i_group: 0,
    };
    let result = send_message(
        hwnd,
        LVM_SETITEMTEXTW,
        row as usize,
        &item as *const LvItemW as Lparam,
    );
    if result == 0 {
        Err(last_error())
    } else {
        Ok(())
    }
}

/// Reads one cell back for the smoke evidence (`LVM_GETITEMTEXTW`).
pub fn get_listview_cell(hwnd: Hwnd, row: i32, column: i32) -> Result<String, Win32Error> {
    let mut buffer = vec![0u16; 512];
    let item = LvItemW {
        mask: LVIF_TEXT,
        i_item: row,
        i_sub_item: column,
        state: 0,
        state_mask: 0,
        psz_text: buffer.as_mut_ptr(),
        cch_text_max: buffer.len() as i32,
        i_image: 0,
        l_param: 0,
        i_indent: 0,
        i_group_id: 0,
        c_columns: 0,
        pu_columns: ptr::null_mut(),
        pi_col_fmt: ptr::null_mut(),
        i_group: 0,
    };
    let length = send_message(
        hwnd,
        LVM_GETITEMTEXTW,
        row as usize,
        &item as *const LvItemW as Lparam,
    );
    if length < 0 {
        return Err(last_error());
    }
    let length = length as usize;
    let end = buffer
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(length)
        .min(buffer.len());
    Ok(String::from_utf16_lossy(&buffer[..end]))
}

/// `LVM_GETITEMCOUNT` for smoke assertions and the settings dialog invariants.
pub fn listview_item_count(hwnd: Hwnd) -> Result<i32, Win32Error> {
    let count = send_message(hwnd, LVM_GETITEMCOUNT, 0, 0);
    if count < 0 {
        Err(last_error())
    } else {
        Ok(count as i32)
    }
}

/// The system window-background brush (`GetSysColorBrush(COLOR_WINDOW)`).
/// It is a shared system brush and must not be deleted by the caller.
pub fn system_window_brush() -> Option<Hbrush> {
    // SAFETY: GetSysColorBrush has no pointers; the returned stock brush is
    // owned by the system.
    let brush = unsafe { GetSysColorBrush(COLOR_WINDOW) };
    if brush.is_null() {
        None
    } else {
        Some(brush)
    }
}

impl Window {
    /// The window handle (a copyable value; see [`Hwnd`]).
    #[inline]
    pub const fn hwnd(&self) -> Hwnd {
        self.hwnd
    }

    /// Posts a message to the window's message queue (thread-safe).
    ///
    /// `PostMessageW` returns immediately. A false result (for example after
    /// the window has been destroyed) is reported as `Err`; a `true` result
    /// only means the message was queued. The host uses this for
    /// `WM_APP_JOB_DONE` from the worker and for any other posted notification.
    pub fn post_message(
        &self,
        message: u32,
        wparam: Wparam,
        lparam: Lparam,
    ) -> Result<(), Win32Error> {
        post_message(self.hwnd, message, wparam, lparam)
    }

    /// Installs or replaces the posted timer `id` (`SetTimer` with a null
    /// callback, so Windows posts `WM_TIMER` with `wParam == id`).
    ///
    /// `id` must be non-zero: zero asks Windows to choose an identifier, which
    /// this wrapper cannot return to the caller. `elapse_ms` is passed through
    /// unchanged; Windows clamps values below `USER_TIMER_MINIMUM` (10 ms) to
    /// 10 ms and values above `USER_TIMER_MAXIMUM` (0x7FFF_FFFF) to 1 ms. The
    /// adaptive-timer policy (the 50 ms..`0x7FFF_FFFF` range of §3) lives in the
    /// host, not here.
    pub fn set_timer(&self, id: usize, elapse_ms: u32) -> Result<(), Win32Error> {
        if id == 0 {
            return Err(invalid_parameter());
        }
        // SAFETY: the window is alive (we own it), `id` is non-zero and the
        // callback is null, so Windows posts WM_TIMER instead of calling code.
        let result = unsafe { SetTimer(self.hwnd.as_raw(), id, elapse_ms, None) };
        if result == 0 {
            return Err(last_error());
        }
        Ok(())
    }

    /// Removes the timer `id` previously installed with [`Window::set_timer`].
    ///
    /// A zero id is rejected. If the timer no longer exists the Win32 call
    /// fails; the error is returned rather than ignored so an exit path can
    /// tell a real failure from a no-op, but callers may treat it as benign.
    pub fn kill_timer(&self, id: usize) -> Result<(), Win32Error> {
        if id == 0 {
            return Err(invalid_parameter());
        }
        // SAFETY: the window is alive and `id` is a non-zero timer id.
        let ok = unsafe { KillTimer(self.hwnd.as_raw(), id) };
        if ok == 0 {
            return Err(last_error());
        }
        Ok(())
    }

    /// Registers a system-wide hotkey `id` for this window (`RegisterHotKey`).
    ///
    /// `id` must be in `0x0000..=0xBFFF` (the application range; `0xC000..=0xFFFF`
    /// is reserved for DLLs) and `virtual_key` must be non-zero. The window
    /// then receives `WM_HOTKEY` with `wParam == id as Wparam`. `MOD_NOREPEAT`
    /// can be OR-ed into `modifiers` to suppress auto-repeat.
    ///
    /// Registration is global while the window exists; call
    /// [`Window::unregister_hot_key`] before exit/hotkey changes. On failure
    /// the Win32 error (for example `ERROR_HOTKEY_ALREADY_REGISTERED`) is
    /// returned and the host should show it once rather than retrying in a loop.
    pub fn register_hot_key(
        &self,
        id: i32,
        modifiers: HotKeyModifiers,
        virtual_key: u32,
    ) -> Result<(), Win32Error> {
        if !(0..=0xBFFF).contains(&id) || virtual_key == 0 {
            return Err(invalid_parameter());
        }
        // SAFETY: the window is alive; `id`, `modifiers` and `virtual_key` are
        // plain values copied by the API.
        let ok = unsafe {
            RegisterHotKey(
                self.hwnd.as_raw(),
                id,
                modifiers.bits(),
                virtual_key,
            )
        };
        if ok == 0 {
            return Err(last_error());
        }
        Ok(())
    }

    /// Unregisters a hotkey previously registered with
    /// [`Window::register_hot_key`].
    pub fn unregister_hot_key(&self, id: i32) -> Result<(), Win32Error> {
        if !(0..=0xBFFF).contains(&id) {
            return Err(invalid_parameter());
        }
        // SAFETY: the window is alive and `id` is in the application range.
        let ok = unsafe { UnregisterHotKey(self.hwnd.as_raw(), id) };
        if ok == 0 {
            return Err(last_error());
        }
        Ok(())
    }

    /// Destroys the window now, returning a `DestroyWindow` failure to the
    /// caller instead of ignoring it in `Drop`.
    ///
    /// After this call the value is consumed and `Drop` does not call
    /// `DestroyWindow` a second time. The exit order of §2 must still be
    /// respected by the host: unregister the hotkey, kill the timer, delete the
    /// tray icon and join/account for the worker before destroying the window.
    pub fn destroy(mut self) -> Result<(), Win32Error> {
        // SAFETY: `self.hwnd` is the window created in this module (or a raw
        // handle only through this type's construction path) and is destroyed
        // at most once; the flag is set only after a successful call.
        let ok = unsafe { DestroyWindow(self.hwnd.as_raw()) };
        if ok == 0 {
            return Err(last_error());
        }
        self.destroyed = true;
        Ok(())
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        if !self.destroyed {
            // SAFETY: we still own a live window created by
            // create_hidden_window (or returned through the same constructor)
            // and this is the only remaining DestroyWindow call.
            unsafe {
                DestroyWindow(self.hwnd.as_raw());
            }
        }
    }
}

/// Posts a message to `hwnd` from any thread.
///
/// Free-function form of [`Window::post_message`], for the worker that has
/// only a copied [`Hwnd`] and must not own the window.
pub fn post_message(
    hwnd: Hwnd,
    message: u32,
    wparam: Wparam,
    lparam: Lparam,
) -> Result<(), Win32Error> {
    // SAFETY: PostMessageW accepts any HWND value and does not dereference
    // it in the caller; a destroyed window simply makes the call fail. All
    // arguments are plain values.
    let ok = unsafe { PostMessageW(hwnd.as_raw(), message, wparam, lparam) };
    if ok == 0 {
        return Err(last_error());
    }
    Ok(())
}

/// Default window procedure for messages the host does not handle.
///
/// Call this from the `WndProc` for `WM_NCCREATE`, `WM_CREATE`, system
/// messages, etc. It is safe to call with any `Hwnd` (including null) and any
/// message values.
/// # Safety
/// The message and any pointer payload must come from the current WndProc
/// invocation and retain the lifetime required by that message.
#[cfg(feature = "gui")]
pub(crate) unsafe fn def_window_proc(
    hwnd: Hwnd,
    message: u32,
    wparam: Wparam,
    lparam: Lparam,
) -> Lresult {
    // SAFETY: the caller forwards a valid WndProc invocation unchanged.
    unsafe { DefWindowProcW(hwnd.as_raw(), message, wparam, lparam) }
}

/// Runs the calling thread's message loop until `WM_QUIT`.
///
/// Retrieves messages for all windows of the thread (`GetMessageW` with a
/// null window filter, `0, 0`), calls `TranslateMessage` and
/// `DispatchMessageW`, and returns the `WM_QUIT` `wParam` as the exit code.
/// A `GetMessageW` of `-1` is reported as the current Win32 error.
///
/// The host's `WndProc` is responsible for calling [`post_quit_message`] when
/// the loop should stop (normally from `WM_DESTROY`). This function never
/// creates or destroys a window; it just pumps messages.
pub fn run_message_loop() -> Result<i32, Win32Error> {
    dispatch_window_messages(None, |_| false)
}

#[cfg(feature = "gui")]
pub const ABOUT_COMMAND: u32 = 163;

#[repr(C)]
#[cfg(feature = "gui")]
struct Accelerator {
    flags: u8,
    key: u16,
    command: u16,
}

struct AcceleratorTable(*mut c_void);

impl Drop for AcceleratorTable {
    fn drop(&mut self) {
        // SAFETY: this value owns a handle returned by CreateAcceleratorTableW.
        unsafe { DestroyAcceleratorTable(self.0) };
    }
}

/// Reuse the C application's main-window shortcuts and dialog navigation.
#[cfg(feature = "gui")]
pub fn run_desktop_message_loop(
    main_window: Hwnd,
    is_dialog: impl Fn(Hwnd) -> bool,
) -> Result<i32, Win32Error> {
    const FVIRTKEY: u8 = 0x01;
    let mut keys = [
        Accelerator { flags: FVIRTKEY, key: 0x70, command: ABOUT_COMMAND as u16 }, // F1
        Accelerator { flags: FVIRTKEY, key: 0x71, command: TrayCommand::Settings.id() as u16 }, // F2
    ];
    // SAFETY: keys contains two valid ACCEL entries which Windows copies.
    let raw = unsafe { CreateAcceleratorTableW(keys.as_mut_ptr(), keys.len() as i32) };
    if raw.is_null() {
        return Err(last_error());
    }
    let table = AcceleratorTable(raw);
    dispatch_window_messages(Some((main_window, &table)), is_dialog)
}

fn dispatch_window_messages(
    accelerators: Option<(Hwnd, &AcceleratorTable)>,
    is_dialog: impl Fn(Hwnd) -> bool,
) -> Result<i32, Win32Error> {
    let mut msg = Msg::default();
    loop {
        // SAFETY: `msg` is a correctly sized MSG buffer; null HWND and zero
        // filter values request every message of this thread.
        let result = unsafe { GetMessageW(&mut msg, ptr::null_mut(), 0, 0) };
        if result == -1 {
            return Err(last_error());
        }
        if result == 0 {
            // WM_QUIT: wParam carries the exit code supplied to PostQuitMessage.
            return Ok(msg.w_param as i32);
        }
        if (0x0100..=0x0109).contains(&msg.message) && !msg.hwnd.is_null() {
            // SAFETY: GetMessageW initialized msg; both calls use a live HWND.
            let root = Hwnd::from_raw(unsafe { GetAncestor(msg.hwnd.as_raw(), 2) }); // GA_ROOT
            if let Some((main, table)) = accelerators
                && root == main
                // SAFETY: this thread owns the table and main window. Windows
                // may call its procedure synchronously during translation.
                && unsafe { TranslateAcceleratorW(main.as_raw(), table.0, &mut msg) } != 0
            {
                continue;
            }
            // The caller released its state borrow before dispatch.
            if !root.is_null() && is_dialog(root)
                && unsafe { IsDialogMessageW(root.as_raw(), &mut msg) } != 0
            {
                continue;
            }
        }
        // SAFETY: msg was filled by GetMessageW and is valid until the next
        // GetMessageW call. TranslateMessage/DispatchMessageW do not retain it.
        unsafe {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

/// Native confirmation with an explicit verb. The normal preview button has
/// no shield. Only the button that requests Windows consent gets one.
#[cfg(feature = "gui")]
pub(crate) mod action_dialog {
    use super::*;

    // CommCtrl.h scopes these two structures under pshpack1.h, including
    // on ARM64. Both icon unions are unused pointer-sized fields.
    #[repr(C, packed)]
    struct Button {
        id: i32,
        label: *const u16,
    }

    #[repr(C, packed)]
    #[derive(Default)]
    struct Config {
        size: u32,
        owner: HwndRaw,
        instance: Hinstance,
        flags: u32,
        common_buttons: u32,
        title: *const u16,
        icon: Hicon,
        instruction: *const u16,
        content: *const u16,
        button_count: u32,
        buttons: *const Button,
        default_button: i32,
        radio_count: u32,
        radio_buttons: *const Button,
        default_radio: i32,
        verification: *const u16,
        expanded_info: *const u16,
        expanded_control: *const u16,
        collapsed_control: *const u16,
        footer_icon: Hicon,
        footer: *const u16,
        callback: Option<unsafe extern "system" fn(HwndRaw, u32, Wparam, Lparam, isize) -> i32>,
        callback_data: isize,
        width: u32,
    }

    #[cfg(target_pointer_width = "64")]
    const _: () = {
        assert!(size_of::<Button>() == 12);
        assert!(size_of::<Config>() == 160);
        assert!(offset_of!(Config, owner) == 4);
        assert!(offset_of!(Config, buttons) == 64);
        assert!(offset_of!(Config, callback) == 140);
    };

    type TaskDialogIndirect = unsafe extern "system" fn(*const Config, *mut i32, *mut i32, *mut i32) -> i32;

    const ACTION_ID: i32 = 100;
    const IDCANCEL: i32 = 2;
    const IDCLOSE: i32 = 8;

    fn plan_content(content: &str, rtl: bool) -> Vec<u16> {
        if !rtl {
            return wide_with_nul(content);
        }
        // The preview's fallback text, operation numbers and masks are LTR
        // even in a mirrored TaskDialog. Keep the two edges of each line in
        // that run so that periods and warning markers stay with the text.
        let directed = content.lines().map(|line| {
            if line.is_empty() { String::new() } else { format!("\u{200E}{line}\u{200E}") }
        }).collect::<Vec<_>>().join("\n");
        wide_with_nul(&directed)
    }

    #[test]
    fn mirrored_plan_keeps_numbering_and_punctuation_inside_each_ltr_line() {
        let text = "1. Working set *\n\n* Check the plan.";
        assert_eq!(plan_content(text, false), wide_with_nul(text));
        assert_eq!(plan_content(text, true), wide_with_nul(
            "\u{200E}1. Working set *\u{200E}\n\n\u{200E}* Check the plan.\u{200E}"
        ));
    }

    unsafe extern "system" fn show_shield(
        hwnd: HwndRaw, notification: u32, _: Wparam, _: Lparam, _: isize,
    ) -> i32 {
        if notification == 0 { // TDN_CREATED
            // TDM_SET_BUTTON_ELEVATION_REQUIRED_STATE. Both parameters are
            // integers. Windows owns this dialog throughout the callback.
            send_message(Hwnd::from_raw(hwnd), 0x0400 + 115, ACTION_ID as Wparam, 1);
        }
        0
    }

    pub(crate) fn confirm(
        owner: Hwnd, title: &str, instruction: &str, content: &str, action: &str,
        shield: bool, rtl: bool,
    ) -> Result<bool, i32> {
        show(owner, title, instruction, content, Some(action), shield, rtl)
    }

    /// Read-only inspection has no affirmative action, even on Enter.
    pub(crate) fn inspect(
        owner: Hwnd, title: &str, instruction: &str, content: &str, rtl: bool,
    ) -> Result<(), i32> {
        show(owner, title, instruction, content, None, false, rtl).map(|_| ())
    }

    fn show(
        owner: Hwnd, title: &str, instruction: &str, content: &str, action: Option<&str>,
        shield: bool, rtl: bool,
    ) -> Result<bool, i32> {
        const TDF_ALLOW_DIALOG_CANCELLATION: u32 = 0x0008;
        const TDF_POSITION_RELATIVE_TO_WINDOW: u32 = 0x1000;
        const TDF_RTL_LAYOUT: u32 = 0x2000;
        const TDCBF_CANCEL_BUTTON: u32 = 0x0008;
        const TDCBF_CLOSE_BUTTON: u32 = 0x0020;
        // The GUI has a common-controls v6 manifest. Static ordinal imports
        // would also require v6 when loading a manifest-free library test.
        // Failure to obtain the dialog can never grant consent.
        let controls = crate::win::SystemModule::common_controls().ok_or(0x8007_007Eu32 as i32)?;
        let symbol = controls.symbol(c"TaskDialogIndirect").ok_or(0x8007_007Fu32 as i32)?;
        // SAFETY: this is the signature from CommCtrl.h. The owning module
        // reference stays in scope until the dialog and its callback return.
        let show = unsafe { std::mem::transmute::<crate::win::ProcAddress, TaskDialogIndirect>(symbol) };
        let title = wide_with_nul(title);
        let instruction = wide_with_nul(instruction);
        let content = plan_content(content, rtl);
        let label = action.map(wide_with_nul);
        let button = label.as_ref().map(|text| Button { id: ACTION_ID, label: text.as_ptr() });
        let config = Config {
            size: size_of::<Config>() as u32,
            owner: owner.as_raw(),
            flags: TDF_ALLOW_DIALOG_CANCELLATION | TDF_POSITION_RELATIVE_TO_WINDOW
                | if rtl { TDF_RTL_LAYOUT } else { 0 },
            common_buttons: if button.is_some() { TDCBF_CANCEL_BUTTON } else { TDCBF_CLOSE_BUTTON },
            title: title.as_ptr(),
            instruction: instruction.as_ptr(),
            content: content.as_ptr(),
            button_count: u32::from(button.is_some()),
            buttons: button.as_ref().map_or(ptr::null(), |b| b as *const Button),
            default_button: if button.is_some() { IDCANCEL } else { IDCLOSE },
            callback: if shield { Some(show_shield) } else { None },
            width: 280,
            ..Config::default()
        };
        let mut selected = IDCANCEL;
        // SAFETY: the GUI manifest activates common controls v6. All strings,
        // the button and the writable result outlive the synchronous dialog.
        // The callback has no borrowed state. No optional outputs are used.
        let hr = unsafe { show(&config, &mut selected, ptr::null_mut(), ptr::null_mut()) };
        if hr < 0 { Err(hr) } else { Ok(button.is_some() && selected == ACTION_ID) }
    }
}

pub fn confirm(hwnd: Hwnd, title: &str, question: &str) -> bool {
    const MB_OKCANCEL: u32 = 0x0001;
    const MB_ICONWARNING: u32 = 0x0030;
    const MB_DEFBUTTON2: u32 = 0x0100;
    const IDOK: i32 = 1;
    let title = wide_with_nul(title);
    let question = wide_with_nul(question);
    // SAFETY: the string buffers outlive the modal call. Esc and the default
    // button cancel. The caller proceeds only on explicit OK.
    unsafe {
        MessageBoxW(hwnd.as_raw(), question.as_ptr(), title.as_ptr(), MB_OKCANCEL | MB_ICONWARNING | MB_DEFBUTTON2) == IDOK
    }
}

pub fn show_error(hwnd: Hwnd, title: &str, text: &str) {
    let title = wide_with_nul(title);
    let text = wide_with_nul(text);
    // SAFETY: the string buffers outlive the modal call.
    unsafe { MessageBoxW(hwnd.as_raw(), text.as_ptr(), title.as_ptr(), 0x10) };
}

#[cfg(feature = "gui")]
pub fn show_information(hwnd: Hwnd, title: &str, text: &str) {
    let title = wide_with_nul(title);
    let text = wide_with_nul(text);
    // SAFETY: the string buffers outlive the modal call.
    unsafe { MessageBoxW(hwnd.as_raw(), text.as_ptr(), title.as_ptr(), 0x40) };
}

pub fn set_topmost(hwnd: Hwnd, enabled: bool) -> Result<(), Win32Error> {
    let insert_after = if enabled { -1_isize } else { -2_isize } as HwndRaw;
    // SAFETY: SetWindowPos accepts the HWND_TOPMOST/HWND_NOTOPMOST pseudo-handles.
    if unsafe { SetWindowPos(hwnd.as_raw(), insert_after, 0, 0, 0, 0, 0x13) } == 0 {
        return Err(last_error());
    }
    Ok(())
}

pub fn is_minimized(hwnd: Hwnd) -> bool {
    // SAFETY: IsIconic takes a handle by value.
    unsafe { IsIconic(hwnd.as_raw()) != 0 }
}

pub fn enable_control(hwnd: Hwnd, enabled: bool) {
    // SAFETY: EnableWindow takes an HWND and BOOL by value.
    unsafe { EnableWindow(hwnd.as_raw(), i32::from(enabled)) };
}

pub fn monitor_work_area(hwnd: Hwnd) -> Result<Rect, Win32Error> {
    // SAFETY: MonitorFromWindow takes a window and returns the nearest monitor.
    monitor_work_area_of(unsafe { MonitorFromWindow(hwnd.as_raw(), 2) })
}

#[cfg(feature = "gui")]
pub(crate) fn work_area_for_rect(rect: &Rect) -> Result<Rect, Win32Error> {
    // SAFETY: MonitorFromRect reads a live RECT and returns the nearest monitor.
    monitor_work_area_of(unsafe { MonitorFromRect(rect, 2) })
}

fn monitor_work_area_of(monitor: *mut c_void) -> Result<Rect, Win32Error> {
    let mut info = MonitorInfo {
        size: size_of::<MonitorInfo>() as u32, monitor: Rect::default(),
        work_area: Rect::default(), flags: 0,
    };
    // SAFETY: the monitor is from Win32; the buffer is the exact MONITORINFO size.
    if monitor.is_null() || unsafe { GetMonitorInfoW(monitor, &mut info) } == 0 {
        return Err(last_error());
    }
    Ok(info.work_area)
}

/// # Safety
/// Called only for WM_GETMINMAXINFO in the receiving window procedure.
#[cfg(feature = "gui")]
pub(crate) unsafe fn set_minimum_track_size(lparam: Lparam, width: i32, height: i32) {
    // SAFETY: the caller passes the live, writable MINMAXINFO from Windows.
    if let Some(info) = unsafe { (lparam as *mut MinMaxInfo).as_mut() } {
        info.min_track.x = info.min_track.x.max(width);
        info.min_track.y = info.min_track.y.max(height);
    }
}

pub fn set_dark_caption(hwnd: Hwnd, dark: bool) {
    let dark = i32::from(dark);
    // SAFETY: DWMWA_USE_IMMERSIVE_DARK_MODE expects a pointer to a BOOL.
    unsafe { DwmSetWindowAttribute(hwnd.as_raw(), 20, (&dark as *const i32).cast(), 4) };
}

#[repr(C)]
#[cfg(feature = "gui")]
struct HighContrast {
    size: u32,
    flags: u32,
    scheme: *mut u16,
}

#[cfg(feature = "gui")]
pub(crate) fn high_contrast_enabled() -> bool {
    let mut contrast = HighContrast {
        size: size_of::<HighContrast>() as u32,
        flags: 0,
        scheme: ptr::null_mut(),
    };
    // SAFETY: SPI_GETHIGHCONTRAST receives a writable HIGHCONTRASTW.
    let loaded = unsafe {
        SystemParametersInfoW(0x0042, contrast.size, (&mut contrast as *mut HighContrast).cast(), 0)
    };
    loaded != 0 && contrast.flags & 1 != 0
}

#[cfg(feature = "gui")]
pub(crate) fn system_color(index: i32) -> ColorRef {
    // SAFETY: GetSysColor accepts a color index by value.
    unsafe { GetSysColor(index) }
}

#[cfg(feature = "gui")]
pub(crate) fn repaint_controls(hwnd: Hwnd) {
    const FLAGS: u32 = 0x0085; // RDW_INVALIDATE | RDW_ERASE | RDW_ALLCHILDREN
    // SAFETY: a null update rectangle and region select the entire window.
    unsafe { RedrawWindow(hwnd.as_raw(), ptr::null(), ptr::null_mut(), FLAGS) };
}

/// Schedule a small background decoration for repaint without invalidating
/// the surrounding controls or forcing a synchronous WM_PAINT.
#[cfg(feature = "gui")]
pub(crate) fn repaint_decoration(hwnd: Hwnd, area: &Rect) {
    // SAFETY: the live rectangle is in client coordinates, no HRGN is used.
    unsafe { RedrawWindow(hwnd.as_raw(), area, ptr::null_mut(), 0x0045) }; // INVALIDATE | ERASE | NOCHILDREN
}

/// Paint a solid rectangle in a DC supplied by the owning window's procedure.
#[cfg(feature = "gui")]
pub(crate) fn fill_color(dc: Hdc, rect: &Rect, color: ColorRef) {
    // SAFETY: dc is live during the paint message. DC_BRUSH is a shared stock
    // handle, and changing its color only affects the supplying DC.
    unsafe {
        let brush = GetStockObject(DC_BRUSH);
        SetDCBrushColor(dc, color);
        FillRect(dc, rect, brush);
    }
}

/// Draw using shared GDI objects. The caller retains its original DC state,
/// including the selected pen, brush and both stock-object colors.
#[cfg(feature = "gui")]
pub(crate) fn round_panel(dc: Hdc, rect: &Rect, radius: i32, fill: ColorRef, outline: ColorRef) {
    if rect.right <= rect.left || rect.bottom <= rect.top {
        return;
    }
    // SAFETY: dc is live during the paint message. SaveDC/RestoreDC brackets
    // all changes and stock objects must never be deleted by the caller.
    unsafe {
        let saved = SaveDC(dc);
        if saved == 0 {
            return;
        }
        SelectObject(dc, GetStockObject(DC_BRUSH));
        SelectObject(dc, GetStockObject(DC_PEN));
        SetDCBrushColor(dc, fill);
        SetDCPenColor(dc, outline);
        let diameter = 2 * radius;
        RoundRect(dc, rect.left, rect.top, rect.right, rect.bottom, diameter, diameter);
        RestoreDC(dc, saved);
    }
}

#[cfg(feature = "gui")]
pub(crate) fn static_colors(dc: Hdc, foreground: ColorRef, background: ColorRef) -> Lresult {
    // SAFETY: dc is the live WM_CTLCOLORSTATIC DC. Windows paints synchronously
    // using the stock brush, which belongs to Windows for its entire lifetime.
    unsafe {
        SetTextColor(dc, foreground);
        SetBkColor(dc, background);
        SetDCBrushColor(dc, background);
        GetStockObject(DC_BRUSH) as Lresult
    }
}

#[cfg(feature = "gui")]
pub(crate) fn window_static_colors(wparam: Wparam) -> Lresult {
    static_colors(wparam as Hdc, system_color(8), system_color(5))
}

pub fn set_rtl_layout(hwnd: Hwnd, rtl: bool) {
    const GWL_EXSTYLE: i32 = -20;
    const RTL_STYLE: i32 = 0x0040_2000; // WS_EX_LAYOUTRTL | WS_EX_RTLREADING
    // SAFETY: the style is a 32-bit value even on 64-bit Windows.
    let style = unsafe { GetWindowLongW(hwnd.as_raw(), GWL_EXSTYLE) };
    let wanted = if rtl { style | RTL_STYLE } else { style & !RTL_STYLE };
    if wanted != style {
        // SAFETY: styles and flags are values, the HWND belongs to the UI thread.
        unsafe {
            SetWindowLongW(hwnd.as_raw(), GWL_EXSTYLE, wanted);
            SetWindowPos(hwnd.as_raw(), ptr::null_mut(), 0, 0, 0, 0, 0x37);
        }
    }
}

/// Posts `WM_QUIT` to the calling thread's queue (`PostQuitMessage`).
///
/// Typically called from `WM_DESTROY` in the host's `WndProc`. Must be called
/// on the thread that runs [`run_message_loop`].
#[inline]
pub fn post_quit_message(exit_code: i32) {
    // SAFETY: PostQuitMessage has no pointer arguments and no failure mode.
    unsafe { PostQuitMessage(exit_code) };
}

/// `GetModuleHandleW(NULL)` — the module handle for this executable.
///
/// Used as the `HINSTANCE` for [`WindowClass::register`] and as the instance
/// passed to `CreateWindowExW` by [`create_hidden_window`].
pub fn module_handle() -> Result<Hinstance, Win32Error> {
    // SAFETY: a null lpModuleName asks for the module that created the process;
    // the function returns a borrowed handle (never to be closed).
    let module = unsafe { GetModuleHandleW(ptr::null()) };
    if module.is_null() {
        return Err(last_error());
    }
    Ok(module)
}

// ---------------------------------------------------------------------------
// Message constants (winuser.h)
// ---------------------------------------------------------------------------

/// `WM_NULL`
pub const WM_NULL: u32 = 0x0000;
/// `WM_CREATE`
pub const WM_CREATE: u32 = 0x0001;
/// `WM_DESTROY`
pub const WM_DESTROY: u32 = 0x0002;
/// `WM_SIZE`
pub const WM_SIZE: u32 = 0x0005;
/// `WM_CLOSE`
pub const WM_CLOSE: u32 = 0x0010;
/// `WM_QUIT`
pub const WM_QUIT: u32 = 0x0012;
/// `WM_SETTINGCHANGE` (`WM_WININICHANGE`)
pub const WM_SETTINGCHANGE: u32 = 0x001A;
/// `WM_SETFONT`: applies an `HFONT` to a control; `lParam` nonzero asks for
/// an immediate redraw.
pub const WM_SETFONT: u32 = 0x0030;
/// `WM_CONTEXTMENU`
pub const WM_CONTEXTMENU: u32 = 0x007B;
/// `WM_NOTIFY`: a child control notifies its parent (the settings tab control
/// sends `TCN_SELCHANGE` here).
pub const WM_NOTIFY: u32 = 0x004E;
/// `WM_COMMAND`
pub const WM_COMMAND: u32 = 0x0111;
/// `WM_COMMAND` under the G2.0 host name: the message Windows posts to the
/// owner window when an item of the popup menu built by [`show_tray_menu`] is
/// chosen. The low word of `wParam` is [`TrayCommand::id`].
pub const WM_CMD: u32 = WM_COMMAND;
/// `WM_TIMER`
pub const WM_TIMER: u32 = 0x0113;
/// `WM_POWERBROADCAST`
pub const WM_POWERBROADCAST: u32 = 0x0218;
/// `WM_DPICHANGED`
pub const WM_DPICHANGED: u32 = 0x02E0;
/// `WM_HOTKEY`
pub const WM_HOTKEY: u32 = 0x0312;
/// `WM_THEMECHANGED`
pub const WM_THEMECHANGED: u32 = 0x031A;
/// `WM_USER`
pub const WM_USER: u32 = 0x0400;
/// `WM_APP` (application-private messages start here)
pub const WM_APP: u32 = 0x8000;

// ---------------------------------------------------------------------------
// Hotkeys
// ---------------------------------------------------------------------------

/// `MOD_*` modifier bits for [`Window::register_hot_key`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HotKeyModifiers(u32);

impl HotKeyModifiers {
    /// `MOD_ALT`
    pub const ALT: Self = Self(0x0001);
    /// `MOD_CONTROL`
    pub const CONTROL: Self = Self(0x0002);
    /// `MOD_SHIFT`
    pub const SHIFT: Self = Self(0x0004);
    /// `MOD_WIN`
    pub const WIN: Self = Self(0x0008);
    /// `MOD_NOREPEAT` (Windows 7+): hold the key without generating repeats.
    pub const NOREPEAT: Self = Self(0x4000);

    /// The raw `fsModifiers` bit mask.
    #[inline]
    pub const fn bits(self) -> u32 {
        self.0
    }
}

impl std::ops::BitOr for HotKeyModifiers {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}

// ---------------------------------------------------------------------------
// Tray context menu (CreatePopupMenu / AppendMenuW / TrackPopupMenu)
// ---------------------------------------------------------------------------

// `TrackPopupMenu` flags (winuser.h). `TPM_LEFTALIGN`, `TPM_TOPALIGN` and
// `TPM_LEFTBUTTON` are zero by definition; they are listed for completeness.
/// `TPM_LEFTBUTTON` (0): the left mouse button also selects items.
pub const TPM_LEFTBUTTON: u32 = 0x0000;
/// `TPM_RIGHTBUTTON` (0x0002): the right mouse button selects items.
pub const TPM_RIGHTBUTTON: u32 = 0x0002;
/// `TPM_LEFTALIGN` (0): left-align the menu at the requested x coordinate.
pub const TPM_LEFTALIGN: u32 = 0x0000;
/// `TPM_CENTERALIGN` (0x0004): centre the menu at x.
pub const TPM_CENTERALIGN: u32 = 0x0004;
/// `TPM_RIGHTALIGN` (0x0008): right-align the menu at x.
pub const TPM_RIGHTALIGN: u32 = 0x0008;
/// `TPM_TOPALIGN` (0): top-align the menu at y.
pub const TPM_TOPALIGN: u32 = 0x0000;
/// `TPM_VCENTERALIGN` (0x0010): centre the menu vertically at y.
pub const TPM_VCENTERALIGN: u32 = 0x0010;
/// `TPM_BOTTOMALIGN` (0x0020): bottom-align the menu at y.
pub const TPM_BOTTOMALIGN: u32 = 0x0020;
/// `TPM_NONOTIFY` (0x0080): do not post `WM_COMMAND` on selection.
pub const TPM_NONOTIFY: u32 = 0x0080;
/// `TPM_RETURNCMD` (0x0100): return the chosen command id instead of posting.
pub const TPM_RETURNCMD: u32 = 0x0100;

/// `MF_STRING`: the menu item is a text item.
pub const MF_STRING: u32 = 0x0000;
const MF_GRAYED: u32 = 0x0001;
const MF_CHECKED: u32 = 0x0008;
const MF_POPUP: u32 = 0x0010;
/// `MF_SEPARATOR`: insert a separator line (id and text are ignored).
pub const MF_SEPARATOR: u32 = 0x0800;

/// Fixed flags of [`PopupMenu::track_popup`] / [`show_tray_menu`]:
/// both mouse buttons select; `WM_COMMAND` is posted to the owner window
/// (no `TPM_RETURNCMD`, no `TPM_NONOTIFY`); the menu is aligned top-left at
/// the cursor, the classic notification-area menu placement.
const TRAY_MENU_FLAGS: u32 = TPM_LEFTBUTTON | TPM_RIGHTBUTTON;

/// C `IDM_TRAY_SHOW` from `src/resource.h`: show the main window.
pub const TRAY_CMD_SHOW: u32 = 164;
/// C `IDM_TRAY_CLEAN` from `src/resource.h`: the "Clean" tray command.
pub const TRAY_CMD_CLEAN: u32 = 165;
/// C `IDM_SETTINGS` from `src/resource.h`: the "Settings" tray command.
pub const TRAY_CMD_SETTINGS: u32 = 152;
/// C `IDM_TRAY_EXIT` from `src/resource.h`: the "Exit" tray command.
pub const TRAY_CMD_EXIT: u32 = 171;

/// The commands of the G2.0 tray menu.
///
/// The numeric ids match the C resource ids (`IDM_TRAY_SHOW` = 164,
/// `IDM_TRAY_CLEAN` = 165, `IDM_TRAY_EXIT` = 171) so a log or test can talk
/// about the same commands.
/// Windows posts them to the owner of the popup menu as `WM_COMMAND`
/// ([`WM_CMD`]): `wParam & 0xFFFF` is [`TrayCommand::id`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayCommand {
    /// "Показать окно" — show (or foreground) the main window.
    ShowWindow,
    /// "Настройки" — open/show the read-only settings scaffold.
    Settings,
    /// "Очистить" — request one manual cleanup.
    Clean,
    /// "Выход" — destroy the window and leave the message loop.
    Exit,
}

impl TrayCommand {
    /// The numeric command id placed in the menu and returned in `WM_COMMAND`.
    #[must_use]
    pub const fn id(self) -> u32 {
        match self {
            Self::ShowWindow => TRAY_CMD_SHOW,
            Self::Settings => TRAY_CMD_SETTINGS,
            Self::Clean => TRAY_CMD_CLEAN,
            Self::Exit => TRAY_CMD_EXIT,
        }
    }

    /// Maps a `WM_COMMAND` id back to one of the G2.0 tray commands.
    #[must_use]
    pub const fn from_id(id: u32) -> Option<Self> {
        match id {
            TRAY_CMD_SHOW => Some(Self::ShowWindow),
            TRAY_CMD_SETTINGS => Some(Self::Settings),
            TRAY_CMD_CLEAN => Some(Self::Clean),
            TRAY_CMD_EXIT => Some(Self::Exit),
            _ => None,
        }
    }

    /// The G2.0 menu text. The G2.0 slice has no localisation yet; a later
    /// host can pass `.lng` strings to [`show_tray_menu_with_labels`] instead.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::ShowWindow => "Показать окно",
            Self::Settings => "Настройки",
            Self::Clean => "Очистить",
            Self::Exit => "Выход",
        }
    }
}

/// An owned popup menu (`HMENU`); `DestroyMenu` is called on drop.
///
/// The menu is built programmatically (the G2.0 slice embeds no `.rc` menu).
/// It must be used on the UI thread; `!Send` is enforced with `PhantomData`.
#[derive(Debug)]
pub struct PopupMenu {
    handle: Hmenu,
    _not_send: PhantomData<*mut ()>,
}

impl PopupMenu {
    /// Creates an empty popup menu (`CreatePopupMenu`).
    pub fn new() -> Result<Self, Win32Error> {
        // SAFETY: no arguments; a null result is reported as a Win32 error.
        let handle = unsafe { CreatePopupMenu() };
        if handle.is_null() {
            return Err(last_error());
        }
        Ok(Self { handle, _not_send: PhantomData })
    }

    /// The borrowed raw `HMENU`.
    #[must_use]
    pub const fn raw(&self) -> Hmenu {
        self.handle
    }

    #[cfg(all(test, feature = "gui"))]
    pub fn item_state_at(&self, path: &[i32]) -> Option<(u32, bool, bool)> {
        let (&item, parents) = path.split_last()?;
        let mut menu = self.handle;
        // SAFETY: this menu owns the descendants for the entire query. The
        // native functions reject invalid positions without taking ownership.
        unsafe {
            for &parent in parents {
                menu = GetSubMenu(menu, parent);
                if menu.is_null() {
                    return None;
                }
            }
            let state = GetMenuState(menu, item as u32, 0x0400); // MF_BYPOSITION
            (state != u32::MAX).then(|| (
                GetMenuItemID(menu, item),
                state & MF_CHECKED != 0,
                state & (MF_GRAYED | 0x0002) == 0, // MF_DISABLED
            ))
        }
    }

    /// Appends a text item (`AppendMenuW` with `MF_STRING`).
    ///
    /// `id == 0` and an empty label are rejected with
    /// `ERROR_INVALID_PARAMETER`: zero ids make a menu command indistinguishable
    /// from "no command" and an empty label is never wanted here. The id is
    /// expected to be one of the [`TrayCommand`] ids.
    pub fn append_item(&mut self, id: u32, text: &str) -> Result<(), Win32Error> {
        self.append_item_state(id, text, false, true)
    }

    /// Appends a native text item with its initial check and enabled state.
    pub fn append_item_state(
        &mut self,
        id: u32,
        text: &str,
        checked: bool,
        enabled: bool,
    ) -> Result<(), Win32Error> {
        if id == 0 || id > u16::MAX as u32 {
            return Err(invalid_parameter());
        }
        let mut flags = MF_STRING;
        if checked {
            flags |= MF_CHECKED;
        }
        if !enabled {
            flags |= MF_GRAYED;
        }
        self.append_text(flags, id as usize, text)
    }

    /// On success Windows owns the child through this menu and destroys it
    /// recursively. On failure the child still drops independently.
    pub fn append_submenu(&mut self, child: PopupMenu, text: &str) -> Result<(), Win32Error> {
        self.append_text(MF_POPUP, child.handle as usize, text)?;
        std::mem::forget(child);
        Ok(())
    }

    fn append_text(&mut self, flags: u32, item: usize, text: &str) -> Result<(), Win32Error> {
        if text.is_empty() || text.contains('\0') {
            return Err(invalid_parameter());
        }
        let text = wide_with_nul(text);
        // SAFETY: `self.handle` is a live HMENU owned by this value; `text` is
        // live for the call. For MF_POPUP, the caller owns the child until
        // Windows successfully attaches it to this menu.
        let ok = unsafe { AppendMenuW(self.handle, flags, item, text.as_ptr()) };
        if ok == 0 {
            return Err(last_error());
        }
        Ok(())
    }

    /// Appends a separator line (`AppendMenuW` with `MF_SEPARATOR`).
    pub fn append_separator(&mut self) -> Result<(), Win32Error> {
        // SAFETY: live HMENU own; MF_SEPARATOR ignores the id and text pointer.
        let ok = unsafe { AppendMenuW(self.handle, MF_SEPARATOR, 0, ptr::null()) };
        if ok == 0 {
            return Err(last_error());
        }
        Ok(())
    }

    /// Shows this menu with the notification-area foreground/dismissal rules.
    pub fn track_tray_popup(&self, hwnd: Hwnd, position: Option<Point>) -> Result<(), Win32Error> {
        let position = match position {
            Some(position) => position,
            None => get_cursor_pos()?,
        };
        let _ = set_foreground_window(hwnd);
        let result = self.track_popup(hwnd, position.x, position.y);
        let _ = post_message(hwnd, WM_NULL, 0, 0);
        result
    }

    /// Shows the popup menu at screen coordinates `(x, y)` (`TrackPopupMenu`).
    ///
    /// Uses [`TRAY_MENU_FLAGS`]: both mouse buttons select, and Windows posts
    /// `WM_COMMAND` ([`WM_CMD`]) to `hwnd` after the call returns. This
    /// function blocks until the menu closes, so call it on the UI thread
    /// from the `WM_CONTEXTMENU` handler. The coordinate is usually the
    /// cursor position returned by [`get_cursor_pos`]; for the "keyboard
    /// context menu" message Windows also passes screen coordinates in
    /// `wParam`/`lParam`, but the notification-area icon sends a mouse-driven
    /// `WM_CONTEXTMENU`, so the cursor position is the C-compatible choice.
    ///
    /// The menu must outlive the call (it does: `&self`). `Drop` destroys it
    /// after `TrackPopupMenu` returned, which is safe.
    pub fn track_popup(&self, hwnd: Hwnd, x: i32, y: i32) -> Result<(), Win32Error> {
        if hwnd.is_null() {
            return Err(invalid_parameter());
        }
        // SAFETY: `self.handle` is a live popup menu; `hwnd` is a plain value
        // (TrackPopupMenu reports an invalid window by failing); `prcRect` is
        // optional and deliberately NULL as in the C routine helper.
        let ok = unsafe {
            TrackPopupMenu(
                self.handle,
                TRAY_MENU_FLAGS,
                x,
                y,
                0,
                hwnd.as_raw(),
                ptr::null(),
            )
        };
        if ok == 0 {
            return Err(last_error());
        }
        Ok(())
    }
}

impl Drop for PopupMenu {
    fn drop(&mut self) {
        // SAFETY: we own this non-null HMENU and destroy it exactly once.
        // DestroyMenu fails only for an invalid handle, which cannot happen
        // here; the return value has nothing to report through `Drop`.
        unsafe {
            DestroyMenu(self.handle);
        }
    }
}

/// Reads the cursor position in screen coordinates (`GetCursorPos`).
pub fn get_cursor_pos() -> Result<Point, Win32Error> {
    let mut point = Point::default();
    // SAFETY: `point` is a live writable POINT for the duration of the call.
    let ok = unsafe { GetCursorPos(&mut point) };
    if ok == 0 {
        return Err(last_error());
    }
    Ok(point)
}

/// Brings `hwnd` to the foreground (`SetForegroundWindow`).
///
/// Returns the Win32 error when the call reports failure. A tray menu still
/// works if this fails (Windows may refuse a foreground change from a
/// background process), so [`show_tray_menu`] treats it as best-effort.
pub fn set_foreground_window(hwnd: Hwnd) -> Result<(), Win32Error> {
    if hwnd.is_null() {
        return Err(invalid_parameter());
    }
    // SAFETY: `hwnd` is a plain handle value; the call has no pointers.
    let ok = unsafe { SetForegroundWindow(hwnd.as_raw()) };
    if ok == 0 {
        return Err(last_error());
    }
    Ok(())
}

/// Opens the fixed upstream project URL in the default browser.
pub fn open_project_website(hwnd: Hwnd) -> Result<(), String> {
    const SW_SHOWNORMAL: i32 = 1;
    let url = wide_with_nul("https://github.com/henrypp/memreduct");
    // SAFETY: url is NUL-terminated and lives through the call; null optional
    // parameters select the default verb with no arguments or working directory.
    let result = unsafe {
        ShellExecuteW(
            hwnd.as_raw(),
            ptr::null(),
            url.as_ptr(),
            ptr::null(),
            ptr::null(),
            SW_SHOWNORMAL,
        )
    } as isize;
    if result <= 32 {
        return Err(format!("Cannot open the project website (ShellExecuteW: {result})."));
    }
    Ok(())
}

/// Shows the G2.0 tray menu ("Показать окно" / "Настройки" / "Очистить" / "Выход") at the
/// current cursor position and returns after the menu closes.
///
/// Steps mirror the C tray-menu path (`src/main.c` `WM_CONTEXTMENU`):
/// `GetCursorPos` → best-effort `SetForegroundWindow(hwnd)` →
/// `TrackPopupMenu` → `PostMessageW(hwnd, WM_NULL, 0, 0)` (the documented
/// notification-area menu idiom that lets Windows dismiss the menu correctly
/// when the user clicks elsewhere).
///
/// The chosen command is **not** returned; Windows posts `WM_COMMAND`
/// ([`WM_CMD`]) to `hwnd` with the low word of `wParam` equal to
/// [`TrayCommand::id`]. Decode it with
/// `TrayCommand::from_id((wparam & 0xFFFF) as u32)`.
///
/// Must be called on the UI thread, normally from the `WM_CONTEXTMENU` arm.
/// The function blocks in the modal menu loop until the user chooses, presses
/// Escape, or clicks outside. Errors from creating/filling the menu, reading
/// the cursor and `TrackPopupMenu` are returned; failure of
/// `SetForegroundWindow` or the final `PostMessageW(WM_NULL)` is ignored (the
/// menu has already been shown / the command has already been posted).
pub fn show_tray_menu(hwnd: Hwnd) -> Result<(), Win32Error> {
    show_tray_menu_with_labels(
        hwnd,
        TrayCommand::ShowWindow.label(),
        TrayCommand::Settings.label(),
        TrayCommand::Clean.label(),
        TrayCommand::Exit.label(),
    )
}

/// Same as [`show_tray_menu`], with caller-supplied item texts — the hook for
/// localised labels once G2 gains `.lng` support. All labels must be non-empty.
pub fn show_tray_menu_with_labels(
    hwnd: Hwnd,
    show_label: &str,
    settings_label: &str,
    clean_label: &str,
    exit_label: &str,
) -> Result<(), Win32Error> {
    if hwnd.is_null()
        || show_label.is_empty()
        || settings_label.is_empty()
        || clean_label.is_empty()
        || exit_label.is_empty()
    {
        return Err(invalid_parameter());
    }
    let mut menu = PopupMenu::new()?;
    menu.append_item(TrayCommand::ShowWindow.id(), show_label)?;
    menu.append_separator()?;
    menu.append_item(TrayCommand::Settings.id(), settings_label)?;
    menu.append_item(TrayCommand::Clean.id(), clean_label)?;
    menu.append_item(TrayCommand::Exit.id(), exit_label)?;
    menu.track_tray_popup(hwnd, None)
}

// ---------------------------------------------------------------------------
// Notification-area icon (NOTIFYICONDATAW / Shell_NotifyIconW)
// ---------------------------------------------------------------------------

/// `GUID` from the Windows SDK (16 bytes).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Guid {
    pub data1: u32,      // DWORD Data1
    pub data2: u16,      // WORD Data2
    pub data3: u16,      // WORD Data3
    pub data4: [u8; 8],  // BYTE Data4[8]
}

impl Guid {
    /// Builds a `GUID` from its four SDK fields.
    #[inline]
    pub const fn from_parts(data1: u32, data2: u16, data3: u16, data4: [u8; 8]) -> Self {
        Self {
            data1,
            data2,
            data3,
            data4,
        }
    }
}

/// `NOTIFYICONDATAW` from `shellapi.h` (976 bytes on 64-bit Windows).
///
/// The C structure has two version-gated parts: `guidItem` (Windows XP+) and
/// `hBalloonIcon` (Windows Vista+). The struct below is the full Vista+ shape;
/// [`notify_icon_data_size_for`] selects the `cbSize` that matches the
/// operating system that is running, and [`NotifyIconDataW::new`] uses it.
///
/// The anonymous C union `{ UINT uTimeout; UINT uVersion; }` is represented by
/// a single `u_version` field at the same offset; when sending
/// `NIM_SETVERSION` it carries the version, otherwise it is the balloon
/// timeout.
///
/// All fields are public to mirror the ABI (and for layout checks), but the
/// intended construction path is [`NotifyIconDataW::new`] plus the
/// `with_*` builder methods: they set `cb_size`, zero the buffers and add the
/// matching `NIF_*` flag for each field.
#[repr(C)]
pub struct NotifyIconDataW {
    pub cb_size: u32,               // DWORD cbSize
    pub h_wnd: Hwnd,                // HWND hWnd
    pub u_id: u32,                  // UINT uID
    pub u_flags: u32,               // UINT uFlags
    pub u_callback_message: u32,    // UINT uCallbackMessage
    pub h_icon: Hicon,              // HICON hIcon
    pub sz_tip: [u16; 128],         // WCHAR szTip[128]
    pub dw_state: u32,              // DWORD dwState
    pub dw_state_mask: u32,         // DWORD dwStateMask
    pub sz_info: [u16; 256],        // WCHAR szInfo[256]
    pub u_version: u32,             // union { UINT uTimeout; UINT uVersion; }
    pub sz_info_title: [u16; 64],   // WCHAR szInfoTitle[64]
    pub dw_info_flags: u32,         // DWORD dwInfoFlags
    pub guid_item: Guid,            // GUID guidItem
    pub h_balloon_icon: Hicon,      // HICON hBalloonIcon
}

/// `NOTIFYICONDATAW_V1_SIZE`: the pre-Windows-2000 shape, through `szTip[64]`.
pub const NOTIFYICONDATAW_V1_SIZE: u32 =
    (offset_of!(NotifyIconDataW, sz_tip) + 64 * size_of::<u16>()) as u32;
/// `NOTIFYICONDATAW_V2_SIZE`: Windows 2000 shape, through `dwInfoFlags`
/// (`offsetof(guidItem)`).
pub const NOTIFYICONDATAW_V2_SIZE: u32 = offset_of!(NotifyIconDataW, guid_item) as u32;
/// `NOTIFYICONDATAW_V3_SIZE`: Windows XP/Vista-generation shape with `guidItem`
/// (`offsetof(hBalloonIcon)`).
pub const NOTIFYICONDATAW_V3_SIZE: u32 = offset_of!(NotifyIconDataW, h_balloon_icon) as u32;
/// `sizeof(NOTIFYICONDATAW)` in the current SDK: the full Vista+ shape.
pub const NOTIFYICONDATAW_SIZE: u32 = size_of::<NotifyIconDataW>() as u32;

/// `NIF_MESSAGE`: `uCallbackMessage` carries a tray callback message.
pub const NIF_MESSAGE: u32 = 0x0001;
/// `NIF_ICON`: `hIcon` is valid.
pub const NIF_ICON: u32 = 0x0002;
/// `NIF_TIP`: `szTip` is valid.
pub const NIF_TIP: u32 = 0x0004;
/// `NIF_STATE`: `dwState`/`dwStateMask` are valid.
pub const NIF_STATE: u32 = 0x0008;
/// `NIF_INFO`: balloon notification fields are valid.
pub const NIF_INFO: u32 = 0x0010;
/// `NIF_GUID`: identify the icon by `guidItem` instead of `uID` (Windows 7+).
pub const NIF_GUID: u32 = 0x0020;
/// `NIF_REALTIME`: do not queue the balloon if it cannot be shown immediately.
pub const NIF_REALTIME: u32 = 0x0040;
/// `NIF_SHOWTIP`: the standard tooltip is shown for a version-4 icon (Vista+).
pub const NIF_SHOWTIP: u32 = 0x0080;
/// `NIS_HIDDEN`: the icon is hidden (`dwState`/`dwStateMask` value).
pub const NIS_HIDDEN: u32 = 0x0001;
/// `NOTIFYICON_VERSION_4`: modern callback semantics (`NIN_SELECT`, etc.).
pub const NOTIFYICON_VERSION_4: u32 = 4;

/// The `Shell_NotifyIconW` operation (`dwMessage`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotifyIconAction {
    /// `NIM_ADD` (0)
    Add,
    /// `NIM_MODIFY` (1)
    Modify,
    /// `NIM_DELETE` (2)
    Delete,
    /// `NIM_SETVERSION` (4)
    SetVersion,
}

impl NotifyIconAction {
    /// The raw `NIM_*` value.
    #[inline]
    pub const fn raw(self) -> u32 {
        match self {
            Self::Add => 0,
            Self::Modify => 1,
            Self::Delete => 2,
            Self::SetVersion => 4,
        }
    }
}

/// `cbSize` that matches the `NOTIFYICONDATAW` shape of the given OS version:
/// 168 on pre-2000 systems, 952 on Windows 2000, 968 on XP/2003, and the full
/// 976 bytes on Vista and later.
///
/// The G2 targets (Windows 10/11) always use the full structure. The pure
/// mapping is kept so the version-dependent layout is explicit and testable;
/// it mirrors the field gates in `shellapi.h` (`guidItem` since XP,
/// `hBalloonIcon` since Vista).
pub const fn notify_icon_data_size_for(major: u32, minor: u32) -> u32 {
    if major >= 6 {
        NOTIFYICONDATAW_SIZE
    } else if major == 5 {
        if minor >= 1 {
            NOTIFYICONDATAW_V3_SIZE
        } else {
            NOTIFYICONDATAW_V2_SIZE
        }
    } else {
        NOTIFYICONDATAW_V1_SIZE
    }
}

/// `cbSize` for the OS this process runs on, cached for the process lifetime.
///
/// Uses [`windows_version`] (the same `RtlGetVersion` source as the G1 gates).
/// If the version query fails, the full current-SDK size is assumed: all G2
/// targets are Vista+ and a conservative smaller size would truncate fields.
pub fn notify_icon_data_size() -> u32 {
    static SIZE: OnceLock<u32> = OnceLock::new();
    *SIZE.get_or_init(|| match windows_version() {
        Ok(WindowsVersion { major, minor, .. }) => notify_icon_data_size_for(major, minor),
        Err(_) => NOTIFYICONDATAW_SIZE,
    })
}

impl NotifyIconDataW {
    /// Zero-initialised `NOTIFYICONDATAW` for the given window and icon id,
    /// with `cbSize` set for this OS.
    ///
    /// `uFlags` is zero: use the `with_*` methods to fill fields and set the
    /// corresponding flags. `uID` is ignored by the shell when [`NIF_GUID`] is
    /// set with [`NotifyIconDataW::with_guid`].
    pub fn new(hwnd: Hwnd, id: u32) -> Self {
        Self {
            cb_size: notify_icon_data_size(),
            h_wnd: hwnd,
            u_id: id,
            u_flags: 0,
            u_callback_message: 0,
            h_icon: ptr::null_mut(),
            sz_tip: [0; 128],
            dw_state: 0,
            dw_state_mask: 0,
            sz_info: [0; 256],
            u_version: 0,
            sz_info_title: [0; 64],
            dw_info_flags: 0,
            guid_item: Guid::default(),
            h_balloon_icon: ptr::null_mut(),
        }
    }

    /// Sets `uCallbackMessage` and adds `NIF_MESSAGE`.
    pub fn with_callback_message(mut self, message: u32) -> Self {
        self.u_callback_message = message;
        self.u_flags |= NIF_MESSAGE;
        self
    }

    /// Sets a borrowed `HICON` (from [`Icon::raw`]) and adds `NIF_ICON`.
    ///
    /// The shell does not take ownership of the icon: keep the [`Icon`] alive
    /// and destroy it only after the shell accepted a later add/modify (see the
    /// icon cache rules of §2).
    pub fn with_icon(mut self, icon: &Icon) -> Self {
        self.h_icon = icon.raw();
        self.u_flags |= NIF_ICON;
        self
    }

    /// Copies `tooltip` into `szTip` (NUL-terminated, at most 127 UTF-16 code
    /// units without splitting a surrogate pair) and adds `NIF_TIP | NIF_SHOWTIP`.
    pub fn with_tooltip(mut self, tooltip: &str) -> Self {
        write_utf16_z(&mut self.sz_tip, tooltip.encode_utf16());
        self.u_flags |= NIF_TIP | NIF_SHOWTIP;
        self
    }

    /// UTF-16 variant of [`NotifyIconDataW::with_tooltip`], for the
    /// `&[u16]` payload produced by the pure `g2_icon` model.
    ///
    /// The same 127-unit limit and surrogate-safe truncation as `with_tooltip`
    /// apply.
    pub fn with_tooltip_units(mut self, units: &[u16]) -> Self {
        write_utf16_z(&mut self.sz_tip, units.iter().copied());
        self.u_flags |= NIF_TIP | NIF_SHOWTIP;
        self
    }

    /// Sets `guidItem` and adds `NIF_GUID` (Windows 7+, used only for
    /// `NIM_ADD`/`NIM_MODIFY`/`NIM_DELETE`; the G2 tray GUID is not the C one).
    pub fn with_guid(mut self, guid: Guid) -> Self {
        self.guid_item = guid;
        self.u_flags |= NIF_GUID;
        self
    }

    /// Sets `uVersion` for `NIM_SETVERSION` (allowed values are `0`, `3` and
    /// `4`; use [`NOTIFYICON_VERSION_4`]) or the balloon timeout otherwise.
    pub fn with_version(mut self, version: u32) -> Self {
        self.u_version = version;
        self
    }

    pub fn with_balloon(mut self, title: &str, text: &str, warning: bool, sound: bool) -> Self {
        write_utf16_z(&mut self.sz_info_title, title.encode_utf16());
        write_utf16_z(&mut self.sz_info, text.encode_utf16());
        self.dw_info_flags = if warning { 2 } else { 1 };
        if !sound {
            self.dw_info_flags |= 0x10; // NIIF_NOSOUND
        }
        self.u_flags |= NIF_INFO;
        self
    }
}

impl fmt::Debug for NotifyIconDataW {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Do not dump the 448 WCHAR of text buffers.
        f.debug_struct("NotifyIconDataW")
            .field("cb_size", &self.cb_size)
            .field("h_wnd", &self.h_wnd)
            .field("u_id", &self.u_id)
            .field("u_flags", &self.u_flags)
            .field("u_callback_message", &self.u_callback_message)
            .field("h_icon", &self.h_icon)
            .field("guid_item", &self.guid_item)
            .field("u_version", &self.u_version)
            .finish_non_exhaustive()
    }
}

/// Copies UTF-16 code units into `dst` and NUL-terminates the result.
///
/// At most `dst.len() - 1` units are written. If the capacity ends in the
/// middle of a surrogate pair, the high surrogate is not written, so the
/// result is always valid UTF-16. An empty `dst` is left untouched.
fn write_utf16_z<I>(dst: &mut [u16], units: I)
where
    I: IntoIterator<Item = u16>,
{
    if dst.is_empty() {
        return;
    }
    let limit = dst.len() - 1;
    let mut written = 0;
    for unit in units {
        if written >= limit {
            break;
        }
        // Leave room for the whole surrogate pair, never just its high half.
        if written + 1 == limit && is_high_surrogate(unit) {
            break;
        }
        dst[written] = unit;
        written += 1;
    }
    dst[written] = 0;
    for slot in &mut dst[written + 1..] {
        *slot = 0;
    }
}

#[inline]
const fn is_high_surrogate(unit: u16) -> bool {
    unit >= 0xD800 && unit <= 0xDBFF
}

/// Calls `Shell_NotifyIconW` with a structure built by [`NotifyIconDataW`].
///
/// Returns the raw `Shell_NotifyIconW` boolean: `true` means the shell accepted
/// the operation. The G2 icon state machine (g2_icon) decides retries and when
/// the old icon may be destroyed — this wrapper performs no retry and does
/// not call `GetLastError` because the API's failure result is authoritative.
///
/// For `NIM_ADD`/`NIM_MODIFY`, `data` must carry `hwnd`, `uID` or `guidItem`,
/// a callback message (version 4), the icon, the tooltip flags and, for
/// version 4, `uVersion = NOTIFYICON_VERSION_4` (use `with_version` and send
/// `NotifyIconAction::SetVersion` once after a successful add, as the C
/// `_r_tray_create` does).
pub fn shell_notify_icon(action: NotifyIconAction, data: &NotifyIconDataW) -> bool {
    // SAFETY: `data` is a fully initialised repr(C) NOTIFYICONDATAW; the API
    // reads it according to cbSize. Its parameter is declared non-const in the
    // SDK, but Shell_NotifyIconW treats it as input (the wrapper never passes
    // a reference into Rust-owned memory that the API may retain).
    let ok = unsafe { Shell_NotifyIconW(action.raw(), data as *const NotifyIconDataW as *mut NotifyIconDataW) };
    ok != 0
}

// ---------------------------------------------------------------------------
// System metrics and DPI
// ---------------------------------------------------------------------------

/// `SM_CXSMICON` (window-manager small icon width).
pub const SM_CXSMICON: i32 = 49;
/// `SM_CYSMICON` (window-manager small icon height).
pub const SM_CYSMICON: i32 = 50;

/// `GetSystemMetrics` wrapper (read-only).
///
/// These values follow the system DPI. Use [`small_icon_size_for_dpi`] when
/// the taskbar DPI is known.
#[inline]
pub fn get_system_metrics(index: i32) -> i32 {
    // SAFETY: GetSystemMetrics has no pointer arguments and no preconditions.
    unsafe { GetSystemMetrics(index) }
}

/// Query the small-icon dimensions at the target (taskbar) DPI.
pub fn small_icon_size_for_dpi(dpi: u32) -> (i32, i32) {
    if dpi == 0 {
        return (get_system_metrics(SM_CXSMICON), get_system_metrics(SM_CYSMICON));
    }
    // SAFETY: the metrics and the DPI are integers. The API takes no buffers.
    let result = unsafe {
        (GetSystemMetricsForDpi(SM_CXSMICON, dpi), GetSystemMetricsForDpi(SM_CYSMICON, dpi))
    };
    if result.0 > 0 && result.1 > 0 {
        result
    } else {
        (get_system_metrics(SM_CXSMICON), get_system_metrics(SM_CYSMICON))
    }
}

/// `GetDpiForSystem` wrapper (read-only).
///
/// Available on Windows 10 1607 and later; the G2 targets are Windows 10/11.
/// Returns the system DPI (96 = 100 %).
#[inline]
pub fn get_dpi_for_system() -> u32 {
    // SAFETY: GetDpiForSystem has no arguments and no preconditions.
    unsafe { GetDpiForSystem() }
}

/// `GetDpiForWindow` (Windows 10 1607+), with the system DPI fallback for a
/// zero/invalid result. The host's manifest is PerMonitorV2.
#[inline]
pub fn get_dpi_for_window(hwnd: Hwnd) -> u32 {
    // SAFETY: hwnd is a plain window handle; invalid input returns 0 and is
    // handled by the fallback below.
    let dpi = unsafe { GetDpiForWindow(hwnd.as_raw()) };
    if dpi == 0 {
        get_dpi_for_system()
    } else {
        dpi
    }
}

/// Scales a 96-DPI (100 %) metric to `dpi`, rounding to nearest. The result is
/// clamped to the non-negative `i32` range; zero DPI is treated as 96.
#[must_use]
pub fn scale_for_dpi(value: i32, dpi: u32) -> i32 {
    let dpi = if dpi == 0 { 96 } else { dpi } as i64;
    let rounded = (i64::from(value) * dpi + 48) / 96;
    rounded.clamp(0, i64::from(i32::MAX)) as i32
}

/// Reads a rectangle into a `RECT` value (`GetClientRect`/`GetWindowRect`).
/// `GetClientRect` always has a zero origin; `GetWindowRect` is in screen
/// coordinates.
pub fn get_client_rect(hwnd: Hwnd) -> Result<Rect, Win32Error> {
    let mut rect = Rect::default();
    // SAFETY: rect is a live writable RECT; hwnd is a plain handle.
    if unsafe { GetClientRect(hwnd.as_raw(), &mut rect) } == 0 {
        Err(last_error())
    } else {
        Ok(rect)
    }
}

/// `GetWindowRect`: outer window/control bounds in screen coordinates.
pub fn get_window_rect(hwnd: Hwnd) -> Result<Rect, Win32Error> {
    let mut rect = Rect::default();
    // SAFETY: rect is a live writable RECT; hwnd is a plain handle.
    if unsafe { GetWindowRect(hwnd.as_raw(), &mut rect) } == 0 {
        Err(last_error())
    } else {
        Ok(rect)
    }
}

/// Resizes/moves a window or child control (`MoveWindow` with repaint).
pub fn move_window(hwnd: Hwnd, x: i32, y: i32, width: i32, height: i32) -> Result<(), Win32Error> {
    move_window_impl(hwnd, x, y, width, height, true)
}

/// Batch a child layout. The caller must invalidate the parent and all of
/// its children once after the last move, including after a partial failure.
#[cfg(feature = "gui")]
pub(crate) fn place_child(hwnd: Hwnd, x: i32, y: i32, width: i32, height: i32) -> Result<(), Win32Error> {
    move_window_impl(hwnd, x, y, width, height, false)
}

fn move_window_impl(
    hwnd: Hwnd, x: i32, y: i32, width: i32, height: i32, redraw: bool,
) -> Result<(), Win32Error> {
    if width < 0 || height < 0 {
        return Err(invalid_parameter());
    }
    // SAFETY: hwnd is a plain handle; only integer geometry crosses the call.
    if unsafe { MoveWindow(hwnd.as_raw(), x, y, width, height, i32::from(redraw)) } == 0 {
        Err(last_error())
    } else {
        Ok(())
    }
}

/// Reads the suggested outer `RECT` from a synchronous `WM_DPICHANGED`.
///
/// # Safety
/// Nonzero `lparam` must point to a readable `RECT` throughout this call.
#[cfg(feature = "gui")]
pub(crate) unsafe fn suggested_rect(lparam: Lparam) -> Option<Rect> {
    if lparam == 0 {
        return None;
    }
    // SAFETY: Windows documents lParam as a non-null const RECT* for
    // WM_DPICHANGED; read_unaligned tolerates alignment.
    Some(unsafe { ptr::read_unaligned(lparam as *const Rect) })
}

/// Creates the regular UI font for the current window DPI (9 pt Segoe UI).
pub fn create_ui_font(dpi: u32) -> Result<Font, Win32Error> {
    Font::create("Segoe UI", -scale_for_dpi(12, dpi).max(1), 400, false)
}

/// Applies `font` to one control via `WM_SETFONT` with immediate redraw.
/// The caller keeps the `Font` alive until every control using it is destroyed
/// or has received another font.
pub fn set_control_font(hwnd: Hwnd, font: &Font) {
    let _ = send_message(hwnd, WM_SETFONT, font.raw() as usize, 1);
}

/// Registers a window message name (`RegisterWindowMessageW`), typically
/// `"TaskbarCreated"`.
///
/// Returns the message identifier in `0xC000..=0xFFFF`. A zero result is
/// reported as the current Win32 error. Registration is idempotent per process.
pub fn register_window_message(name: &str) -> Result<u32, Win32Error> {
    if name.is_empty() {
        return Err(invalid_parameter());
    }
    let name = wide_with_nul(name);
    // SAFETY: `name` is a live NUL-terminated UTF-16 string for this call.
    let id = unsafe { RegisterWindowMessageW(name.as_ptr()) };
    if id == 0 {
        return Err(last_error());
    }
    Ok(id)
}

// ---------------------------------------------------------------------------
// Icons and the minimal GDI surface for the future tray icon
// ---------------------------------------------------------------------------

// Raw HBITMAP handles cross the safe API only as borrowed bitmap handles.
// The owning wrappers are `DibSection` and `Font`; bitmaps passed to
// `Icon::create_indirect` stay owned by the caller.

/// `ICONINFO` from the Windows SDK (32 bytes on 64-bit Windows).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct IconInfo {
    pub is_icon: i32,             // BOOL fIcon
    pub x_hotspot: u32,           // DWORD xHotspot
    pub y_hotspot: u32,           // DWORD yHotspot
    pub mask_bitmap: Hbitmap,     // HBITMAP hbmMask
    pub color_bitmap: Hbitmap,    // HBITMAP hbmColor
}

impl IconInfo {
    /// Builds an `ICONINFO` for an icon (`is_icon = true`) or a cursor.
    pub fn new(
        is_icon: bool,
        x_hotspot: u32,
        y_hotspot: u32,
        mask_bitmap: Hbitmap,
        color_bitmap: Hbitmap,
    ) -> Self {
        Self {
            is_icon: i32::from(is_icon),
            x_hotspot,
            y_hotspot,
            mask_bitmap,
            color_bitmap,
        }
    }
}

/// An owned `HICON`; `DestroyIcon` is called on drop.
///
/// `Shell_NotifyIconW` borrows the icon and does not destroy it. The host
/// keeps the icon alive until the shell accepted a replacement, then drops the
/// old value (see §2 "HICON и кеши"). A null raw handle is never wrapped.
pub struct Icon(Hicon);

impl Icon {
    /// Creates an icon (or cursor) from an [`IconInfo`] structure and its two
    /// bitmaps (`CreateIconIndirect`).
    ///
    /// The bitmaps are borrowed for the call; the system copies their data, so
    /// the caller may delete them afterwards (for a [`DibSection`], just drop
    /// it after this call returns). The returned icon is owned; a null result
    /// is reported as the current Win32 error.
    pub fn create_indirect(info: &IconInfo) -> Result<Self, Win32Error> {
        // SAFETY: `info` is a fully initialised ICONINFO whose bitmap handles
        // are live for the duration of this call.
        let raw = unsafe { CreateIconIndirect(info) };
        Self::from_raw(raw).ok_or_else(last_error)
    }

    /// Wraps an existing non-null `HICON`, taking ownership (it will be
    /// destroyed on drop). Returns `None` for a null handle.
    pub fn from_raw(raw: Hicon) -> Option<Self> {
        if raw.is_null() {
            None
        } else {
            Some(Self(raw))
        }
    }

    /// The borrowed raw handle.
    #[inline]
    pub const fn raw(&self) -> Hicon {
        self.0
    }

    /// Gives up ownership of the raw handle; the caller must eventually call
    /// `DestroyIcon` itself.
    pub fn into_raw(self) -> Hicon {
        let raw = self.0;
        std::mem::forget(self);
        raw
    }
}

impl Drop for Icon {
    fn drop(&mut self) {
        // SAFETY: we own this non-null HICON created by CreateIconIndirect or
        // adopted by from_raw, and drop it exactly once.
        unsafe {
            DestroyIcon(self.0);
        }
    }
}

/// `RGBQUAD` (4 bytes).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RgbQuad {
    pub blue: u8,     // bBlue
    pub green: u8,    // bGreen
    pub red: u8,      // bRed
    pub reserved: u8, // bReserved
}

/// `BITMAPINFOHEADER` from `wingdi.h` (40 bytes).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct BitmapInfoHeader {
    pub size: u32,              // DWORD biSize
    pub width: i32,             // LONG biWidth
    pub height: i32,            // LONG biHeight
    pub planes: u16,            // WORD biPlanes
    pub bit_count: u16,         // WORD biBitCount
    pub compression: u32,       // DWORD biCompression
    pub size_image: u32,        // DWORD biSizeImage
    pub x_pels_per_meter: i32,  // LONG biXPelsPerMeter
    pub y_pels_per_meter: i32,  // LONG biYPelsPerMeter
    pub clr_used: u32,          // DWORD biClrUsed
    pub clr_important: u32,     // DWORD biClrImportant
}

/// `BITMAPINFO` with its SDK-declared one-entry colour table (44 bytes).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct BitmapInfo {
    pub header: BitmapInfoHeader, // BITMAPINFOHEADER bmiHeader
    pub colors: [RgbQuad; 1],     // RGBQUAD bmiColors[1]
}

const BI_RGB: u32 = 0;
const DIB_RGB_COLORS: u32 = 0;

/// An owned 32-bpp top-down device-independent bitmap (`CreateDIBSection`) and
/// direct access to its pixels.
///
/// The pixel buffer stays valid until the bitmap is deleted in `Drop`. The
/// wrapper never selects the bitmap into a device context; callers using GDI
/// drawing (SelectObject) must deselect it before dropping this value,
/// because Windows does not allow deleting a bitmap that is selected into a DC.
/// Each pixel is one `u32` laid out as `0xAARRGGBB` on little-endian Windows
/// (the DIB byte order is B, G, R, A).
pub struct DibSection {
    bitmap: Hbitmap,
    bits: *mut c_void,
    width: i32,
    height: i32,
    pixel_count: usize,
}

impl DibSection {
    /// Creates a top-down 32-bpp `BI_RGB` DIB section of `width` x `height`
    /// pixels (both positive). `height` is stored negative in the header so
    /// row 0 is the top row.
    ///
    /// Dimensions whose byte size would overflow `isize` (and therefore a
    /// Rust slice) are rejected before calling Windows. Failure returns the
    /// current Win32 error.
    pub fn create(width: i32, height: i32) -> Result<Self, Win32Error> {
        if width <= 0 || height <= 0 {
            return Err(invalid_parameter());
        }
        let width_usize = usize::try_from(width).map_err(|_| invalid_parameter())?;
        let height_usize = usize::try_from(height).map_err(|_| invalid_parameter())?;
        let pixel_count = width_usize
            .checked_mul(height_usize)
            .filter(|count| {
                count
                    .checked_mul(size_of::<u32>())
                    .is_some_and(|bytes| bytes <= isize::MAX as usize)
            })
            .ok_or_else(invalid_parameter)?;

        let bmi = BitmapInfo {
            header: BitmapInfoHeader {
                size: size_of::<BitmapInfoHeader>() as u32,
                width,
                height: -height,
                planes: 1,
                bit_count: 32,
                compression: BI_RGB,
                size_image: 0,
                x_pels_per_meter: 0,
                y_pels_per_meter: 0,
                clr_used: 0,
                clr_important: 0,
            },
            colors: [RgbQuad::default()],
        };
        let mut bits: *mut c_void = ptr::null_mut();

        // SAFETY: `bmi` is a valid BITMAPINFO for a 32-bpp top-down DIB; a
        // null HDC is allowed for BI_RGB; `bits` is a valid out pointer;
        // section=null and offset=0 create a private DIB. On success the
        // returned bitmap owns the pixel memory that `bits` points to.
        let bitmap = unsafe {
            CreateDIBSection(
                ptr::null_mut(),
                &bmi,
                DIB_RGB_COLORS,
                &mut bits,
                ptr::null_mut(),
                0,
            )
        };
        if bitmap.is_null() {
            return Err(last_error());
        }
        if bits.is_null() {
            // Defensive: a non-null bitmap with no pixel pointer must not be
            // handed to Rust as a slice; free it immediately.
            // SAFETY: `bitmap` is a live GDI object that we own and have not
            // selected into any DC.
            unsafe {
                DeleteObject(bitmap);
            }
            return Err(invalid_parameter());
        }

        Ok(Self {
            bitmap,
            bits,
            width,
            height,
            pixel_count,
        })
    }

    /// Width in pixels.
    #[inline]
    pub const fn width(&self) -> i32 {
        self.width
    }

    /// Height in pixels.
    #[inline]
    pub const fn height(&self) -> i32 {
        self.height
    }

    /// Number of `u32` pixels.
    #[inline]
    pub const fn pixel_count(&self) -> usize {
        self.pixel_count
    }

    /// The borrowed bitmap handle (for `CreateIconIndirect`/GDI calls).
    #[inline]
    pub const fn bitmap(&self) -> Hbitmap {
        self.bitmap
    }

    /// The pixels, top row first.
    pub fn pixels(&self) -> &[u32] {
        // SAFETY: CreateDIBSection returned `bits` pointing to at least
        // `pixel_count * 4` writable bytes; `Self` keeps the bitmap alive and
        // `DeleteObject` runs only in Drop, so the slice is valid for the
        // lifetime of `&self`. The allocation is 4-byte aligned.
        unsafe { std::slice::from_raw_parts(self.bits.cast::<u32>(), self.pixel_count) }
    }

    /// Mutable access to the pixels, top row first.
    pub fn pixels_mut(&mut self) -> &mut [u32] {
        // SAFETY: same as `pixels`; `&mut self` guarantees exclusive access.
        unsafe { std::slice::from_raw_parts_mut(self.bits.cast::<u32>(), self.pixel_count) }
    }
}

impl Drop for DibSection {
    fn drop(&mut self) {
        // SAFETY: we own this non-null HBITMAP from CreateDIBSection, never
        // selected it into a DC, and delete it exactly once. Callers that
        // selected it elsewhere must deselect it before this drop runs.
        unsafe {
            DeleteObject(self.bitmap);
        }
    }
}

const DEFAULT_CHARSET: u32 = 1;
/// `NONANTIALIASED_QUALITY` (wingdi.h): the C tray font quality when
/// `TrayUseAntialiasing` is off.
const NONANTIALIASED_QUALITY: u32 = 3;
/// `CLEARTYPE_QUALITY` (wingdi.h): the C tray font quality when
/// `TrayUseAntialiasing` is on.
const CLEARTYPE_QUALITY: u32 = 5;

/// An owned `HFONT` created by `CreateFontW` (used by the tray icon renderer).
///
/// [`render_tray_icon`] draws into a [`DibSection`] through a [`MemoryDc`]. The
/// font is released with `DeleteObject` on drop and, like any GDI object, must
/// be deselected from a DC before that happens (the renderer's RAII selection
/// guard restores the previous font first).
pub struct Font(Hfont);

impl Font {
    /// Creates a font with the given face, pixel height (negative = character
    /// height as usual for `CreateFontW`; zero lets Windows choose), weight
    /// (`400` normal, `700` bold), italic flag and quality (`DEFAULT_QUALITY`,
    /// `NONANTIALIASED_QUALITY`, `CLEARTYPE_QUALITY`, … — the raw `CreateFontW`
    /// `fdwQuality` value). Charset is `DEFAULT_CHARSET`.
    ///
    /// Returns the Win32 error if `CreateFontW` returns null.
    pub fn create_with_quality(
        face: &str,
        height: i32,
        weight: i32,
        italic: bool,
        quality: u32,
    ) -> Result<Self, Win32Error> {
        let face = wide_with_nul(face);
        // SAFETY: `face` is a live NUL-terminated UTF-16 string; all other
        // parameters are plain integers and the remaining style fields are
        // zero (default escapement/orientation/precision/pitch).
        let handle = unsafe {
            CreateFontW(
                height,
                0,
                0,
                0,
                weight,
                u32::from(italic),
                0,
                0,
                DEFAULT_CHARSET,
                0,
                0,
                quality,
                0,
                face.as_ptr(),
            )
        };
        if handle.is_null() {
            return Err(last_error());
        }
        Ok(Self(handle))
    }

    /// Creates a font with `CLEARTYPE_QUALITY`, the default of the earlier
    /// G2 API. [`render_tray_icon`] uses [`Font::create_with_quality`] to pick
    /// `CLEARTYPE_QUALITY` or `NONANTIALIASED_QUALITY` from `IconPaint`.
    pub fn create(face: &str, height: i32, weight: i32, italic: bool) -> Result<Self, Win32Error> {
        Self::create_with_quality(face, height, weight, italic, CLEARTYPE_QUALITY)
    }

    /// The borrowed raw font handle.
    #[inline]
    pub const fn raw(&self) -> Hfont {
        self.0
    }
}

impl Drop for Font {
    fn drop(&mut self) {
        // SAFETY: we own this non-null HFONT from CreateFontW and delete it
        // exactly once. It must not be selected into a DC at this point.
        unsafe {
            DeleteObject(self.0);
        }
    }
}

// ---------------------------------------------------------------------------
// Tray icon rendering: IconPaint -> 32-bpp DIB + 1-bpp mask -> HICON
// ---------------------------------------------------------------------------

// GDI constants (wingdi.h).
/// `CLR_INVALID`: error sentinel returned by the `Set*Color` functions.
const CLR_INVALID: u32 = 0xFFFF_FFFF;
/// `DC_BRUSH`: stock brush whose colour is set with `SetDCBrushColor`.
const DC_BRUSH: i32 = 18;
/// `DC_PEN`: stock pen whose colour is set with `SetDCPenColor`.
const DC_PEN: i32 = 19;
/// `TRANSPARENT` background mode for `DrawTextW`.
const TRANSPARENT: i32 = 1;

/// `DT_CENTER`: centre the text horizontally in the `RECT`.
pub const DT_CENTER: u32 = 0x0000_0001;
/// `DT_VCENTER`: centre the text vertically (needs `DT_SINGLELINE`).
pub const DT_VCENTER: u32 = 0x0000_0004;
/// `DT_SINGLELINE`: one line, `\r`/`\n` are ignored.
pub const DT_SINGLELINE: u32 = 0x0000_0020;
/// `DT_NOCLIP`: draw without clipping.
pub const DT_NOCLIP: u32 = 0x0000_0100;
/// `DT_NOPREFIX`: do not treat `&` as an accelerator prefix.
pub const DT_NOPREFIX: u32 = 0x0000_0800;

/// The `DrawTextW` flags used by the C tray renderer
/// (`DT_VCENTER | DT_CENTER | DT_SINGLELINE | DT_NOCLIP | DT_NOPREFIX`).
pub const TRAY_ICON_TEXT_FLAGS: u32 =
    DT_VCENTER | DT_CENTER | DT_SINGLELINE | DT_NOCLIP | DT_NOPREFIX;

/// Largest accepted tray-icon edge in pixels. Real tray icons are 16–64 px
/// (up to a few hundred at extreme DPI); the cap keeps a caller-supplied size
/// from asking GDI for an enormous surface.
pub const MAX_TRAY_ICON_DIMENSION: i32 = 1024;

/// Pure helpers for the two GDI passes derived from [`IconPaint`].
///
/// `IconPaint` already carries the resolved warning/danger policy from
/// `g2_icon`; these functions add only the GDI colour mapping of the C
/// `_app_iconcreate` / `_app_drawbackground` pair and do not reimplement the
/// thresholds.
///
/// * `fill` — the colour of the initial whole-rectangle fill;
/// * `brush` — the brush colour of `Rectangle`/`RoundRect`;
/// * `pen` — the border colour of `Rectangle`/`RoundRect`;
/// * `text` — the `DrawTextW` colour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IconPassColors {
    pub fill: ColorRef,
    pub brush: ColorRef,
    pub pen: ColorRef,
    pub text: ColorRef,
}

/// Colour pass of the C `_app_iconcreate`: the background is always filled
/// with `bg_color`; a transparent icon paints the shape with `text_color`
/// (the mask that follows decides which pixels are visible); a border uses
/// `text_color` as the pen.
#[must_use]
pub fn icon_color_pass(paint: &IconPaint) -> IconPassColors {
    IconPassColors {
        fill: paint.bg_color,
        brush: if paint.transparent { paint.text_color } else { paint.bg_color },
        pen: if paint.border { paint.text_color } else { paint.bg_color },
        text: paint.text_color,
    }
}

/// Monochrome mask pass of the C `_app_iconcreate`: the background is white
/// (transparent); the shape is black when the icon is opaque, white when it is
/// transparent; the border is always black; the glyphs are black.
#[must_use]
pub fn icon_mask_pass(paint: &IconPaint) -> IconPassColors {
    let white: ColorRef = 0x00FF_FFFF;
    let black: ColorRef = 0x0000_0000;
    IconPassColors {
        fill: white,
        brush: if paint.transparent { white } else { black },
        pen: if paint.border { black } else { white },
        text: black,
    }
}

/// `font.lfQuality` for `IconPaint::antialiasing` (`CLEARTYPE_QUALITY` or
/// `NONANTIALIASED_QUALITY`, as the C `_app_fontinit` does).
fn icon_font_quality(antialiasing: bool) -> u32 {
    if antialiasing { CLEARTYPE_QUALITY } else { NONANTIALIASED_QUALITY }
}

/// Converts the `FontKey` weight to the signed `CreateFontW` weight without
/// wrapping: values above `i32::MAX` are clamped (no real font uses them).
fn icon_font_weight(weight: u32) -> i32 {
    if weight > i32::MAX as u32 { i32::MAX } else { weight as i32 }
}

/// `RoundRect` ellipse dimensions for the C icon: `width - 2` and `width / 2`
/// (`_app_iconcreate` passes `rect.right - 2` and `rect.right / 2`). The
/// values are clamped to at least 1 so degenerate 1–3 px icons stay valid.
fn round_rect_corner(width: i32) -> (i32, i32) {
    let corner_width = (width - 2).max(1);
    let corner_height = (width / 2).max(1);
    (corner_width, corner_height)
}

/// Validates the caller-supplied icon dimensions: both in
/// `1..=MAX_TRAY_ICON_DIMENSION`.
fn tray_icon_dimensions_valid(width: i32, height: i32) -> bool {
    (1..=MAX_TRAY_ICON_DIMENSION).contains(&width)
        && (1..=MAX_TRAY_ICON_DIMENSION).contains(&height)
}

/// A memory device context (`CreateCompatibleDC(NULL)` / `DeleteDC`).
///
/// `!Send` (GDI DCs are thread-affine). The renderer creates one per bitmap
/// pass, selects the bitmap/font/stock objects with [`SelectedObject`] guards
/// and drops the DC after all objects were deselected.
#[derive(Debug)]
pub struct MemoryDc {
    handle: Hdc,
    _not_send: PhantomData<*mut ()>,
}

impl MemoryDc {
    /// Creates a memory DC compatible with the current screen.
    pub fn new() -> Result<Self, Win32Error> {
        // SAFETY: NULL asks for a DC compatible with the screen; a null result
        // is reported as the last Win32 error.
        let handle = unsafe { CreateCompatibleDC(ptr::null_mut()) };
        if handle.is_null() {
            return Err(last_error());
        }
        Ok(Self { handle, _not_send: PhantomData })
    }

    /// The borrowed raw `HDC`.
    #[must_use]
    pub const fn raw(&self) -> Hdc {
        self.handle
    }
}

impl Drop for MemoryDc {
    fn drop(&mut self) {
        // SAFETY: we own this non-null HDC; all selected objects were restored
        // by the `SelectedObject` guards before the DC goes out of scope.
        unsafe {
            DeleteDC(self.handle);
        }
    }
}

/// A private 1-bpp monochrome bitmap used as the icon mask
/// (`CreateBitmap(width, height, 1, 1, NULL)`), deleted on drop.
struct MonoBitmap {
    handle: Hbitmap,
}

impl MonoBitmap {
    fn new(width: i32, height: i32) -> Result<Self, Win32Error> {
        if width <= 0 || height <= 0 {
            return Err(invalid_parameter());
        }
        // SAFETY: all parameters are plain values; lpBits = NULL asks for an
        // uninitialised bitmap, and the renderer paints every pixel of it
        // (fill + shape + text) before `CreateIconIndirect`.
        let handle = unsafe { CreateBitmap(width, height, 1, 1, ptr::null()) };
        if handle.is_null() {
            return Err(last_error());
        }
        Ok(Self { handle })
    }

    const fn raw(&self) -> Hbitmap {
        self.handle
    }
}

impl Drop for MonoBitmap {
    fn drop(&mut self) {
        // SAFETY: we own this non-null HBITMAP and delete it exactly once. The
        // renderer deselects it from its memory DC before this drop runs.
        unsafe {
            DeleteObject(self.handle);
        }
    }
}

/// RAII result of `SelectObject`: restores the previous GDI object on drop.
struct SelectedObject<'a> {
    dc: &'a MemoryDc,
    previous: HgdiObj,
}

impl Drop for SelectedObject<'_> {
    fn drop(&mut self) {
        // SAFETY: `self.dc` is a live memory DC and `previous` was returned by
        // the successful SelectObject call that created this guard. Restoring
        // a stock/bitmap/font object is what GDI requires before the object is
        // deleted by its owner.
        unsafe {
            SelectObject(self.dc.handle, self.previous);
        }
    }
}

/// `SelectObject` with the returned previous object as a scope guard.
fn select_object(dc: &MemoryDc, object: HgdiObj) -> Result<SelectedObject<'_>, Win32Error> {
    if object.is_null() {
        return Err(invalid_parameter());
    }
    // SAFETY: `dc` is live and `object` is a non-null GDI object of a type
    // valid for this memory DC (bitmap, font, stock pen/brush) provided by the
    // renderer. SelectObject returns the previous object or NULL on failure.
    let previous = unsafe { SelectObject(dc.handle, object) };
    if previous.is_null() {
        return Err(last_error());
    }
    Ok(SelectedObject { dc, previous })
}

fn get_stock_object(which: i32) -> Result<HgdiObj, Win32Error> {
    // SAFETY: `which` is one of the DC_BRUSH/DC_PEN stock-object ids.
    let object = unsafe { GetStockObject(which) };
    if object.is_null() {
        return Err(last_error());
    }
    Ok(object)
}

fn set_dc_brush_color(dc: &MemoryDc, color: ColorRef) -> Result<(), Win32Error> {
    // SAFETY: live memory DC; `color` is a plain COLORREF.
    let old = unsafe { SetDCBrushColor(dc.handle, color) };
    if old == CLR_INVALID {
        return Err(last_error());
    }
    Ok(())
}

fn set_dc_pen_color(dc: &MemoryDc, color: ColorRef) -> Result<(), Win32Error> {
    // SAFETY: live memory DC; `color` is a plain COLORREF.
    let old = unsafe { SetDCPenColor(dc.handle, color) };
    if old == CLR_INVALID {
        return Err(last_error());
    }
    Ok(())
}

fn set_text_color(dc: &MemoryDc, color: ColorRef) -> Result<(), Win32Error> {
    // SAFETY: live memory DC; `color` is a plain COLORREF.
    let old = unsafe { SetTextColor(dc.handle, color) };
    if old == CLR_INVALID {
        return Err(last_error());
    }
    Ok(())
}

fn set_transparent_bk_mode(dc: &MemoryDc) -> Result<(), Win32Error> {
    // SAFETY: live memory DC; TRANSPARENT is a plain int.
    let old = unsafe { SetBkMode(dc.handle, TRANSPARENT) };
    if old == 0 {
        return Err(last_error());
    }
    Ok(())
}

/// One complete GDI pass (colour or mask) over `bitmap`:
/// fill → `Rectangle`/`RoundRect` → `DrawTextW`, with RAII selection of the
/// bitmap, font and the stock `DC_BRUSH`/`DC_PEN`.
#[allow(clippy::too_many_arguments)]
fn draw_icon_pass(
    dc: &MemoryDc,
    bitmap: Hbitmap,
    font: &Font,
    colors: IconPassColors,
    text: &[u16],
    text_len: i32,
    rect: Rect,
    round_corners: bool,
) -> Result<(), Win32Error> {
    let stock_brush = get_stock_object(DC_BRUSH)?;
    let stock_pen = get_stock_object(DC_PEN)?;
    // Selection guards: dropped in reverse order before the DC, bitmap and
    // font are dropped by the caller (all of them are still alive here).
    let _bitmap_guard = select_object(dc, bitmap)?;
    let _font_guard = select_object(dc, font.raw())?;
    let _brush_guard = select_object(dc, stock_brush)?;
    let _pen_guard = select_object(dc, stock_pen)?;

    // 1. Initial solid fill. C uses SetBkColor + ExtTextOutW(ETO_OPAQUE);
    // FillRect with the stock DC_BRUSH gives the same opaque fill and is
    // simpler to check for failure.
    set_dc_brush_color(dc, colors.fill)?;
    // SAFETY: live DC with `stock_brush` selected; `rect` is a live RECT.
    let ok = unsafe { FillRect(dc.raw(), &rect, stock_brush) };
    if ok == 0 {
        return Err(last_error());
    }

    // 2. Shape: brush = interior, pen = border, exactly like the C code
    // (`Rectangle` for square corners, `RoundRect` with the C ellipse sizes).
    set_dc_brush_color(dc, colors.brush)?;
    set_dc_pen_color(dc, colors.pen)?;
    // SAFETY: live DC with DC_BRUSH/DC_PEN selected; all coordinates are
    // plain ints from the caller-validated geometry.
    let ok = if round_corners {
        let (corner_width, corner_height) = round_rect_corner(rect.right);
        unsafe {
            RoundRect(
                dc.raw(),
                rect.left,
                rect.top,
                rect.right,
                rect.bottom,
                corner_width,
                corner_height,
            )
        }
    } else {
        unsafe { Rectangle(dc.raw(), rect.left, rect.top, rect.right, rect.bottom) }
    };
    if ok == 0 {
        return Err(last_error());
    }

    // 3. Percent text: transparent background, centred single line, same
    // flags as the C renderer. An empty string draws nothing (valid).
    if text_len > 0 {
        set_transparent_bk_mode(dc)?;
        set_text_color(dc, colors.text)?;
        let mut text_rect = rect;
        // SAFETY: `text` is a live slice of `text_len` UTF-16 code units (no
        // NUL is required when the length is explicit); `text_rect` is a live
        // writable RECT for the duration of the call.
        let height = unsafe {
            DrawTextW(
                dc.raw(),
                text.as_ptr(),
                text_len,
                &mut text_rect,
                TRAY_ICON_TEXT_FLAGS,
            )
        };
        if height == 0 {
            return Err(last_error());
        }
    }

    Ok(())
}

// Measure with the same DC and actual mapped font as the icon. In particular,
// "100" can be wider than a 16 px tray slot even with the default 8 pt font.
fn icon_text_bounds(dc: &MemoryDc, font: &Font, text: &[u16]) -> Result<(i32, i32), Win32Error> {
    let len = i32::try_from(text.len()).map_err(|_| invalid_parameter())?;
    let _guard = select_object(dc, font.raw())?;
    let mut bounds = Rect::new(0, 0, 0, 0);
    const DT_CALCRECT: u32 = 0x400;
    // SAFETY: DrawTextW measures a live, length-checked slice into a local
    // rectangle. Neither DT_MODIFYSTRING nor prefix processing is enabled.
    let result = unsafe {
        DrawTextW(dc.raw(), text.as_ptr(), len, &mut bounds, DT_CALCRECT | DT_SINGLELINE | DT_NOPREFIX)
    };
    if result == 0 { return Err(last_error()); }
    Ok((bounds.right, bounds.bottom))
}

fn fitted_icon_font(
    dc: &MemoryDc, paint: &IconPaint, text: &[u16], width: i32, height: i32,
) -> Result<Font, Win32Error> {
    let create = |size| Font::create_with_quality(
        &paint.font.face, size, icon_font_weight(paint.font.weight), false,
        icon_font_quality(paint.antialiasing),
    );
    let mut size = paint.font.height;
    let mut font = create(size)?;
    if text.is_empty() { return Ok(font); }
    let inset = if paint.border { 2 } else { 0 };
    let (w, h) = ((width - inset).max(1), (height - inset).max(1));
    // Keep the user's requested size whenever it fits. The first step scales
    // proportionally. A few decrements handle discrete GDI font sizes.
    for _ in 0..5 {
        let (tw, th) = icon_text_bounds(dc, &font, text)?;
        if tw <= w && th <= h { break; }
        let current = if size == 0 { th } else { size.saturating_abs() };
        if current <= 1 { break; }
        let next = (current.saturating_mul(w) / tw.max(1))
            .min(current.saturating_mul(h) / th.max(1)).clamp(1, current - 1);
        size = if size > 0 { next } else { -next };
        font = create(size)?;
    }
    Ok(font)
}

/// Renders a tray `HICON` from an [`IconPaint`] and a short text (the percent
/// number, e.g. `"42"`), following the C `_app_iconcreate` path.
///
/// * `paint` comes from [`crate::g2_icon::IconKey::paint_spec`], which already
///   applies the warning/danger colour policy; this function only maps it to
///   GDI colours via [`icon_color_pass`]/[`icon_mask_pass`].
/// * `text` is drawn with the `IconPaint::font` face/height/weight; the
///   quality is `CLEARTYPE_QUALITY` when `paint.antialiasing` is set, otherwise
///   `NONANTIALIASED_QUALITY` (C `_app_fontinit`).
/// * `width`/`height` must be in `1..=MAX_TRAY_ICON_DIMENSION`. The host gets
///   them from the taskbar DPI (see [`render_tray_icon_for_system`] for the
///   simple `SM_CXSMICON`/`SM_CYSMICON` choice).
///
/// The function creates a 32-bpp top-down colour DIB and a 1-bpp monochrome
/// mask, paints both through memory DCs (fill, border with
/// `Rectangle`/`RoundRect`, `DrawTextW` with
/// [`TRAY_ICON_TEXT_FLAGS`]), and calls `CreateIconIndirect`. All temporary
/// GDI objects are deselected and deleted before returning; the returned
/// [`Icon`] owns the copied `HICON` and must be passed to
/// [`NotifyIconDataW::with_icon`]/`Shell_NotifyIconW` by the host and kept
/// alive as long as the tray needs it. A failed GDI call returns
/// [`Win32Error`]; a failed `CreateIconIndirect` returns that error.
///
/// This is a pure rendering helper: it does not touch the tray, a window, or
/// any cache. Text size is reduced only when the measured glyphs need more space.
pub fn render_tray_icon(
    paint: &IconPaint,
    text: &str,
    width: i32,
    height: i32,
) -> Result<Icon, Win32Error> {
    if !tray_icon_dimensions_valid(width, height) {
        return Err(invalid_parameter());
    }
    let text_units: Vec<u16> = text.encode_utf16().collect();
    let text_len = match i32::try_from(text_units.len()) {
        Ok(length) => length,
        Err(_) => return Err(invalid_parameter()),
    };
    let color = DibSection::create(width, height)?;
    let mask = MonoBitmap::new(width, height)?;
    let color_dc = MemoryDc::new()?;
    let font = fitted_icon_font(&color_dc, paint, &text_units, width, height)?;
    let mask_dc = MemoryDc::new()?;
    let rect = Rect::new(0, 0, width, height);
    draw_icon_pass(
        &color_dc,
        color.bitmap(),
        &font,
        icon_color_pass(paint),
        &text_units,
        text_len,
        rect,
        paint.round_corners,
    )?;
    draw_icon_pass(
        &mask_dc,
        mask.raw(),
        &font,
        icon_mask_pass(paint),
        &text_units,
        text_len,
        rect,
        paint.round_corners,
    )?;
    let info = IconInfo::new(true, 0, 0, mask.raw(), color.bitmap());
    Icon::create_indirect(&info)
}

/// [`render_tray_icon`] with the icon edge from `SM_CXSMICON`/`SM_CYSMICON`
/// (the system small-icon metric, what C uses when no taskbar-DPI metrics are
/// available). For a per-monitor/taskbar DPI the host should compute the
/// dimensions itself and call [`render_tray_icon`].
pub fn render_tray_icon_for_system(paint: &IconPaint, text: &str) -> Result<Icon, Win32Error> {
    render_tray_icon(
        paint,
        text,
        get_system_metrics(SM_CXSMICON),
        get_system_metrics(SM_CYSMICON),
    )
}

// ---------------------------------------------------------------------------
// FFI declarations (signatures checked against the Windows SDK headers)
// ---------------------------------------------------------------------------

#[link(name = "user32")]
unsafe extern "system" {
    fn RegisterClassExW(window_class: *const WndClassExW) -> u16;
    fn UnregisterClassW(class_name: *const u16, instance: Hinstance) -> i32;
    fn CreateWindowExW(
        ex_style: u32,
        class_name: *const u16,
        window_name: *const u16,
        style: u32,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        parent: HwndRaw,
        menu: *mut c_void,
        instance: Hinstance,
        param: *mut c_void,
    ) -> HwndRaw;
    fn DestroyWindow(hwnd: HwndRaw) -> i32;
    fn ShowWindow(hwnd: HwndRaw, command: i32) -> i32;
    fn IsIconic(hwnd: HwndRaw) -> i32;
    fn GetAncestor(hwnd: HwndRaw, flags: u32) -> HwndRaw;
    fn EnableWindow(hwnd: HwndRaw, enabled: i32) -> i32;
    fn MonitorFromWindow(hwnd: HwndRaw, flags: u32) -> *mut c_void;
    #[cfg(feature = "gui")]
    fn MonitorFromRect(rect: *const Rect, flags: u32) -> *mut c_void;
    fn GetMonitorInfoW(monitor: *mut c_void, info: *mut MonitorInfo) -> i32;
    fn GetWindowLongW(hwnd: HwndRaw, index: i32) -> i32;
    fn SetWindowLongW(hwnd: HwndRaw, index: i32, value: i32) -> i32;
    #[cfg(feature = "gui")]
    fn SetWindowRgn(hwnd: HwndRaw, region: HgdiObj, redraw: i32) -> i32;
    fn IsDialogMessageW(dialog: HwndRaw, msg: *mut Msg) -> i32;
    fn MessageBoxW(hwnd: HwndRaw, text: *const u16, title: *const u16, style: u32) -> i32;
    fn SetWindowPos(
        hwnd: HwndRaw,
        insert_after: HwndRaw,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        flags: u32,
    ) -> i32;
    fn IsWindowVisible(hwnd: HwndRaw) -> i32;
    fn SetWindowTextW(hwnd: HwndRaw, text: *const u16) -> i32;
    #[cfg(feature = "gui")]
    fn GetWindowTextW(hwnd: HwndRaw, text: *mut u16, count: i32) -> i32;
    #[cfg(feature = "gui")]
    fn LoadIconW(instance: Hinstance, name: *const u16) -> Hicon;
    fn SendMessageW(
        hwnd: HwndRaw,
        message: u32,
        wparam: Wparam,
        lparam: Lparam,
    ) -> Lresult;
    fn GetSysColorBrush(index: i32) -> Hbrush;
    #[cfg(feature = "gui")]
    fn GetSysColor(index: i32) -> ColorRef;
    #[cfg(feature = "gui")]
    fn SystemParametersInfoW(action: u32, param: u32, data: *mut c_void, flags: u32) -> i32;
    #[cfg(feature = "gui")]
    fn RedrawWindow(hwnd: HwndRaw, rect: *const Rect, region: *mut c_void, flags: u32) -> i32;
    #[cfg(feature = "gui")]
    fn DefWindowProcW(hwnd: HwndRaw, message: u32, wparam: Wparam, lparam: Lparam) -> Lresult;
    fn GetMessageW(msg: *mut Msg, hwnd: HwndRaw, filter_min: u32, filter_max: u32) -> i32;
    #[cfg(feature = "gui")]
    fn CreateAcceleratorTableW(keys: *mut Accelerator, count: i32) -> *mut c_void;
    fn DestroyAcceleratorTable(table: *mut c_void) -> i32;
    fn TranslateAcceleratorW(hwnd: HwndRaw, table: *mut c_void, msg: *mut Msg) -> i32;
    fn TranslateMessage(msg: *const Msg) -> i32;
    fn DispatchMessageW(msg: *const Msg) -> Lresult;
    fn PostMessageW(
        hwnd: HwndRaw,
        message: u32,
        wparam: Wparam,
        lparam: Lparam,
    ) -> i32;
    fn PostQuitMessage(exit_code: i32);
    fn SetTimer(
        hwnd: HwndRaw,
        id: usize,
        elapse: u32,
        timer_func: Option<unsafe extern "system" fn(HwndRaw, u32, usize, u32)>,
    ) -> usize;
    fn KillTimer(hwnd: HwndRaw, id: usize) -> i32;
    fn RegisterHotKey(hwnd: HwndRaw, id: i32, modifiers: u32, virtual_key: u32) -> i32;
    fn UnregisterHotKey(hwnd: HwndRaw, id: i32) -> i32;
    fn RegisterWindowMessageW(name: *const u16) -> u32;
    fn GetSystemMetrics(index: i32) -> i32;
    fn GetSystemMetricsForDpi(index: i32, dpi: u32) -> i32;
    fn GetDpiForSystem() -> u32;
    fn GetDpiForWindow(hwnd: HwndRaw) -> u32;
    fn GetClientRect(hwnd: HwndRaw, rect: *mut Rect) -> i32;
    fn GetWindowRect(hwnd: HwndRaw, rect: *mut Rect) -> i32;
    fn MoveWindow(
        hwnd: HwndRaw,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        repaint: i32,
    ) -> i32;
    fn CreateIconIndirect(info: *const IconInfo) -> Hicon;
    fn DestroyIcon(icon: Hicon) -> i32;
    fn SetForegroundWindow(hwnd: HwndRaw) -> i32;
    #[cfg(feature = "gui")]
    fn GetActiveWindow() -> HwndRaw;
    #[cfg(feature = "gui")]
    fn SetActiveWindow(hwnd: HwndRaw) -> HwndRaw;
    #[cfg(feature = "gui")]
    fn SetFocus(hwnd: HwndRaw) -> HwndRaw;
    #[cfg(feature = "gui")]
    fn GetFocus() -> HwndRaw;
    #[cfg(feature = "gui")]
    fn IsChild(parent: HwndRaw, child: HwndRaw) -> i32;
    #[cfg(feature = "gui")]
    fn IsWindowEnabled(hwnd: HwndRaw) -> i32;
    fn GetCursorPos(point: *mut Point) -> i32;
    fn CreatePopupMenu() -> Hmenu;
    fn AppendMenuW(menu: Hmenu, flags: u32, new_item: usize, new_item_text: *const u16) -> i32;
    fn TrackPopupMenu(
        menu: Hmenu,
        flags: u32,
        x: i32,
        y: i32,
        reserved: i32,
        hwnd: HwndRaw,
        rect: *const Rect,
    ) -> i32;
    fn DestroyMenu(menu: Hmenu) -> i32;
    #[cfg(all(test, feature = "gui"))]
    fn GetMenuState(menu: Hmenu, item: u32, flags: u32) -> u32;
    #[cfg(all(test, feature = "gui"))]
    fn GetMenuItemID(menu: Hmenu, position: i32) -> u32;
    #[cfg(all(test, feature = "gui"))]
    fn GetSubMenu(menu: Hmenu, position: i32) -> Hmenu;
}

#[link(name = "dwmapi")]
unsafe extern "system" {
    fn DwmSetWindowAttribute(hwnd: HwndRaw, attribute: u32, value: *const c_void, size: u32) -> i32;
}

#[link(name = "comctl32")]
unsafe extern "system" {
    fn InitCommonControlsEx(init_controls: *const InitCommonControlsEx) -> i32;
}

#[link(name = "shell32")]
unsafe extern "system" {
    fn Shell_NotifyIconW(action: u32, data: *mut NotifyIconDataW) -> i32;
    fn ShellExecuteW(
        hwnd: HwndRaw,
        operation: *const u16,
        file: *const u16,
        parameters: *const u16,
        directory: *const u16,
        show: i32,
    ) -> *mut c_void;
}

#[cfg(feature = "gui")]
#[link(name = "uxtheme")]
unsafe extern "system" {
    fn SetWindowTheme(hwnd: HwndRaw, app: *const u16, classes: *const u16) -> i32;
}

#[link(name = "gdi32")]
unsafe extern "system" {
    fn CreateDIBSection(
        hdc: Hdc,
        bmi: *const BitmapInfo,
        usage: u32,
        bits: *mut *mut c_void,
        section: *mut c_void,
        offset: u32,
    ) -> Hbitmap;
    fn CreateFontW(
        c_height: i32,
        c_width: i32,
        c_escapement: i32,
        c_orientation: i32,
        c_weight: i32,
        italic: u32,
        underline: u32,
        strike_out: u32,
        char_set: u32,
        out_precision: u32,
        clip_precision: u32,
        quality: u32,
        pitch_and_family: u32,
        face_name: *const u16,
    ) -> Hfont;
    fn DeleteObject(object: *mut c_void) -> i32;
    fn CreateCompatibleDC(hdc: Hdc) -> Hdc;
    fn DeleteDC(hdc: Hdc) -> i32;
    fn SelectObject(hdc: Hdc, object: HgdiObj) -> HgdiObj;
    fn CreateBitmap(
        width: i32,
        height: i32,
        planes: u32,
        bit_count: u32,
        bits: *const c_void,
    ) -> Hbitmap;
    fn GetStockObject(index: i32) -> HgdiObj;
    #[cfg(feature = "gui")]
    fn CreateRoundRectRgn(left: i32, top: i32, right: i32, bottom: i32, w: i32, h: i32) -> HgdiObj;
    #[cfg(feature = "gui")]
    fn SaveDC(hdc: Hdc) -> i32;
    #[cfg(feature = "gui")]
    fn RestoreDC(hdc: Hdc, level: i32) -> i32;
    fn SetDCBrushColor(hdc: Hdc, color: ColorRef) -> ColorRef;
    fn SetDCPenColor(hdc: Hdc, color: ColorRef) -> ColorRef;
    fn SetTextColor(hdc: Hdc, color: ColorRef) -> ColorRef;
    fn SetBkMode(hdc: Hdc, mode: i32) -> i32;
    #[cfg(feature = "gui")]
    fn SetBkColor(hdc: Hdc, color: ColorRef) -> ColorRef;
    fn FillRect(hdc: Hdc, rect: *const Rect, brush: Hbrush) -> i32;
    fn Rectangle(hdc: Hdc, left: i32, top: i32, right: i32, bottom: i32) -> i32;
    fn RoundRect(
        hdc: Hdc,
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
        width: i32,
        height: i32,
    ) -> i32;
    fn DrawTextW(hdc: Hdc, text: *const u16, count: i32, rect: *mut Rect, format: u32) -> i32;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetLastError() -> u32;
    fn GetModuleHandleW(module_name: *const u16) -> Hinstance;
}

// ---------------------------------------------------------------------------
// Compile-time layout assertions (64-bit Windows: x64 and ARM64 use the same
// pointer and handle sizes; only x64 was compiled and tested here).
// ---------------------------------------------------------------------------

#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(size_of::<WndClassExW>() == 80);
    assert!(offset_of!(WndClassExW, wnd_proc) == 8);
    assert!(offset_of!(WndClassExW, instance) == 24);
    assert!(offset_of!(WndClassExW, class_name) == 64);
    assert!(offset_of!(WndClassExW, small_icon) == 72);

    #[cfg(feature = "gui")]
    {
        assert!(size_of::<CustomDraw>() == 80);
        assert!(offset_of!(CustomDraw, stage) == 24);
        assert!(offset_of!(CustomDraw, dc) == 32);
        assert!(offset_of!(CustomDraw, bounds) == 40);
        assert!(offset_of!(CustomDraw, state) == 64);
    }

    assert!(size_of::<Msg>() == 48);
    assert!(offset_of!(Msg, message) == 8);
    assert!(offset_of!(Msg, w_param) == 16);
    assert!(offset_of!(Msg, l_param) == 24);
    assert!(offset_of!(Msg, time) == 32);
    assert!(offset_of!(Msg, pt) == 36);

    assert!(size_of::<NotifyIconDataW>() == 976);
    assert!(offset_of!(NotifyIconDataW, h_wnd) == 8);
    assert!(offset_of!(NotifyIconDataW, u_id) == 16);
    assert!(offset_of!(NotifyIconDataW, u_flags) == 20);
    assert!(offset_of!(NotifyIconDataW, u_callback_message) == 24);
    assert!(offset_of!(NotifyIconDataW, h_icon) == 32);
    assert!(offset_of!(NotifyIconDataW, sz_tip) == 40);
    assert!(offset_of!(NotifyIconDataW, dw_state) == 296);
    assert!(offset_of!(NotifyIconDataW, dw_state_mask) == 300);
    assert!(offset_of!(NotifyIconDataW, sz_info) == 304);
    assert!(offset_of!(NotifyIconDataW, u_version) == 816);
    assert!(offset_of!(NotifyIconDataW, sz_info_title) == 820);
    assert!(offset_of!(NotifyIconDataW, dw_info_flags) == 948);
    assert!(offset_of!(NotifyIconDataW, guid_item) == 952);
    assert!(offset_of!(NotifyIconDataW, h_balloon_icon) == 968);
    assert!(NOTIFYICONDATAW_V1_SIZE == 168);
    assert!(NOTIFYICONDATAW_V2_SIZE == 952);
    assert!(NOTIFYICONDATAW_V3_SIZE == 968);

    assert!(size_of::<IconInfo>() == 32);
    assert!(offset_of!(IconInfo, mask_bitmap) == 16);
    assert!(offset_of!(IconInfo, color_bitmap) == 24);
    assert!(size_of::<BitmapInfoHeader>() == 40);
    assert!(size_of::<BitmapInfo>() == 44);
    assert!(size_of::<RgbQuad>() == 4);
    assert!(size_of::<Guid>() == 16);
    assert!(size_of::<Point>() == 8);
    assert!(size_of::<Rect>() == 16);
    assert!(offset_of!(Rect, left) == 0);
    assert!(offset_of!(Rect, top) == 4);
    assert!(offset_of!(Rect, right) == 8);
    assert!(offset_of!(Rect, bottom) == 12);
};

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::align_of;

    /// Decodes the NUL-terminated prefix of a fixed-size UTF-16 buffer.
    fn wide_string(units: &[u16]) -> String {
        let end = units
            .iter()
            .position(|&unit| unit == 0)
            .unwrap_or(units.len());
        String::from_utf16(&units[..end]).expect("the wrapper writes valid UTF-16")
    }

    #[test]
    fn wnd_class_and_msg_layout_x64() {
        assert_eq!(size_of::<WndClassExW>(), 80);
        assert_eq!(align_of::<WndClassExW>(), 8);
        assert_eq!(offset_of!(WndClassExW, cb_size), 0);
        assert_eq!(offset_of!(WndClassExW, style), 4);
        assert_eq!(offset_of!(WndClassExW, wnd_proc), 8);
        assert_eq!(offset_of!(WndClassExW, class_extra), 16);
        assert_eq!(offset_of!(WndClassExW, window_extra), 20);
        assert_eq!(offset_of!(WndClassExW, instance), 24);
        assert_eq!(offset_of!(WndClassExW, icon), 32);
        assert_eq!(offset_of!(WndClassExW, cursor), 40);
        assert_eq!(offset_of!(WndClassExW, background), 48);
        assert_eq!(offset_of!(WndClassExW, menu_name), 56);
        assert_eq!(offset_of!(WndClassExW, class_name), 64);
        assert_eq!(offset_of!(WndClassExW, small_icon), 72);

        // `Option<WndProc>` is a nullable function pointer: WNDCLASSEXW must
        // stay byte-identical to the SDK struct that Windows reads.
        assert_eq!(size_of::<Option<WndProc>>(), 8);

        assert_eq!(size_of::<Msg>(), 48);
        assert_eq!(align_of::<Msg>(), 8);
        assert_eq!(offset_of!(Msg, hwnd), 0);
        assert_eq!(offset_of!(Msg, message), 8);
        assert_eq!(offset_of!(Msg, w_param), 16);
        assert_eq!(offset_of!(Msg, l_param), 24);
        assert_eq!(offset_of!(Msg, time), 32);
        assert_eq!(offset_of!(Msg, pt), 36);
        assert_eq!(size_of::<Point>(), 8);
        assert_eq!(size_of::<Hwnd>(), size_of::<HwndRaw>());
    }

    #[test]
    fn notify_icon_data_layout_x64() {
        assert_eq!(size_of::<NotifyIconDataW>(), 976);
        assert_eq!(align_of::<NotifyIconDataW>(), 8);
        assert_eq!(offset_of!(NotifyIconDataW, cb_size), 0);
        assert_eq!(offset_of!(NotifyIconDataW, h_wnd), 8);
        assert_eq!(offset_of!(NotifyIconDataW, u_id), 16);
        assert_eq!(offset_of!(NotifyIconDataW, u_flags), 20);
        assert_eq!(offset_of!(NotifyIconDataW, u_callback_message), 24);
        assert_eq!(offset_of!(NotifyIconDataW, h_icon), 32);
        assert_eq!(offset_of!(NotifyIconDataW, sz_tip), 40);
        assert_eq!(offset_of!(NotifyIconDataW, dw_state), 296);
        assert_eq!(offset_of!(NotifyIconDataW, dw_state_mask), 300);
        assert_eq!(offset_of!(NotifyIconDataW, sz_info), 304);
        assert_eq!(offset_of!(NotifyIconDataW, u_version), 816);
        assert_eq!(offset_of!(NotifyIconDataW, sz_info_title), 820);
        assert_eq!(offset_of!(NotifyIconDataW, dw_info_flags), 948);
        assert_eq!(offset_of!(NotifyIconDataW, guid_item), 952);
        assert_eq!(offset_of!(NotifyIconDataW, h_balloon_icon), 968);

        assert_eq!(size_of::<Guid>(), 16);
        assert_eq!(align_of::<Guid>(), 4);
        assert_eq!(offset_of!(Guid, data1), 0);
        assert_eq!(offset_of!(Guid, data2), 4);
        assert_eq!(offset_of!(Guid, data3), 6);
        assert_eq!(offset_of!(Guid, data4), 8);

        assert_eq!(NOTIFYICONDATAW_V1_SIZE, 168);
        assert_eq!(NOTIFYICONDATAW_V2_SIZE, 952);
        assert_eq!(NOTIFYICONDATAW_V3_SIZE, 968);
        assert_eq!(NOTIFYICONDATAW_SIZE, 976);
    }

    #[test]
    fn icon_and_dib_layouts_x64() {
        assert_eq!(size_of::<IconInfo>(), 32);
        assert_eq!(align_of::<IconInfo>(), 8);
        assert_eq!(offset_of!(IconInfo, is_icon), 0);
        assert_eq!(offset_of!(IconInfo, x_hotspot), 4);
        assert_eq!(offset_of!(IconInfo, y_hotspot), 8);
        assert_eq!(offset_of!(IconInfo, mask_bitmap), 16);
        assert_eq!(offset_of!(IconInfo, color_bitmap), 24);

        assert_eq!(size_of::<BitmapInfoHeader>(), 40);
        assert_eq!(size_of::<BitmapInfo>(), 44);
        assert_eq!(size_of::<RgbQuad>(), 4);
        assert_eq!(offset_of!(BitmapInfo, colors), 40);
        assert_eq!(offset_of!(BitmapInfoHeader, bit_count), 14);
        assert_eq!(offset_of!(BitmapInfoHeader, compression), 16);
        assert_eq!(offset_of!(BitmapInfoHeader, clr_important), 36);
    }

    #[test]
    fn notify_icon_size_tracks_the_os_structure_generation() {
        assert_eq!(notify_icon_data_size_for(4, 0), NOTIFYICONDATAW_V1_SIZE);
        assert_eq!(notify_icon_data_size_for(5, 0), NOTIFYICONDATAW_V2_SIZE);
        assert_eq!(notify_icon_data_size_for(5, 1), NOTIFYICONDATAW_V3_SIZE);
        assert_eq!(notify_icon_data_size_for(5, 2), NOTIFYICONDATAW_V3_SIZE);
        assert_eq!(notify_icon_data_size_for(6, 0), NOTIFYICONDATAW_SIZE);
        assert_eq!(notify_icon_data_size_for(10, 0), NOTIFYICONDATAW_SIZE);
        assert_eq!(notify_icon_data_size_for(11, 0), NOTIFYICONDATAW_SIZE);
        assert_eq!(notify_icon_data_size_for(99, 0), NOTIFYICONDATAW_SIZE);
    }

    #[test]
    fn notify_icon_constructor_uses_current_os_size() {
        let version = windows_version().expect("RtlGetVersion must succeed");
        assert_eq!(
            notify_icon_data_size_for(version.major, version.minor),
            notify_icon_data_size()
        );

        let data = NotifyIconDataW::new(Hwnd::null(), 42);
        assert_eq!(data.cb_size, notify_icon_data_size());
        assert!(data.cb_size >= NOTIFYICONDATAW_V2_SIZE);
        assert_eq!(data.u_id, 42);
        assert_eq!(data.u_flags, 0);
        assert!(data.h_wnd.is_null());
        assert!(data.h_icon.is_null());
        assert_eq!(zeroed_units(&data.sz_tip), 128);
        assert_eq!(zeroed_units(&data.sz_info), 256);
        assert_eq!(zeroed_units(&data.sz_info_title), 64);
        assert_eq!(data.guid_item, Guid::default());
    }

    fn zeroed_units(units: &[u16]) -> usize {
        units.iter().filter(|&&unit| unit == 0).count()
    }

    #[test]
    fn notify_icon_builder_sets_fields_and_flags() {
        let guid = Guid::from_parts(0x1122_3344, 0x5566, 0x7788, [1, 2, 3, 4, 5, 6, 7, 8]);
        let data = NotifyIconDataW::new(Hwnd::null(), 7)
            .with_guid(guid)
            .with_callback_message(WM_APP + 1)
            .with_tooltip("Physical memory: 42%")
            .with_version(NOTIFYICON_VERSION_4);

        assert_eq!(
            data.u_flags,
            NIF_GUID | NIF_MESSAGE | NIF_TIP | NIF_SHOWTIP
        );
        assert_eq!(data.guid_item, guid);
        assert_eq!(data.guid_item.data1, 0x1122_3344);
        assert_eq!(data.guid_item.data4, [1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(data.u_callback_message, WM_APP + 1);
        assert_eq!(data.u_version, NOTIFYICON_VERSION_4);
        assert_eq!(wide_string(&data.sz_tip), "Physical memory: 42%");
    }

    #[test]
    fn tooltip_truncation_is_null_terminated_and_surrogate_safe() {
        let long = "x".repeat(300);
        let data = NotifyIconDataW::new(Hwnd::null(), 1).with_tooltip(&long);
        assert_eq!(wide_string(&data.sz_tip).len(), 127);
        assert_eq!(data.sz_tip[127], 0);

        // 126 ASCII units use all room but one; the emoji pair needs two units
        // and is dropped as a whole instead of leaving a lone high surrogate.
        let boundary = format!("{}😀", "a".repeat(126));
        let data = NotifyIconDataW::new(Hwnd::null(), 1).with_tooltip(&boundary);
        let text = wide_string(&data.sz_tip);
        assert_eq!(text, "a".repeat(126));
        assert_eq!(data.sz_tip[126], 0);

        // 125 ASCII units + the emoji pair = exactly 127 units; still valid.
        let exact = format!("{}😀", "a".repeat(125));
        let data = NotifyIconDataW::new(Hwnd::null(), 1).with_tooltip(&exact);
        assert_eq!(wide_string(&data.sz_tip), exact);
        assert_eq!(data.sz_tip[127], 0);

        // Empty input writes only the terminator.
        let data = NotifyIconDataW::new(Hwnd::null(), 1).with_tooltip("");
        assert_eq!(data.sz_tip[0], 0);

        // The units path carries a &[u16] tooltip from the g2_icon presenter.
        let units: Vec<u16> = "ok: 1%".encode_utf16().collect();
        let data = NotifyIconDataW::new(Hwnd::null(), 1).with_tooltip_units(&units);
        assert_eq!(wide_string(&data.sz_tip), "ok: 1%");
        assert_eq!(data.u_flags & (NIF_TIP | NIF_SHOWTIP), NIF_TIP | NIF_SHOWTIP);
    }

    #[test]
    fn write_utf16_z_handles_empty_buffers_without_panicking() {
        let mut empty: [u16; 0] = [];
        write_utf16_z(&mut empty, "ignored".encode_utf16());
        assert!(empty.is_empty());

        let mut one: [u16; 1] = [0xFFFF];
        write_utf16_z(&mut one, "x".encode_utf16());
        assert_eq!(one, [0]);
    }

    #[test]
    fn hotkey_modifiers_match_the_sdk_bits() {
        assert_eq!(HotKeyModifiers::ALT.bits(), 0x0001);
        assert_eq!(HotKeyModifiers::CONTROL.bits(), 0x0002);
        assert_eq!(HotKeyModifiers::SHIFT.bits(), 0x0004);
        assert_eq!(HotKeyModifiers::WIN.bits(), 0x0008);
        assert_eq!(HotKeyModifiers::NOREPEAT.bits(), 0x4000);
        assert_eq!(HotKeyModifiers::default().bits(), 0);
        assert_eq!(
            (HotKeyModifiers::CONTROL | HotKeyModifiers::SHIFT | HotKeyModifiers::NOREPEAT).bits(),
            0x4006
        );
    }

    #[test]
    fn message_and_notify_action_constants_match_the_sdk() {
        assert_eq!(WM_NULL, 0x0000);
        assert_eq!(WM_CREATE, 0x0001);
        assert_eq!(WM_DESTROY, 0x0002);
        assert_eq!(WM_CLOSE, 0x0010);
        assert_eq!(WM_QUIT, 0x0012);
        assert_eq!(WM_SETTINGCHANGE, 0x001A);
        assert_eq!(WM_CONTEXTMENU, 0x007B);
        assert_eq!(WM_COMMAND, 0x0111);
        assert_eq!(WM_TIMER, 0x0113);
        assert_eq!(WM_POWERBROADCAST, 0x0218);
        assert_eq!(WM_DPICHANGED, 0x02E0);
        assert_eq!(WM_HOTKEY, 0x0312);
        assert_eq!(WM_THEMECHANGED, 0x031A);
        assert_eq!(WM_USER, 0x0400);
        assert_eq!(WM_APP, 0x8000);

        assert_eq!(NotifyIconAction::Add.raw(), 0);
        assert_eq!(NotifyIconAction::Modify.raw(), 1);
        assert_eq!(NotifyIconAction::Delete.raw(), 2);
        assert_eq!(NotifyIconAction::SetVersion.raw(), 4);

        assert_eq!(NIF_MESSAGE, 0x0001);
        assert_eq!(NIF_ICON, 0x0002);
        assert_eq!(NIF_TIP, 0x0004);
        assert_eq!(NIF_STATE, 0x0008);
        assert_eq!(NIF_INFO, 0x0010);
        assert_eq!(NIF_GUID, 0x0020);
        assert_eq!(NIF_REALTIME, 0x0040);
        assert_eq!(NIF_SHOWTIP, 0x0080);
        assert_eq!(NIS_HIDDEN, 0x0001);
        assert_eq!(NOTIFYICON_VERSION_4, 4);
    }

    #[test]
    fn read_only_system_queries_work() {
        // No window, class, timer or tray icon is created by this test: the
        // three calls below only query state that is always available.
        let cx = get_system_metrics(SM_CXSMICON);
        let cy = get_system_metrics(SM_CYSMICON);
        assert!(cx > 0 && cy > 0, "small icon metrics: {cx}x{cy}");

        let dpi = get_dpi_for_system();
        assert!((96..=960).contains(&dpi), "system DPI: {dpi}");

        let module = module_handle().expect("GetModuleHandleW(NULL) must succeed");
        assert!(!module.is_null());
    }

    #[test]
    fn rect_and_point_layout_x64() {
        assert_eq!(size_of::<Rect>(), 16);
        assert_eq!(offset_of!(Rect, left), 0);
        assert_eq!(offset_of!(Rect, top), 4);
        assert_eq!(offset_of!(Rect, right), 8);
        assert_eq!(offset_of!(Rect, bottom), 12);
        let rect = Rect::new(-1, 2, 17, 18);
        assert_eq!((rect.left, rect.top, rect.right, rect.bottom), (-1, 2, 17, 18));
        assert_eq!(size_of::<Point>(), 8);
        assert_eq!(offset_of!(Point, y), 4);
    }

    #[test]
    fn tray_menu_ids_and_labels_match_the_c_resource_ids() {
        // `src/resource.h`: IDM_TRAY_SHOW = 164, IDM_TRAY_CLEAN = 165,
        // IDM_SETTINGS = 152, IDM_TRAY_EXIT = 171.
        assert_eq!(TRAY_CMD_SHOW, 164);
        assert_eq!(TRAY_CMD_SETTINGS, 152);
        assert_eq!(TRAY_CMD_CLEAN, 165);
        assert_eq!(TRAY_CMD_EXIT, 171);
        assert_eq!(TrayCommand::ShowWindow.id(), TRAY_CMD_SHOW);
        assert_eq!(TrayCommand::Settings.id(), TRAY_CMD_SETTINGS);
        assert_eq!(TrayCommand::Clean.id(), TRAY_CMD_CLEAN);
        assert_eq!(TrayCommand::Exit.id(), TRAY_CMD_EXIT);
        assert_eq!(TrayCommand::from_id(164), Some(TrayCommand::ShowWindow));
        assert_eq!(TrayCommand::from_id(152), Some(TrayCommand::Settings));
        assert_eq!(TrayCommand::from_id(165), Some(TrayCommand::Clean));
        assert_eq!(TrayCommand::from_id(171), Some(TrayCommand::Exit));
        assert_eq!(TrayCommand::from_id(0), None);
        assert_eq!(TrayCommand::from_id(166), None);
        assert_eq!(TrayCommand::from_id(u32::MAX), None);
        assert_eq!(TrayCommand::ShowWindow.label(), "Показать окно");
        assert_eq!(TrayCommand::Settings.label(), "Настройки");
        assert_eq!(TrayCommand::Clean.label(), "Очистить");
        assert_eq!(TrayCommand::Exit.label(), "Выход");
        assert_ne!(TrayCommand::Settings.id(), TrayCommand::Clean.id());
        assert_ne!(TrayCommand::Clean.id(), TrayCommand::Exit.id());
        assert_ne!(TrayCommand::Clean.id(), 0);
        // Timeline/listing uses WM_CMD for the posted command message.
        assert_eq!(WM_CMD, WM_COMMAND);
        assert_eq!(WM_CMD, 0x0111);
    }

    #[test]
    fn tab_control_contract_matches_the_sdk() {
        assert_eq!(TCM_GETITEMCOUNT, 0x1304);
        assert_eq!(TCM_GETCURSEL, 0x130B);
        assert_eq!(TCM_SETCURSEL, 0x130C);
        assert_eq!(TCM_INSERTITEMW, 0x133E);
        assert_eq!(TCN_SELCHANGE, 0xFFFF_FDD9);
        assert_eq!(WM_NOTIFY, 0x004E);

        assert_eq!(size_of::<TcItemW>(), 40);
        assert_eq!(offset_of!(TcItemW, mask), 0);
        assert_eq!(offset_of!(TcItemW, state), 4);
        assert_eq!(offset_of!(TcItemW, state_mask), 8);
        assert_eq!(offset_of!(TcItemW, psz_text), 16);
        assert_eq!(offset_of!(TcItemW, cch_text), 24);
        assert_eq!(offset_of!(TcItemW, i_image), 28);
        assert_eq!(offset_of!(TcItemW, l_param), 32);
        assert_eq!(TCIF_TEXT, 1);

        assert_eq!(size_of::<NmHdr>(), 24);
        assert_eq!(offset_of!(NmHdr, hwnd_from), 0);
        assert_eq!(offset_of!(NmHdr, id_from), 8);
        assert_eq!(offset_of!(NmHdr, code), 16);
    }

    #[test]
    fn window_show_constants_match_the_sdk() {
        assert_eq!(SW_HIDE, 0);
        assert_eq!(SW_SHOW, 5);
        assert_eq!(SW_RESTORE, 9);
        assert_eq!(SW_SHOWNOACTIVATE, 4);
    }

    #[test]
    fn tray_menu_flags_match_the_sdk() {
        assert_eq!(TPM_LEFTBUTTON, 0x0000);
        assert_eq!(TPM_RIGHTBUTTON, 0x0002);
        assert_eq!(TPM_LEFTALIGN, 0x0000);
        assert_eq!(TPM_CENTERALIGN, 0x0004);
        assert_eq!(TPM_RIGHTALIGN, 0x0008);
        assert_eq!(TPM_TOPALIGN, 0x0000);
        assert_eq!(TPM_VCENTERALIGN, 0x0010);
        assert_eq!(TPM_BOTTOMALIGN, 0x0020);
        assert_eq!(TPM_NONOTIFY, 0x0080);
        assert_eq!(TPM_RETURNCMD, 0x0100);
        assert_eq!(MF_STRING, 0x0000);
        assert_eq!(MF_SEPARATOR, 0x0800);

        // `show_tray_menu*` must let Windows post WM_COMMAND: no RETURNCMD
        // and no NONOTIFY.
        assert_eq!(TRAY_MENU_FLAGS, TPM_LEFTBUTTON | TPM_RIGHTBUTTON);
        assert_eq!(TRAY_MENU_FLAGS & TPM_RETURNCMD, 0);
        assert_eq!(TRAY_MENU_FLAGS & TPM_NONOTIFY, 0);
    }

    #[test]
    fn icon_pass_colors_match_the_c_renderer() {
        use crate::g2_icon::FontKey;

        let text_color: ColorRef = 0x00FF_FFFF;
        let bg_color: ColorRef = 0x0040_8040;
        let white: ColorRef = 0x00FF_FFFF;
        let black: ColorRef = 0x0000_0000;
        let paint = |transparent: bool, border: bool| IconPaint {
            text_color,
            bg_color,
            transparent,
            border,
            round_corners: false,
            antialiasing: false,
            font: FontKey::default(),
        };

        // C `_app_iconcreate`: fill is always bg_color; the interior brush is
        // text_color only for a transparent icon; the border pen is
        // text_color only when a border is requested.
        let opaque = paint(false, false);
        assert_eq!(
            icon_color_pass(&opaque),
            IconPassColors { fill: bg_color, brush: bg_color, pen: bg_color, text: text_color }
        );
        let transparent = paint(true, false);
        assert_eq!(
            icon_color_pass(&transparent),
            IconPassColors { fill: bg_color, brush: text_color, pen: bg_color, text: text_color }
        );
        let bordered = paint(false, true);
        assert_eq!(
            icon_color_pass(&bordered),
            IconPassColors { fill: bg_color, brush: bg_color, pen: text_color, text: text_color }
        );
        let transparent_bordered = paint(true, true);
        assert_eq!(
            icon_color_pass(&transparent_bordered),
            IconPassColors {
                fill: bg_color,
                brush: text_color,
                pen: text_color,
                text: text_color,
            }
        );

        // C `_app_drawbackground(config.hdc_mask, WHITE, border ? BLACK :
        // WHITE, is_transparent ? WHITE : BLACK, ...)` + black text.
        assert_eq!(
            icon_mask_pass(&opaque),
            IconPassColors { fill: white, brush: black, pen: white, text: black }
        );
        assert_eq!(
            icon_mask_pass(&transparent),
            IconPassColors { fill: white, brush: white, pen: white, text: black }
        );
        assert_eq!(
            icon_mask_pass(&bordered),
            IconPassColors { fill: white, brush: black, pen: black, text: black }
        );
        assert_eq!(
            icon_mask_pass(&transparent_bordered),
            IconPassColors { fill: white, brush: white, pen: black, text: black }
        );
    }

    #[test]
    fn icon_font_quality_follows_antialiasing() {
        // C `_app_fontinit`: CLEARTYPE_QUALITY or NONANTIALIASED_QUALITY.
        assert_eq!(icon_font_quality(false), NONANTIALIASED_QUALITY);
        assert_eq!(icon_font_quality(true), CLEARTYPE_QUALITY);
        assert_eq!(icon_font_quality(false), 3);
        assert_eq!(icon_font_quality(true), 5);

        // The unsigned `FontKey::weight` is narrowed without wrapping.
        assert_eq!(icon_font_weight(400), 400);
        assert_eq!(icon_font_weight(700), 700);
        assert_eq!(icon_font_weight(0), 0);
        assert_eq!(icon_font_weight(u32::MAX), i32::MAX);
        assert_eq!(icon_font_weight(i32::MAX as u32 + 1), i32::MAX);
    }

    #[test]
    fn tray_icon_text_flags_match_the_sdk() {
        assert_eq!(DT_CENTER, 0x0000_0001);
        assert_eq!(DT_VCENTER, 0x0000_0004);
        assert_eq!(DT_SINGLELINE, 0x0000_0020);
        assert_eq!(DT_NOCLIP, 0x0000_0100);
        assert_eq!(DT_NOPREFIX, 0x0000_0800);
        assert_eq!(
            TRAY_ICON_TEXT_FLAGS,
            DT_VCENTER | DT_CENTER | DT_SINGLELINE | DT_NOCLIP | DT_NOPREFIX
        );
        assert_eq!(TRAY_ICON_TEXT_FLAGS, 0x0000_0925);
    }

    #[test]
    fn measured_tray_text_fits_three_digits_without_changing_user_font() {
        use crate::g2_icon::{IconKey, IconSettings};
        let dc = MemoryDc::new().unwrap();
        for (dpi, edge) in [(96, 16), (120, 20), (144, 24), (192, 32)] {
            let settings = IconSettings::for_dpi(dpi);
            let paint = IconKey::from_settings(&settings, Some(100)).paint_spec();
            for label in ["?", "0", "42", "99", "100"] {
                let text: Vec<_> = label.encode_utf16().collect();
                let font = fitted_icon_font(&dc, &paint, &text, edge, edge).unwrap();
                let (width, height) = icon_text_bounds(&dc, &font, &text).unwrap();
                assert!(width > 0 && height > 0 && width <= edge && height <= edge,
                    "{label} at {dpi} dpi measured {width} x {height}");
                assert_eq!(paint.font, settings.font);
            }
        }
    }

    #[test]
    fn round_rect_corner_reproduces_the_c_sizes() {
        // C: RoundRect(..., rect.right - 2, rect.right / 2).
        assert_eq!(round_rect_corner(16), (14, 8));
        assert_eq!(round_rect_corner(32), (30, 16));
        assert_eq!(round_rect_corner(64), (62, 32));
        // Degenerate widths are clamped to a positive ellipse.
        assert_eq!(round_rect_corner(1), (1, 1));
        assert_eq!(round_rect_corner(2), (1, 1));
        assert_eq!(round_rect_corner(3), (1, 1));
        assert_eq!(round_rect_corner(4), (2, 2));
    }

    #[test]
    fn tray_icon_dimensions_are_bounded() {
        assert_eq!(MAX_TRAY_ICON_DIMENSION, 1024);
        assert!(tray_icon_dimensions_valid(16, 16));
        assert!(tray_icon_dimensions_valid(1, 1));
        assert!(tray_icon_dimensions_valid(1024, 1024));
        assert!(!tray_icon_dimensions_valid(0, 16));
        assert!(!tray_icon_dimensions_valid(16, 0));
        assert!(!tray_icon_dimensions_valid(-16, 16));
        assert!(!tray_icon_dimensions_valid(1025, 16));
        assert!(!tray_icon_dimensions_valid(16, 1025));
    }

    #[test]
    fn small_icon_metrics_follow_the_requested_dpi() {
        let system = (get_system_metrics(SM_CXSMICON), get_system_metrics(SM_CYSMICON));
        assert_eq!(small_icon_size_for_dpi(0), system);
        let at_96 = small_icon_size_for_dpi(96);
        let at_144 = small_icon_size_for_dpi(144);
        let at_192 = small_icon_size_for_dpi(192);
        assert!(at_96.0 > 0 && at_96.1 > 0);
        assert!(at_144.0 > at_96.0 && at_144.1 > at_96.1);
        assert!(at_192.0 > at_144.0 && at_192.1 > at_144.1);
    }

    #[test]
    #[cfg(target_pointer_width = "64")]
    fn listview_struct_layouts_match_commctrl_x64() {
        assert_eq!(size_of::<LvColumnW>(), 56);
        assert_eq!(offset_of!(LvColumnW, psz_text), 16);
        assert_eq!(offset_of!(LvColumnW, i_sub_item), 28);
        assert_eq!(offset_of!(LvColumnW, i_image), 32);
        assert_eq!(offset_of!(LvColumnW, cx_ideal), 48);
        assert_eq!(size_of::<LvItemW>(), 88);
        assert_eq!(offset_of!(LvItemW, psz_text), 24);
        assert_eq!(offset_of!(LvItemW, l_param), 40);
        assert_eq!(offset_of!(LvItemW, pu_columns), 64);
        assert_eq!(offset_of!(LvItemW, i_group), 80);
        assert_eq!(size_of::<InitCommonControlsEx>(), 8);
    }

    #[test]
    fn listview_message_and_style_values_match_the_sdk() {
        assert_eq!(LVM_GETITEMCOUNT, 0x1004);
        assert_eq!(LVM_INSERTITEMW, 0x104D);
        assert_eq!(LVM_INSERTCOLUMNW, 0x1061);
        assert_eq!(LVM_GETITEMTEXTW, 0x1073);
        assert_eq!(LVM_SETITEMTEXTW, 0x1074);
        assert_eq!(LVM_SETEXTENDEDLISTVIEWSTYLE, 0x1036);
        assert_eq!(ICC_LISTVIEW_CLASSES, 1);
        assert_eq!(ICC_TAB_CLASSES, 8);
        assert_eq!(LVS_REPORT, 1);
        assert_eq!(LVS_SHOWSELALWAYS, 8);
        assert_eq!(LVS_NOSORTHEADER, 0x8000);
    }
}
