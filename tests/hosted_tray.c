// Read-only shell diagnosis except for adding and removing our own short-lived icons.
#define UNICODE
#define _UNICODE
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <shellapi.h>
#include <shlobj.h>
#include <stdio.h>
#include <stddef.h>

int wmain(void) {
    HWND tray = FindWindowW(L"Shell_TrayWnd", NULL);
    HWND owner = CreateWindowExW(0, L"STATIC", L"Mem Reduct tray probe",
        WS_OVERLAPPEDWINDOW, 0, 0, 120, 70, NULL, NULL, GetModuleHandleW(NULL), NULL);
    if (!owner) return 2;
    QUERY_USER_NOTIFICATION_STATE state = QUNS_NOT_PRESENT;
    HRESULT query = SHQueryUserNotificationState(&state);
    printf("C tray probe: size=%zu iconOffset=%zu target=%d notifyChild=%d state=%d query=%08lX\n",
        sizeof(NOTIFYICONDATAW), offsetof(NOTIFYICONDATAW,hIcon), tray!=NULL,
        tray && FindWindowExW(tray,NULL,L"TrayNotifyWnd",NULL)!=NULL, (int)state, (ULONG)query);
    UINT accepted = 0;
    for (UINT i=0; i<4; ++i) {
        NOTIFYICONDATAW icon = {0};
        icon.cbSize = i==2 ? NOTIFYICONDATAW_V2_SIZE : sizeof(icon);
        icon.hWnd = owner;
        icon.uID = i+1;
        icon.uFlags = NIF_ICON | NIF_MESSAGE | (i==1 ? 0 : NIF_TIP | NIF_SHOWTIP);
        icon.uCallbackMessage = WM_APP+1;
        icon.hIcon = LoadIconW(NULL, IDI_APPLICATION);
        wcscpy_s(icon.szTip, ARRAYSIZE(icon.szTip), L"Mem Reduct tray probe");
        if (i==3) ShowWindow(owner,SW_SHOWNOACTIVATE);
        SetLastError(0);
        BOOL added = Shell_NotifyIconW(NIM_ADD, &icon);
        DWORD last = GetLastError();
        if (added) ++accepted;
        NOTIFYICONIDENTIFIER id = {0};
        id.cbSize = sizeof(id); id.hWnd = owner; id.uID = icon.uID;
        RECT rect = {0};
        HRESULT where = Shell_NotifyIconGetRect(&id, &rect);
        BOOL deleted = Shell_NotifyIconW(NIM_DELETE, &icon);
        printf("C tray probe %u: flags=%lu size=%lu add=%d last=%lu rect=%08lX delete=%d\n",
            i,icon.uFlags,icon.cbSize,added,last,(ULONG)where,deleted);
        if (added && !deleted) { DestroyWindow(owner); return 3; }
    }
    DestroyWindow(owner);
    return accepted ? 0 : 1;
}
