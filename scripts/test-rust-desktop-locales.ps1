#Requires -Version 7.0
<#
.SYNOPSIS
    Exercises language Apply in an ordinary native Rust Release GUI under TEMP.
.DESCRIPTION
    Use build-rust.ps1 output and its build-info.json, or provide the original
    application ZIP and its pinned commit to verify the shipped EXE and catalog.
    The runner copies the same bin/memreduct.lng that package-rust-preview.ps1
    ships, then records exact Unicode captions and dashboard labels, the
    saved Language, RTL bits, and the live native tray popup entries.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Exe,
    [Parameter(Mandatory)][string]$ReportPath,
    [string]$PackagePath,
    [ValidatePattern('^[0-9a-f]{40}$')][string]$Commit
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'memreduct-paths.ps1')
. (Join-Path $PSScriptRoot 'gui-desktop-probes.ps1')

if (-not ('MemReductDesktopLocaleTest' -as [type])) {
    Add-Type -TypeDefinition @'
using System;
using System.ComponentModel;
using System.Runtime.InteropServices;
using System.Text;

public static class MemReductDesktopLocaleTest {
    private delegate bool EnumWindowProc(IntPtr window, IntPtr param);

    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    private struct MenuItemInfo {
        public uint Size, Mask, Type, State, Id;
        public IntPtr SubMenu, CheckedBitmap, UncheckedBitmap, ItemData;
        public IntPtr Text;
        public uint TextLength;
        public IntPtr ItemBitmap;
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct GuiThreadInfo {
        public uint Size, Flags;
        public IntPtr Active, Focus, Capture, MenuOwner, MoveSize, Caret;
        public int CaretLeft, CaretTop, CaretRight, CaretBottom;
    }

    public sealed class MenuEntry {
        public string Kind { get; set; }
        public int Id { get; set; }
        public string Label { get; set; }
        public bool Checked { get; set; }
        public bool Enabled { get; set; }
        public MenuEntry[] Children { get; set; }
    }

    [DllImport("user32.dll")]
    private static extern uint GetWindowThreadProcessId(IntPtr window, out int processId);
    [DllImport("user32.dll", SetLastError = true)]
    private static extern bool GetGUIThreadInfo(uint thread, ref GuiThreadInfo info);
    [DllImport("user32.dll")]
    private static extern bool EnumThreadWindows(uint threadId, EnumWindowProc callback, IntPtr param);
    [DllImport("user32.dll")]
    private static extern bool IsWindowVisible(IntPtr window);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    private static extern int GetClassName(IntPtr window, StringBuilder name, int capacity);
    [DllImport("user32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern bool PostMessage(IntPtr window, uint message, UIntPtr value, IntPtr parameter);
    [DllImport("user32.dll", EntryPoint = "SendMessageTimeoutW", SetLastError = true)]
    private static extern IntPtr ReadMessage(IntPtr window, uint message, UIntPtr value,
        IntPtr parameter, uint flags, uint timeout, out IntPtr result);
    [DllImport("user32.dll", SetLastError = true)]
    private static extern int GetMenuItemCount(IntPtr menu);
    [DllImport("user32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern bool GetMenuItemInfo(IntPtr menu, uint index, bool byPosition, ref MenuItemInfo info);

    [DllImport("user32.dll", EntryPoint = "GetWindowLongW", SetLastError = true)]
    private static extern int GetWindowLong(IntPtr window, int index);

    [DllImport("user32.dll", EntryPoint = "SendMessageTimeoutW", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern IntPtr ReadText(IntPtr window, uint message, UIntPtr value,
        StringBuilder text, uint flags, uint timeout, out IntPtr result);

    private static uint RequireOwnedWindow(IntPtr window, int processId) {
        uint thread = GetWindowThreadProcessId(window, out int actual);
        if (thread == 0 || actual != processId) {
            throw new InvalidOperationException("Window target does not belong to the test process.");
        }
        return thread;
    }

    public static void OpenTrayMenu(IntPtr main, int processId) {
        RequireOwnedWindow(main, processId);
        const uint TRAY_CALLBACK_MSG = 0x8001;
        const uint TRAY_ICON_ID = 1;
        const int WM_CONTEXTMENU = 0x007B;
        // Legacy callback layout uses the current cursor anchor without moving the pointer.
        if (!PostMessage(main, TRAY_CALLBACK_MSG, new UIntPtr(TRAY_ICON_ID), new IntPtr(WM_CONTEXTMENU))) {
            throw new Win32Exception(Marshal.GetLastWin32Error());
        }
    }

    public static IntPtr FindVisiblePopup(IntPtr main, int processId) {
        uint thread = RequireOwnedWindow(main, processId);
        IntPtr found = IntPtr.Zero;
        var className = new StringBuilder(32);
        EnumThreadWindows(thread, (window, _) => {
            if (IsWindowVisible(window) && GetClassName(window, className, className.Capacity) != 0 &&
                className.ToString() == "#32768") {
                found = window;
                return false;
            }
            return true;
        }, IntPtr.Zero);
        if (found != IntPtr.Zero) {
            RequireOwnedWindow(found, processId);
        }
        return found;
    }

    public static bool IsInMenuMode(IntPtr main, int processId) {
        const uint GUI_INMENUMODE = 4, GUI_SYSTEMMENUMODE = 8, GUI_POPUPMENUMODE = 16;
        uint thread = RequireOwnedWindow(main, processId);
        var info = new GuiThreadInfo { Size = (uint)Marshal.SizeOf<GuiThreadInfo>() };
        if (!GetGUIThreadInfo(thread, ref info)) {
            throw new Win32Exception(Marshal.GetLastWin32Error());
        }
        return (info.Flags & (GUI_INMENUMODE | GUI_SYSTEMMENUMODE | GUI_POPUPMENUMODE)) != 0;
    }

    public static MenuEntry[] ReadPopup(IntPtr popup, int processId) {
        RequireOwnedWindow(popup, processId);
        const uint MN_GETHMENU = 0x01E1;
        const uint SMTO_ABORTIFHUNG = 2;
        if (ReadMessage(popup, MN_GETHMENU, UIntPtr.Zero, IntPtr.Zero, SMTO_ABORTIFHUNG,
            1000, out IntPtr menu) == IntPtr.Zero) {
            throw new Win32Exception(Marshal.GetLastWin32Error());
        }
        if (menu == IntPtr.Zero) {
            throw new InvalidOperationException("No menu handle returned by the native popup.");
        }
        return ReadMenu(menu, 0);
    }

    private static MenuEntry[] ReadMenu(IntPtr menu, int depth) {
        const uint MIIM_STATE = 0x01, MIIM_ID = 0x02, MIIM_SUBMENU = 0x04, MIIM_STRING = 0x40, MIIM_FTYPE = 0x100;
        const uint MFT_SEPARATOR = 0x0800, MFS_CHECKED = 0x08, MFS_DISABLED = 0x03;
        const int TextCapacity = 1024;
        int count = GetMenuItemCount(menu);
        if (count < 0) {
            throw new Win32Exception(Marshal.GetLastWin32Error());
        }
        if (depth > 4 || count > 100) {
            throw new InvalidOperationException("Unexpected native menu size.");
        }
        var items = new MenuEntry[count];
        IntPtr buffer = Marshal.AllocHGlobal(TextCapacity * sizeof(char));
        try {
            for (uint index = 0; index < count; index++) {
                var info = new MenuItemInfo {
                    Size = (uint)Marshal.SizeOf<MenuItemInfo>(),
                    Mask = MIIM_STATE | MIIM_ID | MIIM_SUBMENU | MIIM_STRING | MIIM_FTYPE,
                    Text = buffer,
                    TextLength = TextCapacity
                };
                if (!GetMenuItemInfo(menu, index, true, ref info)) {
                    throw new Win32Exception(Marshal.GetLastWin32Error());
                }
                bool separator = (info.Type & MFT_SEPARATOR) != 0;
                bool submenu = info.SubMenu != IntPtr.Zero;
                if (!separator && info.TextLength >= TextCapacity - 1) {
                    throw new InvalidOperationException("Native menu label exceeds the read buffer.");
                }
                items[index] = new MenuEntry {
                    Kind = separator ? "separator" : submenu ? "submenu" : "command",
                    Id = separator || submenu ? 0 : (int)info.Id,
                    Label = separator ? "" : Marshal.PtrToStringUni(buffer, (int)info.TextLength),
                    Checked = !separator && (info.State & MFS_CHECKED) != 0,
                    Enabled = !separator && (info.State & MFS_DISABLED) == 0,
                    Children = submenu ? ReadMenu(info.SubMenu, depth + 1) : Array.Empty<MenuEntry>()
                };
            }
        } finally {
            Marshal.FreeHGlobal(buffer);
        }
        return items;
    }

    public static int RtlStyle(IntPtr window, int processId) {
        RequireOwnedWindow(window, processId);
        const int GWL_EXSTYLE = -20;
        const int RTL_STYLE = 0x00402000; // WS_EX_LAYOUTRTL | WS_EX_RTLREADING
        int style = GetWindowLong(window, GWL_EXSTYLE);
        if (style == 0 && Marshal.GetLastWin32Error() != 0) {
            throw new Win32Exception(Marshal.GetLastWin32Error());
        }
        return style & RTL_STYLE;
    }

    private static string Text(IntPtr window, int processId, uint message, uint value, int capacity) {
        RequireOwnedWindow(window, processId);
        var buffer = new StringBuilder(capacity);
        const uint SMTO_ABORTIFHUNG = 2;
        if (ReadText(window, message, new UIntPtr(value), buffer, SMTO_ABORTIFHUNG,
            1000, out IntPtr copied) == IntPtr.Zero) {
            throw new Win32Exception(Marshal.GetLastWin32Error());
        }
        if (copied.ToInt64() < 0 || copied.ToInt64() != buffer.Length) {
            throw new InvalidOperationException("The text read did not return the full string.");
        }
        return buffer.ToString();
    }

    public static string Caption(IntPtr window, int processId) {
        const uint WM_GETTEXT = 0x000D;
        return Text(window, processId, WM_GETTEXT, 1024, 1024);
    }

    public static string ComboItem(IntPtr window, int processId, uint index, int length) {
        const uint CB_GETLBTEXT = 0x0148;
        return Text(window, processId, CB_GETLBTEXT, index, length + 1);
    }
}
'@
}

$wmCommand = 0x0111
$settingsId = 152
$elevationId = 203
$exitId = 171
$applyId = 201
$languageComboId = 2303
$cbGetCount = 0x0146
$cbGetLbTextLen = 0x0149
$cbSetCurSel = 0x014E
$timeoutMs = 10000

function Wait-VisiblePreviewWindow([Diagnostics.Process]$Process, [IntPtr]$Owner) {
    $timer = [Diagnostics.Stopwatch]::StartNew()
    do {
        if ($Process.HasExited) { throw "GUI exited with code $($Process.ExitCode)" }
        $window = [MemReductDesktopTest]::FindWindow($Process.Id, $Owner)
        if ([MemReductDesktopTest]::IsWindowVisible($window)) { return $window }
        Start-Sleep -Milliseconds 20
    } while ($timer.ElapsedMilliseconds -lt $timeoutMs)
    throw "Timed out waiting for the preview window owned by HWND $Owner"
}

function Get-TrayPopupEntries {
    $wmCancelMode = 0x001F
    [MemReductDesktopLocaleTest]::OpenTrayMenu($main, $process.Id)
    try {
        $timer = [Diagnostics.Stopwatch]::StartNew()
        do {
            $popup = [MemReductDesktopLocaleTest]::FindVisiblePopup($main, $process.Id)
            if ($popup -ne [IntPtr]::Zero) {
                return [MemReductDesktopLocaleTest]::ReadPopup($popup, $process.Id)
            }
            Start-Sleep -Milliseconds 10
        } while ($timer.ElapsedMilliseconds -lt $timeoutMs)
        throw 'Timed out waiting for the test process native tray popup.'
    }
    finally {
        [MemReductDesktopTest]::Post($main, $wmCancelMode, 0, $process.Id)
        $timer = [Diagnostics.Stopwatch]::StartNew()
        do {
            $closed = [MemReductDesktopLocaleTest]::FindVisiblePopup($main, $process.Id) -eq [IntPtr]::Zero -and
                -not [MemReductDesktopLocaleTest]::IsInMenuMode($main, $process.Id)
            if ($closed) { break }
            Start-Sleep -Milliseconds 10
        } while ($timer.ElapsedMilliseconds -lt $timeoutMs)
        if (-not $closed) {
            throw 'The test GUI did not leave tray menu mode after WM_CANCELMODE.'
        }
        # A popup can disappear before TrackPopupMenu finishes unwinding.
        $null = [MemReductDesktopTest]::SendAndWait($main, 0, 0, $process.Id, [IntPtr]::Zero, $timeoutMs)
    }
}

function New-TrayMenuEntry(
    [int]$Id = 0, [string]$Label = '', [bool]$Checked = $false, [bool]$Enabled = $true,
    [MemReductDesktopLocaleTest+MenuEntry[]]$Children = @()
) {
    $entry = [MemReductDesktopLocaleTest+MenuEntry]::new()
    $entry.Kind = if ($Children.Count) { 'submenu' } elseif ($Id) { 'command' } else { 'separator' }
    $entry.Id = $Id
    $entry.Label = $Label
    $entry.Checked = $Checked
    $entry.Enabled = $Enabled -and $entry.Kind -ne 'separator'
    $entry.Children = $Children
    return $entry
}

function Get-ExpectedTrayPopupEntries($Labels, [string]$Language) {
    # Preview tray menu with a portable profile containing only 0x01 and 0x80.
    # Ordinary-token regions and numeric presets are disabled. Both triggers are off.
    $separator = New-TrayMenuEntry
    $regions = @(
        New-TrayMenuEntry 172 $Labels['091'] $true $false
        New-TrayMenuEntry 173 $Labels['092'] $false $false
        New-TrayMenuEntry 174 $Labels['093'] $true $false
        New-TrayMenuEntry 177 $Labels['096'] $false $false
        New-TrayMenuEntry 176 ($Labels['095'] + '*') $false $false
        New-TrayMenuEntry 175 ($Labels['094'] + '*') $false $false
        New-TrayMenuEntry 178 ($Labels['097'] + ' (win8.1+)') $false $false
        New-TrayMenuEntry 179 ($Labels['098'] + ' (win10+)') $false $false
    )
    $threshold = @(
        New-TrayMenuEntry 166 $Labels['013'] $true
        $separator
        foreach ($value in @(10, 20, 30, 40, 50, 60, 70, 80, 88, 89, 90, 91, 92)) {
            New-TrayMenuEntry (2000 + $value) "$value%" $false $false
        }
    )
    $interval = @(
        New-TrayMenuEntry 167 $Labels['013'] $true
        $separator
        foreach ($value in @(10, 20, 28, 29, 30, 31, 32, 40, 50, 60, 70, 80)) {
            $unit = if ($Language -ceq 'Русский') { 'мин.' } else { 'min.' }
            New-TrayMenuEntry (3000 + $value) "$value $unit" $false $false
        }
    )
    $russian = $Language -ceq 'Русский'
    $thresholdLabels = @{
        'English' = @('Clean when above', 'Clean at or above')
        'العربية' = @('نظف عندما يكون أكبر من', 'تنظيف عند بلوغ النسبة')
        'Български' = @('Почистване над', 'Почистване от')
        'Català' = @('Netejar per sobre de', 'Neteja a partir de')
        '中文（繁體）' = @('清理 當超過(%)', '用量達到門檻時清理')
        'Čeština' = @('Vyčistit, pokud je větší než', 'Vyčistit při dosažení')
        'Nederlands' = @('Schoon boven de', 'Opschonen vanaf')
        'Français' = @('Nettoyer lorsque supérieur à', 'Nettoyer à partir de')
        'Deutsch' = @('Bereinigen, wenn übervoll', 'Bereinigen ab')
        'עברית' = @('נקה כשהזיכרון מעל', 'ניקוי החל מ־')
        'Bahasa Indonesia' = @('Bersihkan ketika lewati...', 'Bersihkan mulai dari')
        'Italiano' = @('Pulisci quando è superiore al', 'Pulisci a partire da')
        'Polski' = @('Czyść Kiedy przekroczy', 'Czyść po osiągnięciu')
        'Português do Brasil' = @('Limpar acima de', 'Limpar a partir de')
        'Português' = @('Limpar quando superior a', 'Limpar a partir de')
        'Română' = @('Curata cand este peste', 'Curățare de la')
        'Русский' = @('Очистка при заполнении', 'Очистка при загрузке от')
        'Српски (ћирилица)' = @('Очисти када пребаци', 'Очисти када достигне')
        'Srpski (latinica)' = @('Očisti kada prebaci', 'Očisti kada dostigne')
        'Slovenčina' = @('Vyčistiť ak je väčšie ako', 'Vyčistiť pri dosiahnutí')
        'Español' = @('Limpiar por encima de', 'Limpiar a partir de')
        'Svenska' = @('Rensa vid mer än', 'Rensa från och med')
        'Türkçe' = @('Yukarıdayken temizle', 'Bu orana ulaşınca temizle')
        'Українська' = @('Очищення при заповненні', 'Очищення за навантаження від')
    }
    $thresholdTitle = $Labels['015']
    if ($thresholdLabels.ContainsKey($Language) -and $thresholdTitle -ceq $thresholdLabels[$Language][0]) {
        $thresholdTitle = $thresholdLabels[$Language][1]
    }
    $areas = if ($russian) { 'Области в профиле' } elseif ($Language -ceq 'English') { 'Saved memory areas' } else { $Labels['014'] }
    $watch = if ($russian) { 'Наблюдать за правилами без автоочистки' } else { 'Observe rules without auto cleanup' }
    $pause = if ($russian) { 'Приостановить автоочистку' } else { 'Pause auto cleanup' }
    @(
        New-TrayMenuEntry 164 $Labels['012']
        $separator
        New-TrayMenuEntry 165 $Labels['017']
        $separator
        New-TrayMenuEntry -Label $areas -Children $regions
        New-TrayMenuEntry -Label $thresholdTitle -Children $threshold
        New-TrayMenuEntry -Label $Labels['016'] -Children $interval
        New-TrayMenuEntry 206 $watch
        New-TrayMenuEntry 207 $pause
        $separator
        New-TrayMenuEntry 168 ($Labels['004'] + '...')
        $separator
        New-TrayMenuEntry 169 $Labels['008']
        New-TrayMenuEntry 170 $Labels['010']
        $separator
        New-TrayMenuEntry 171 $Labels['005']
    )
}

function Wait-FreshMemoryTitles([string]$Language) {
    # A slow sample adds an age suffix and shortens the commit title. Compare
    # the complete first fresh set, without stripping suffixes or reading it again.
    $timer = [Diagnostics.Stopwatch]::StartNew()
    do {
        $titles = @(foreach ($control in $memoryTitles) {
            [MemReductDesktopLocaleTest]::Caption($control, $process.Id)
        })
        if (!($titles -cmatch ' · (?:stale [0-9]+\+?[smhd]|устар\. [0-9]+\+?[смчд])\z')) {
            return $titles
        }
        Start-Sleep -Milliseconds 100
    } while ($timer.ElapsedMilliseconds -lt $timeoutMs)
    throw "Timed out waiting for fresh dashboard titles for $Language."
}

function Get-LocaleResult([string]$Language, $Expected, [string]$ExpectedSaved, [int]$ExpectedStyle, [string]$Phase) {
    $russian = $Language -ceq 'Русский'
    $physical = if ($russian) { 'Оперативная память' } else { $Expected['018'] }
    # Only the original catalog strings have a preview override. Preserve custom labels.
    $pagefile = $Expected["019"]
    $translations = @{
        "English" = @("Pagefile", "Pagefile on disk")
        "Русский" = @("Файл подкачки", "Файл подкачки на диске")
        "العربية" = @("الذاكرة الظاهرية", "ملف ترحيل الصفحات")
        "Български" = @("Виртуална памет", "Файл за виртуална памет")
        "Català" = @("Memoria virtual", "Fitxer de paginació")
        "中文（简体）" = @("虚拟内存", "分页文件")
        "中文（繁體）" = @("虛擬記憶體", "分頁檔")
        "Čeština" = @("Virtuální paměť", "Stránkovací soubor")
        "Nederlands" = @("Virtueel gehugen", "Wisselbestand")
        "Français" = @("Mémoire virtuelle", "Fichier d’échange")
        "Deutsch" = @("Ausgelagerte Dateien", "Auslagerungsdatei")
        "עברית" = @("זיכרון וירטואלי", "קובץ החלפה")
        "日本語" = @("仮想メモリ", "ページ ファイル")
        "Қазақша" = @("Виртуалды жады", "Беттеу файлы")
        "한국어" = @("가상 메모리", "페이징 파일")
        "Română" = @("Memorie virtuala", "Fișier de paginare")
        "Српски (ћирилица)" = @("Виртуална меморија", "Датотека страничења")
        "Srpski (latinica)" = @("Virtualna memorija", "Datoteka straničenja")
        "Slovenčina" = @("Virtuálna pamäť", "Stránkovací súbor")
        "Español" = @("Memoria virtual (paginada)", "Archivo de paginación")
        "Tiếng Việt" = @("Pagefile", "Pagefile on disk")
    }
    if ($translations.ContainsKey($Language) -and $pagefile -ceq $translations[$Language][0]) {
        $pagefile = $translations[$Language][1]
    }
    $cache = $Expected["020"]
    $translations = @{
        "English" = @("System working set", "System cache")
        "Български" = @("Работен пакет на системата", "Системен кеш")
        "Català" = @("Conjunt de treball del sistema", "Memòria cau del sistema")
        "中文（简体）" = @("系统工作集", "系统缓存")
        "中文（繁體）" = @("系統工作集", "系統快取")
        "Čeština" = @("Systémová pracovní sada", "Systémová mezipaměť")
        "Nederlands" = @("Systeem werkset", "Systeemcache")
        "Deutsch" = @("Systemreserviert", "Systemcache")
        "Magyar" = @("A Rendszer által használt", "Rendszergyorsítótár")
        "Bahasa Indonesia" = @("System Working Set", "Cache sistem")
        "日本語" = @("システム ワーキング セット", "システム キャッシュ")
        "한국어" = @("시스템 작업 집합", "시스템 캐시")
        "فارسی" = @("تنظیمات درحال کارکرد سیستم", "حافظهٔ نهان سیستم")
        "Polski" = @("Praca systemu", "Pamięć podręczna systemu")
        "Português do Brasil" = @("Conjunto de trabalho do sistema", "Cache do sistema")
        "Română" = @("System working set", "Cache de sistem")
        "Српски (ћирилица)" = @("Системски радни сет", "Системска кеш меморија")
        "Srpski (latinica)" = @("Sistemski radni set", "Sistemska keš memorija")
        "Slovenčina" = @("Pracovná súprava systému", "Systémová vyrovnávacia pamäť")
        "Svenska" = @("Systemarbetsminne", "Systemcache")
        "Türkçe" = @("Sistem çalışma kümesi", "Sistem önbelleği")
        "Tiếng Việt" = @("System working set", "System cache")
    }
    if ($translations.ContainsKey($Language) -and $cache -ceq $translations[$Language][0]) {
        $cache = $translations[$Language][1]
    }
    $actual = [ordered]@{
        elevate = [MemReductDesktopLocaleTest]::Caption($elevate, $process.Id)
        apply = [MemReductDesktopLocaleTest]::Caption($apply, $process.Id)
        settings = [MemReductDesktopLocaleTest]::Caption($settingsButton, $process.Id)
        mainRtlStyle = [MemReductDesktopLocaleTest]::RtlStyle($main, $process.Id)
        settingsRtlStyle = [MemReductDesktopLocaleTest]::RtlStyle($settings, $process.Id)
        settingsWindowCaption = [MemReductDesktopLocaleTest]::Caption($settings, $process.Id)
        saved = [regex]::Match([IO.File]::ReadAllText($profile), '(?mi)^Language=([^\r\n]*)').Groups[1].Value
        memoryGroups = @(Wait-FreshMemoryTitles $Language)
        trayPopup = @(Get-TrayPopupEntries)
    }
    $record = [ordered]@{
        phase = $Phase
        language = $Language
        expected = [ordered]@{
            # Keep the /3 report key. Both the ordinary button and the tray
            # command use the full catalog label. This test invokes neither.
            elevate = $Expected['017']
            apply = if ($russian) { 'Применить' } else { 'Apply' }
            settings = $Expected['004']
            mainRtlStyle = $ExpectedStyle
            settingsRtlStyle = $ExpectedStyle
            settingsWindowCaption = "Mem Reduct $testedVersion • $($Expected['004'])"
            saved = $ExpectedSaved
            memoryGroups = @($physical, $pagefile, $cache,
                $(if ($russian) { 'Выделено системой' } else { 'System commit' }))
            trayPopup = @(Get-ExpectedTrayPopupEntries $Expected $Language)
        }
        actual = $actual
        failedFields = @()
    }
    foreach ($field in $record.expected.Keys) {
        if ((ConvertTo-Json -InputObject $record.expected[$field] -Depth 5 -Compress) -cne
            (ConvertTo-Json -InputObject $actual[$field] -Depth 5 -Compress)) {
            $record.failedFields += $field
        }
    }
    $record.passed = $record.failedFields.Count -eq 0
    return $record
}

$tempRoot = Get-MrCanonicalPath ([IO.Path]::GetTempPath())
$reportFile = Get-MrCanonicalPath $ReportPath
if (-not (Test-MrChildPath -Path $reportFile -Root $tempRoot) -or
    [IO.Path]::GetExtension($reportFile) -ine '.json' -or
    -not (Test-Path -LiteralPath (Split-Path -Parent $reportFile) -PathType Container)) {
    throw '-ReportPath must name a JSON file in an existing TEMP directory.'
}
if (Test-Path -LiteralPath $reportFile) { throw "-ReportPath already exists: $reportFile" }

$exeFull = Get-MrCanonicalPath $Exe
$testedVersion = [Diagnostics.FileVersionInfo]::GetVersionInfo($exeFull).ProductVersion
$localeFile = Get-MrCanonicalPath (Join-Path $PSScriptRoot '../bin/memreduct.lng')
$exeSha = (Get-FileHash -LiteralPath $exeFull -Algorithm SHA256).Hash
$localeSha = (Get-FileHash -LiteralPath $localeFile -Algorithm SHA256).Hash
$nativeTarget = switch ([string][Runtime.InteropServices.RuntimeInformation]::OSArchitecture) {
    'X64' { 'x86_64-pc-windows-msvc' }
    'Arm64' { 'aarch64-pc-windows-msvc' }
    default { throw 'The desktop locale matrix requires native Windows x64 or ARM64.' }
}
if ([bool]$PackagePath -ne [bool]$Commit) { throw 'Supply the package and its expected commit together.' }
if ($PackagePath) {
    $zip = [IO.Compression.ZipFile]::OpenRead((Get-MrCanonicalPath $PackagePath))
    try {
        function Read-MrUniqueEntry([string]$Name) {
            $entries = @($zip.Entries | Where-Object FullName -CEQ $Name)
            if ($entries.Count -ne 1 -or $entries[0].Length -gt 8MB) { throw "Invalid package entry $Name" }
            return $entries[0].Open()
        }
        $reader = [IO.StreamReader]::new((Read-MrUniqueEntry 'manifest.json'))
        try { $manifest = $reader.ReadToEnd() | ConvertFrom-Json } finally { $reader.Dispose() }
        $image = $manifest.buildInfo.gui
        if ($manifest.schema -ne 2 -or $manifest.gitDirty -or $manifest.gitHead -cne $Commit -or
            $image.cargoProfile -cne 'release' -or $image.target -cne $nativeTarget -or
            ($image.features -join ',') -cne 'gui' -or $image.binary -cne 'memreduct-rs-gui.exe' -or
            $image.artifactSha256 -ine $exeSha) { throw 'Unexpected GUI release manifest' }
        foreach ($entry in @{'app/memreduct-rs-gui.exe'=$exeSha; 'app/memreduct.lng'=$localeSha}.GetEnumerator()) {
            $stream = Read-MrUniqueEntry $entry.Key
            try {
                if ((Get-FileHash -InputStream $stream).Hash -ine $entry.Value) { throw "Package mismatch for $($entry.Key)" }
            } finally { $stream.Dispose() }
        }
    } finally { $zip.Dispose() }
} else {
    $build = Get-Content -LiteralPath (Join-Path (Split-Path -Parent $exeFull) 'build-info.json') -Raw | ConvertFrom-Json
    if (-not $build.success -or $build.component -cne 'gui' -or $build.profile -cne 'Release' -or
        $build.target -cne $nativeTarget -or ($build.features -join ',') -cne 'gui' -or
        $build.artifact.sha256 -ine $exeSha) {
        throw "-Exe must match a successful ordinary Release GUI build for $nativeTarget recorded in build-info.json."
    }
}

# English is embedded from src/resource.rc and has no section in memreduct.lng.
$english = @{
    '004' = 'Settings'; '005' = 'Exit'; '008' = 'Website'; '010' = 'About'
    '012' = 'Show/Hide'; '013' = 'Disable'; '014' = 'Clean areas'
    '015' = 'Clean when above'; '016' = 'Clean every'; '017' = 'Clean memory'
    '018' = 'Physical memory'; '019' = 'Pagefile'; '020' = 'System working set'
    '021' = 'Usage'; '022' = 'Available'; '023' = 'Total available'
    '091' = 'Working set'; '092' = 'System file cache'; '093' = 'Modified file cache'
    '094' = 'Modified page list'; '095' = 'Standby list'; '096' = 'Standby list (without priority)'
    '097' = 'Registry cache'; '098' = 'Combine memory lists'
}
$russianPreviewRegions = @{
    '091' = 'Рабочие наборы процессов'; '092' = 'Системный файловый кэш'; '093' = 'Кэш изменённых файлов'
    '094' = 'Изменённые страницы'; '095' = 'Список ожидания'; '096' = 'Список ожидания с приоритетом 0'
    '097' = 'Кэш реестра'; '098' = 'Объединение страниц памяти'
}
$translations = [ordered]@{}
$section = $null
foreach ($line in [IO.File]::ReadAllLines($localeFile)) {
    if ($line -match '^\s*\[([^\]]+)\]\s*$') {
        $section = $Matches[1].Trim()
        if (-not $translations.Contains($section)) { $translations[$section] = @{} }
    }
    elseif ($null -ne $section -and $line -match '^\s*([0-9]{3})\s*=(.*)$') {
        if ($english.ContainsKey($Matches[1]) -and -not $translations[$section].ContainsKey($Matches[1])) {
            $translations[$section][$Matches[1]] = $Matches[2]
        }
    }
}
if ($translations.Count -ne 30 -or $translations.Contains('English')) {
    throw 'Expected 30 translated sections plus built-in English.'
}

$work = Join-Path $tempRoot ('memreduct-desktop-locales-' + [guid]::NewGuid().ToString('N'))
$report = [ordered]@{
    schema = 'memreduct-desktop-locales/3'
    startedUtc = [DateTime]::UtcNow.ToString('o')
    executable = $exeFull
    executableSha256 = $exeSha
    localeFile = $localeFile
    localeSha256 = $localeSha
    target = $nativeTarget
    profile = 'Release'
    packageCommit = $Commit
    pid = $null
    elevated = $null
    comboItems = @()
    cases = [Collections.Generic.List[object]]::new()
    passed = $false
    error = $null
}
$process = $null
$mutex = $null
try {
    if ([MemReductDesktopTest]::IsElevated([Diagnostics.Process]::GetCurrentProcess().SafeHandle)) {
        throw 'Run this test from an ordinary non-elevated desktop session.'
    }
    if ([Threading.Mutex]::TryOpenExisting('Local\MemReduct.RsGui.Preview.Instance.v1', [ref]$mutex) -or
        [MemReductDesktopTest]::FindWindow(0, [IntPtr]::Zero) -ne [IntPtr]::Zero) {
        throw 'The preview instance slot is occupied.'
    }
    New-Item -ItemType Directory -Path $work | Out-Null
    $portableExe = Join-Path $work 'memreduct-rs-gui.exe'
    $portableLocale = Join-Path $work 'memreduct.lng'
    Copy-Item -LiteralPath $exeFull -Destination $portableExe
    Copy-Item -LiteralPath $localeFile -Destination $portableLocale
    if ((Get-FileHash -LiteralPath $portableExe -Algorithm SHA256).Hash -cne $exeSha -or
        (Get-FileHash -LiteralPath $portableLocale -Algorithm SHA256).Hash -cne $localeSha) {
        throw 'The isolated executable or language catalog does not match the recorded input.'
    }
    [IO.File]::WriteAllText((Join-Path $work 'portable.dat'),
        'MemReduct.RustPreview.Profile.v1', [Text.Encoding]::ASCII)
    $unknown = 'unknown-desktop-test-language'
    $profile = Join-Path $work 'memreduct-rs-preview.ini'
    [IO.File]::WriteAllLines($profile, @(
        '[memreduct]', "Language=$unknown", 'IsStartMinimized=0', 'AlwaysOnTop=0',
        'IsLoadOnStartup=0', 'AutoreductEnable=0', 'AutoreductValue=90',
        'AutoreductIntervalEnable=0', 'AutoreductIntervalValue=30', 'ReductMask2=0x81',
        'HotkeyCleanEnable=0', 'IsAllowStandbyListCleanup=0', 'CheckUpdatesPeriod=0',
        'StatisticLastReduct=1700000000'
    ))
    $options = [Diagnostics.ProcessStartInfo]::new($portableExe)
    $options.UseShellExecute = $false
    $options.WorkingDirectory = $work
    $options.Environment['APPDATA'] = Join-Path $work 'roaming'
    $options.Environment['LOCALAPPDATA'] = Join-Path $work 'local'
    $process = [Diagnostics.Process]::Start($options)
    $report.pid = $process.Id
    $report.elevated = [MemReductDesktopTest]::IsElevated($process.SafeHandle)
    if ($report.elevated) { throw 'The test preview is elevated.' }

    $main = Wait-VisiblePreviewWindow $process ([IntPtr]::Zero)
    $memoryTitles = @(foreach ($id in @(1100, 1101, 1102, 1140)) {
        [MemReductDesktopTest]::FindControl($main, 'Static', $id)
    })
    $elevate = [MemReductDesktopTest]::FindControl($main, 'Button', $elevationId)
    $settingsButton = [MemReductDesktopTest]::FindControl($main, 'Button', $settingsId)
    # Settings becomes visible before its opening command has completed.
    $null = [MemReductDesktopTest]::SendAndWait($main, $wmCommand, $settingsId, $process.Id, [IntPtr]::Zero, $timeoutMs)
    $settings = Wait-VisiblePreviewWindow $process $main
    $combo = [MemReductDesktopTest]::FindControl($settings, 'ComboBox', $languageComboId)
    $apply = [MemReductDesktopTest]::FindControl($settings, 'Button', $applyId)
    if ([IntPtr]::Zero -in ($memoryTitles + @($elevate, $settingsButton, $combo, $apply))) {
        throw 'The preview is missing expected desktop controls.'
    }

    $count = [MemReductDesktopTest]::SendAndWait($combo, $cbGetCount, 0, $process.Id, [IntPtr]::Zero, $timeoutMs)
    if ($count -ne $translations.Count + 2) { throw "The language dropdown contains $count items. Expected 32." }
    $indices = [Collections.Generic.Dictionary[string, int]]::new([StringComparer]::Ordinal)
    for ($index = 0; $index -lt $count; $index++) {
        $length = [MemReductDesktopTest]::Send($combo, $cbGetLbTextLen, $index, $process.Id)
        if ($length -lt 1 -or $length -gt 1023) { throw "Invalid language item length at index $index." }
        $name = [MemReductDesktopLocaleTest]::ComboItem($combo, $process.Id, $index, $length)
        $indices.Add($name, $index)
        $report.comboItems += $name
    }

    $report.cases.Add((Get-LocaleResult 'English' $english $unknown 0 'UnknownLanguageFallback'))
    $previousRtl = $false
    foreach ($language in @($translations.Keys) + @('English')) {
        if (-not $indices.ContainsKey($language)) { throw "Language missing from the dropdown: $language" }
        $index = $indices[$language]
        if ([MemReductDesktopTest]::Send($combo, $cbSetCurSel, $index, $process.Id) -ne $index) {
            throw "Could not select language: $language"
        }
        # BN_CLICKED is zero in the high word. The child HWND identifies Apply.
        $null = [MemReductDesktopTest]::SendAndWait($settings, $wmCommand, $applyId, $process.Id, $apply, $timeoutMs)
        $expected = $english.Clone()
        if ($translations.Contains($language)) {
            foreach ($id in $english.Keys) {
                if ($translations[$language][$id]) { $expected[$id] = $translations[$language][$id] }
                elseif ($language -ceq 'Русский' -and $russianPreviewRegions.ContainsKey($id)) {
                    $expected[$id] = $russianPreviewRegions[$id]
                }
            }
        }
        $rtl = $language -cin @('العربية', 'עברית', 'فارسی')
        $style = if ($rtl) { 0x00402000 } else { 0 }
        $phase = if ($previousRtl -and -not $rtl) { 'ApplyReturnToLtr' } else { 'Apply' }
        $report.cases.Add((Get-LocaleResult $language $expected $language $style $phase))
        $previousRtl = $rtl
    }

    $defaultLanguage = 'Default (English)'
    if (-not $indices.ContainsKey($defaultLanguage)) { throw 'The default language option is missing.' }
    $null = [MemReductDesktopTest]::Send($combo, $cbSetCurSel, $indices[$defaultLanguage], $process.Id)
    $null = [MemReductDesktopTest]::SendAndWait($settings, $wmCommand, $applyId, $process.Id, $apply, $timeoutMs)
    $report.cases.Add((Get-LocaleResult 'English' $english '' 0 'ApplyDefault'))

    [MemReductDesktopTest]::Post($main, $wmCommand, $exitId, $process.Id)
    if (-not $process.WaitForExit($timeoutMs) -or $process.ExitCode -ne 0) { throw 'Preview did not exit cleanly.' }
    $failures = @($report.cases | Where-Object { -not $_.passed })
    if ($failures.Count) {
        $fields = @($failures | ForEach-Object { $_.failedFields } | Sort-Object -Unique)
        throw "$($failures.Count) locale checks failed in $($fields -join ', '). See $reportFile."
    }
    $report.passed = $true
}
catch {
    $report.error = $_.Exception.Message
    throw
}
finally {
    if ($null -ne $mutex) { $mutex.Dispose() }
    try {
        if ($null -ne $process) {
            try {
                if (-not $process.HasExited) {
                    $process.Kill()
                    if (-not $process.WaitForExit($timeoutMs)) { throw "Unable to stop preview PID $($process.Id)." }
                }
            }
            finally { $process.Dispose() }
        }
        $check = Get-MrCanonicalPath $work
        if ($check -ceq $work -and (Test-MrChildPath -Path $check -Root $tempRoot) -and
            (Test-Path -LiteralPath $check -PathType Container)) {
            Remove-Item -LiteralPath $check -Recurse -Force
        }
    }
    catch {
        $report.passed = $false
        $report.error = $_.Exception.Message
        throw
    }
    finally {
        $report.finishedUtc = [DateTime]::UtcNow.ToString('o')
        $report | ConvertTo-Json -Depth 10 | Set-Content -LiteralPath $reportFile -Encoding utf8NoBOM
    }
}
Write-Host "PASS 30 packaged locales, English Apply, fallback and default, RTL-to-LTR transitions, dashboard and tray menus. Report: $reportFile"
