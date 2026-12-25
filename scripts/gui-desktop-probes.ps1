#Requires -Version 7.0
if (-not ('MemReductDesktopTest' -as [type])) {
    Add-Type -TypeDefinition @'
using System;
using System.Collections.Generic;
using System.ComponentModel;
using System.Diagnostics;
using System.Runtime.InteropServices;
using System.Text;
using System.Threading;
using System.Threading.Tasks;
using Microsoft.Win32.SafeHandles;

public static class MemReductDesktopTest {
    private const string PreviewWindowClass = "MemReduct.RsGui.Preview";
    private const uint PreviewTrayIconId = 1;
    private static readonly Guid LegacyTrayGuid = new Guid("ae9053f0-8d59-4803-9abb-74afe66b5fd2");
    private const int RareHotkeyId = 0x4D52;
    private const uint RareHotkeyModifiers = 0x4007; // NOREPEAT | SHIFT | CONTROL | ALT
    private const int HotkeyAlreadyRegistered = 1409;
    private delegate bool EnumProc(IntPtr window, IntPtr param);

    [StructLayout(LayoutKind.Sequential)]
    private struct NotifyIconIdentifier {
        public uint Size;
        public IntPtr Window;
        public uint Id;
        public Guid Guid;
    }

    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    private struct NotifyIconData {
        public uint Size;
        public IntPtr Window;
        public uint Id, Flags, Callback;
        public IntPtr Icon;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 128)] public string Tip;
        public uint State, StateMask;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 256)] public string Info;
        public uint Timeout;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 64)] public string InfoTitle;
        public uint InfoFlags;
        public Guid Guid;
        public IntPtr BalloonIcon;
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct Rect {
        public int Left, Top, Right, Bottom;
    }

    [DllImport("shell32.dll")]
    private static extern int Shell_NotifyIconGetRect(ref NotifyIconIdentifier data, out Rect rect);
    [DllImport("shell32.dll", CharSet = CharSet.Unicode)]
    private static extern bool Shell_NotifyIcon(uint message, ref NotifyIconData data);
    [DllImport("user32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern uint RegisterWindowMessage(string name);
    [DllImport("user32.dll")]
    private static extern bool EnumWindows(EnumProc callback, IntPtr param);
    [DllImport("user32.dll")]
    private static extern bool EnumChildWindows(IntPtr parent, EnumProc callback, IntPtr param);
    [DllImport("user32.dll")]
    private static extern IntPtr GetWindow(IntPtr window, uint command);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    private static extern int GetClassName(IntPtr window, StringBuilder name, int capacity);
    [DllImport("user32.dll")]
    private static extern uint GetWindowThreadProcessId(IntPtr window, out int processId);
    [DllImport("user32.dll")]
    public static extern bool IsWindowVisible(IntPtr window);
    [DllImport("user32.dll")]
    public static extern IntPtr GetDlgItem(IntPtr parent, int controlId);
    [DllImport("user32.dll")]
    private static extern int GetDlgCtrlID(IntPtr window);
    [DllImport("user32.dll")]
    private static extern bool IsChild(IntPtr parent, IntPtr window);
    [DllImport("user32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern bool PostMessage(IntPtr window, uint message, UIntPtr wparam, IntPtr lparam);
    [DllImport("user32.dll")]
    private static extern uint MapVirtualKeyW(uint code, uint kind);
    [DllImport("user32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern IntPtr SendMessageTimeout(IntPtr window, uint message, UIntPtr wparam,
        IntPtr lparam, uint flags, uint timeout, out IntPtr result);
    [DllImport("user32.dll", EntryPoint = "SendMessageTimeoutW", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern IntPtr SendMessageTimeoutText(IntPtr window, uint message, UIntPtr wparam,
        StringBuilder text, uint flags, uint timeout, out IntPtr result);
    [DllImport("user32.dll", SetLastError = true)]
    private static extern bool RegisterHotKey(IntPtr window, int id, uint modifiers, uint key);
    [DllImport("user32.dll", SetLastError = true)]
    private static extern bool UnregisterHotKey(IntPtr window, int id);
    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern SafeProcessHandle OpenProcess(uint access, bool inherit, int processId);
    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern bool QueryFullProcessImageName(SafeProcessHandle process, uint flags,
        StringBuilder filename, ref int length);
    [DllImport("advapi32.dll", SetLastError = true)]
    private static extern bool OpenProcessToken(SafeProcessHandle process, uint access, out SafeAccessTokenHandle token);
    [DllImport("advapi32.dll", SetLastError = true)]
    private static extern bool GetTokenInformation(SafeAccessTokenHandle token, int informationClass,
        out int information, int size, out int returnedLength);

    public static bool IsElevated(SafeProcessHandle process) {
        const uint TOKEN_QUERY = 8;
        const int TokenElevation = 20;
        if (!OpenProcessToken(process, TOKEN_QUERY, out SafeAccessTokenHandle token)) {
            throw new Win32Exception(Marshal.GetLastWin32Error());
        }
        using (token) {
            if (!GetTokenInformation(token, TokenElevation, out int elevated, sizeof(int), out _)) {
                throw new Win32Exception(Marshal.GetLastWin32Error());
            }
            return elevated != 0;
        }
    }

    private static int RegisterRareHotkey(uint key) {
        if (key < 0x78 || key > 0x7A) { // F9 through F11
            throw new ArgumentOutOfRangeException(nameof(key));
        }
        if (RegisterHotKey(IntPtr.Zero, RareHotkeyId, RareHotkeyModifiers, key)) {
            return 0;
        }
        int error = Marshal.GetLastWin32Error();
        if (error == 0) {
            throw new InvalidOperationException("RegisterHotKey failed without a Win32 error.");
        }
        return error;
    }

    private static void UnregisterRareHotkey() {
        if (!UnregisterHotKey(IntPtr.Zero, RareHotkeyId)) {
            throw new Win32Exception(Marshal.GetLastWin32Error());
        }
    }

    public static bool IsRareHotkeyFree(uint key) {
        int error = RegisterRareHotkey(key);
        if (error == HotkeyAlreadyRegistered) {
            return false;
        }
        if (error != 0) {
            throw new Win32Exception(error);
        }
        UnregisterRareHotkey();
        return true;
    }

    public sealed class RareHotkeyReservation : IDisposable {
        private readonly ManualResetEventSlim release = new ManualResetEventSlim();
        private readonly Thread owner;
        private Exception failure;

        public RareHotkeyReservation(uint key) {
            var ready = new TaskCompletionSource<Exception>();
            owner = new Thread(() => {
                try {
                    int error = RegisterRareHotkey(key);
                    if (error != 0) {
                        throw new Win32Exception(error);
                    }
                } catch (Exception error) {
                    ready.SetResult(error);
                    return;
                }
                ready.SetResult(null);
                // This thread owns the reservation and does not dispatch keyboard messages.
                release.Wait();
                try {
                    UnregisterRareHotkey();
                } catch (Exception error) {
                    failure = error;
                }
            }) { IsBackground = true };
            owner.Start();
            Exception registrationError = ready.Task.GetAwaiter().GetResult();
            if (registrationError != null) {
                owner.Join();
                release.Dispose();
                throw registrationError;
            }
        }

        public void Dispose() {
            release.Set();
            owner.Join();
            release.Dispose();
            if (failure != null) {
                throw failure;
            }
        }
    }

    private static bool HasClass(IntPtr window, string name) {
        var buffer = new StringBuilder(128);
        return GetClassName(window, buffer, buffer.Capacity) != 0 &&
            string.Equals(buffer.ToString(), name, StringComparison.OrdinalIgnoreCase);
    }

    private static bool OwnedBy(IntPtr window, int processId) {
        int actual;
        return GetWindowThreadProcessId(window, out actual) != 0 && actual == processId;
    }

    private static void RequirePreviewMainWindow(IntPtr window, int processId) {
        const uint GW_OWNER = 4;
        if (!OwnedBy(window, processId) || !HasClass(window, PreviewWindowClass) ||
            GetWindow(window, GW_OWNER) != IntPtr.Zero) {
            throw new InvalidOperationException("The tray target is not the test process main window.");
        }
    }

    private static NotifyIconIdentifier PreviewTrayId(IntPtr window, int processId) {
        RequirePreviewMainWindow(window, processId);
        return new NotifyIconIdentifier {
            Size = (uint)Marshal.SizeOf<NotifyIconIdentifier>(), Window = window, Id = PreviewTrayIconId
        };
    }

    public static bool HasTrayIcon(IntPtr window, int processId) {
        var id = PreviewTrayId(window, processId);
        return Shell_NotifyIconGetRect(ref id, out _) == 0;
    }

    public sealed class TrayRectQuery {
        public double StartMs, DurationMs;
        public string HResult;
    }

    public sealed class TrayRemoval {
        public bool DeleteAccepted, Absent;
        public double DeleteMs, WaitMs, MaxQueryMs;
        public string LastHResult;
        public readonly List<TrayRectQuery> Queries = new List<TrayRectQuery>();
    }

    // Keep the first GetRect next to the single DELETE. Subsequent queries
    // use the ordinary polling interval. Their origin is the return of DELETE.
    public static TrayRemoval RemoveTrayIcon(IntPtr window, int processId, int pollMs, int timeoutMs) {
        if (pollMs <= 0 || timeoutMs <= 0) throw new ArgumentOutOfRangeException();
        var id = PreviewTrayId(window, processId);
        var data = new NotifyIconData {
            Size = (uint)Marshal.SizeOf<NotifyIconData>(), Window = window, Id = PreviewTrayIconId
        };
        var trace = new TrayRemoval();
        const uint NIM_DELETE = 2;
        var timer = Stopwatch.StartNew();
        trace.DeleteAccepted = Shell_NotifyIcon(NIM_DELETE, ref data);
        trace.DeleteMs = timer.Elapsed.TotalMilliseconds;
        if (!trace.DeleteAccepted) return trace;
        timer.Restart();
        do {
            RequirePreviewMainWindow(window, processId);
            double start = timer.Elapsed.TotalMilliseconds;
            int hr = Shell_NotifyIconGetRect(ref id, out _);
            double end = timer.Elapsed.TotalMilliseconds;
            trace.LastHResult = $"0x{hr:X8}";
            trace.MaxQueryMs = Math.Max(trace.MaxQueryMs, end - start);
            trace.Queries.Add(new TrayRectQuery {
                StartMs = start, DurationMs = end - start, HResult = trace.LastHResult
            });
            if (end >= timeoutMs) break;
            if (hr != 0) {
                trace.Absent = true;
                break;
            }
            Thread.Sleep(pollMs);
        } while (timer.ElapsedMilliseconds < timeoutMs);
        trace.WaitMs = timer.Elapsed.TotalMilliseconds;
        return trace;
    }

    public static uint GetTaskbarCreatedMessage() {
        uint message = RegisterWindowMessage("TaskbarCreated");
        if (message == 0) {
            throw new Win32Exception(Marshal.GetLastWin32Error());
        }
        return message;
    }

    public static IntPtr FindWindow(int processId, IntPtr owner) {
        return FindOwnedWindow(processId, owner, PreviewWindowClass);
    }

    public static string ReadProcessImagePath(int processId) {
        const uint PROCESS_QUERY_LIMITED_INFORMATION = 0x1000;
        using (var process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, processId)) {
            if (process.IsInvalid) {
                throw new Win32Exception(Marshal.GetLastWin32Error());
            }
            var filename = new StringBuilder(32768);
            int length = filename.Capacity;
            if (!QueryFullProcessImageName(process, 0, filename, ref length)) {
                throw new Win32Exception(Marshal.GetLastWin32Error());
            }
            return filename.ToString();
        }
    }

    public static IntPtr FindLegacyMainWindow(int processId) {
        if (processId <= 0) {
            throw new ArgumentOutOfRangeException(nameof(processId));
        }
        const int IDC_LISTVIEW = 102;
        const int IDC_CLEAN = 103;
        return FindOwnedWindow(processId, IntPtr.Zero, "#32770", window =>
            HasClass(GetDlgItem(window, IDC_LISTVIEW), "SysListView32") &&
            HasClass(GetDlgItem(window, IDC_CLEAN), "Button"));
    }

    public static bool HasLegacyTrayIcon(IntPtr window, int processId) {
        if (window == IntPtr.Zero || FindLegacyMainWindow(processId) != window) {
            return false;
        }
        var data = new NotifyIconIdentifier {
            Size = (uint)Marshal.SizeOf<NotifyIconIdentifier>(), Window = window, Guid = LegacyTrayGuid
        };
        Rect rect;
        return Shell_NotifyIconGetRect(ref data, out rect) == 0;
    }

    public static IntPtr FindOwnedDialog(int processId, IntPtr owner) {
        if (owner == IntPtr.Zero || !OwnedBy(owner, processId)) {
            return IntPtr.Zero;
        }
        return FindOwnedWindow(processId, owner, "#32770");
    }

    public static void PostFunctionKey(IntPtr window, uint key, int processId) {
        RequirePreviewMainWindow(window, processId);
        if (key != 0x70 && key != 0x71) {
            throw new ArgumentOutOfRangeException(nameof(key), "Use the F1 or F2 accelerator.");
        }
        uint scanCode = MapVirtualKeyW(key, 0); // MAPVK_VK_TO_VSC
        if (scanCode == 0) {
            throw new InvalidOperationException("The selected key has no scan code.");
        }
        var packedKey = new IntPtr((int)((scanCode << 16) | 1));
        if (!PostMessage(window, 0x0100, new UIntPtr(key), packedKey)) {
            throw new Win32Exception(Marshal.GetLastWin32Error());
        }
    }

    private static IntPtr FindOwnedWindow(int processId, IntPtr owner, string className,
        Func<IntPtr, bool> matches = null) {
        IntPtr found = IntPtr.Zero;
        EnumWindows((window, param) => {
            const uint GW_OWNER = 4;
            if ((processId == 0 || OwnedBy(window, processId)) &&
                GetWindow(window, GW_OWNER) == owner && HasClass(window, className) &&
                (matches == null || matches(window))) {
                found = window;
                return false;
            }
            return true;
        }, IntPtr.Zero);
        return found;
    }

    public static IntPtr FindControl(IntPtr parent, string name) {
        return FindControl(parent, name, 0);
    }

    public static IntPtr FindControl(IntPtr parent, string name, int controlId) {
        if (parent == IntPtr.Zero) {
            return IntPtr.Zero;
        }
        IntPtr found = IntPtr.Zero;
        EnumChildWindows(parent, (window, param) => {
            if (HasClass(window, name) && (controlId == 0 || GetDlgCtrlID(window) == controlId)) {
                found = window;
                return false;
            }
            return true;
        }, IntPtr.Zero);
        return found;
    }

    public static string FindOwnedStaticText(IntPtr parent, int processId, string prefix) {
        if (!OwnedBy(parent, processId) || !HasClass(parent, PreviewWindowClass)) {
            throw new InvalidOperationException("The text target does not belong to the test GUI.");
        }
        string found = null;
        EnumChildWindows(parent, (window, param) => {
            if (!OwnedBy(window, processId) || !HasClass(window, "Static")) {
                return true;
            }
            const uint WM_GETTEXT = 0x000D;
            const uint SMTO_ABORTIFHUNG = 2;
            var text = new StringBuilder(512);
            if (SendMessageTimeoutText(window, WM_GETTEXT, new UIntPtr((uint)text.Capacity), text,
                SMTO_ABORTIFHUNG, 1000, out _) != IntPtr.Zero &&
                text.ToString().StartsWith(prefix, StringComparison.Ordinal)) {
                found = text.ToString();
                return false;
            }
            return true;
        }, IntPtr.Zero);
        return found;
    }

    public static long Send(IntPtr window, uint message, uint value, int processId) {
        return Send(window, message, value, processId, IntPtr.Zero);
    }

    public static long Send(IntPtr window, uint message, uint value, int processId, IntPtr control) {
        const uint SMTO_ABORTIFHUNG = 2;
        return SendOwnedMessage(window, message, value, processId, control, SMTO_ABORTIFHUNG, 5000);
    }

    public static long SendAndWait(IntPtr window, uint message, uint value, int processId,
        IntPtr control, uint timeoutMs) {
        const uint SMTO_ERRORONEXIT = 0x20;
        return SendOwnedMessage(window, message, value, processId, control, SMTO_ERRORONEXIT, timeoutMs);
    }

    private static long SendOwnedMessage(IntPtr window, uint message, uint value, int processId,
        IntPtr control, uint flags, uint timeoutMs) {
        if (!OwnedBy(window, processId)) {
            throw new InvalidOperationException("Message target does not belong to the test process.");
        }
        if (control != IntPtr.Zero && (!OwnedBy(control, processId) || !IsChild(window, control))) {
            throw new InvalidOperationException("Command source is not a child of the test GUI.");
        }
        IntPtr result;
        if (SendMessageTimeout(window, message, new UIntPtr(value), control, flags,
            timeoutMs, out result) == IntPtr.Zero) {
            int error = Marshal.GetLastWin32Error();
            string context = $"Test window did not answer message 0x{message:x} within the {timeoutMs} ms limit.";
            if (error == 0) {
                throw new TimeoutException(context);
            }
            throw new Win32Exception(error, $"{context} {new Win32Exception(error).Message}");
        }
        return result.ToInt64();
    }

    public static void Post(IntPtr window, uint message, uint command, int processId) {
        if (!OwnedBy(window, processId) || !HasClass(window, PreviewWindowClass)) {
            throw new InvalidOperationException("Message target does not belong to the test GUI.");
        }
        if (!PostMessage(window, message, new UIntPtr(command), IntPtr.Zero)) {
            throw new Win32Exception(Marshal.GetLastWin32Error());
        }
    }
}
'@
}

