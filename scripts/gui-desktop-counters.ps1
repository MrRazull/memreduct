#Requires -Version 7.0
if (-not ('MemReductDesktopCounters' -as [type])) {
    Add-Type -TypeDefinition @'
using System;
using System.ComponentModel;
using System.Runtime.InteropServices;
using Microsoft.Win32.SafeHandles;

public static class MemReductDesktopCounters {
    // PROCESS_MEMORY_COUNTERS_EX2, with the EX prefix used on older systems.
    [StructLayout(LayoutKind.Sequential)]
    private struct MemoryCounters {
        public uint Size;
        public uint PageFaults;
        public UIntPtr PeakWorkingSet;
        public UIntPtr WorkingSet;
        public UIntPtr QuotaPeakPagedPool;
        public UIntPtr QuotaPagedPool;
        public UIntPtr QuotaPeakNonPagedPool;
        public UIntPtr QuotaNonPagedPool;
        public UIntPtr PagefileUsage;
        public UIntPtr PeakPagefileUsage;
        public UIntPtr PrivateUsage;
        public UIntPtr PrivateWorkingSet;
        public ulong SharedCommit;
    }

    [StructLayout(LayoutKind.Sequential)]
    public struct IoCounters {
        public ulong ReadOperations, WriteOperations, OtherOperations;
        public ulong ReadBytes, WriteBytes, OtherBytes;
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct PerformanceInformation {
        public uint Size;
        public UIntPtr CommitTotal, CommitLimit, CommitPeak;
        public UIntPtr PhysicalTotal, PhysicalAvailable, SystemCache;
        public UIntPtr KernelTotal, KernelPaged, KernelNonPaged, PageSize;
        public uint Handles, Processes, Threads;
    }

    public sealed class Sample {
        public ulong PrivateBytes, PeakPrivateCommitBytes, WorkingSetBytes, PeakWorkingSetBytes;
        public ulong? PrivateWorkingSetBytes;
        public ulong? SharedCommitBytes;
        public ulong SystemCommitBytes, SystemCommitLimitBytes;
        public ulong KernelTime100ns, UserTime100ns;
        public uint PageFaults, GdiObjects, UserObjects, Handles;
        public IoCounters Io;
    }

    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool K32GetProcessMemoryInfo(SafeProcessHandle process,
        ref MemoryCounters counters, uint size);
    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool K32GetPerformanceInfo(ref PerformanceInformation counters, uint size);
    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool GetProcessTimes(SafeProcessHandle process,
        out ulong creation, out ulong exit, out ulong kernel, out ulong user);
    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool GetProcessIoCounters(SafeProcessHandle process, out IoCounters counters);
    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool GetProcessHandleCount(SafeProcessHandle process, out uint count);
    [DllImport("user32.dll", SetLastError = true)]
    private static extern uint GetGuiResources(SafeProcessHandle process, uint flags);

    private static Win32Exception LastError(string operation) {
        int code = Marshal.GetLastWin32Error();
        return new Win32Exception(code, operation + ": " + new Win32Exception(code).Message);
    }

    private static uint ReadGuiResources(SafeProcessHandle process, uint flags) {
        // A live process can own zero resources of a given kind. .NET clears
        // the last error before a SetLastError P/Invoke.
        uint count = GetGuiResources(process, flags);
        if (count == 0 && Marshal.GetLastWin32Error() != 0) {
            throw LastError("GetGuiResources");
        }
        return count;
    }

    public static Sample Read(SafeProcessHandle process) {
        var result = new Sample();
        var memory = new MemoryCounters();
        memory.Size = (uint)Marshal.SizeOf<MemoryCounters>();
        if (K32GetProcessMemoryInfo(process, ref memory, memory.Size)) {
            result.PrivateWorkingSetBytes = memory.PrivateWorkingSet.ToUInt64();
            result.SharedCommitBytes = memory.SharedCommit;
        } else {
            memory = new MemoryCounters();
            memory.Size = (uint)Marshal.OffsetOf<MemoryCounters>("PrivateWorkingSet").ToInt32();
            if (!K32GetProcessMemoryInfo(process, ref memory, memory.Size)) {
                throw LastError("K32GetProcessMemoryInfo");
            }
        }
        result.PrivateBytes = memory.PrivateUsage.ToUInt64();
        result.PeakPrivateCommitBytes = memory.PeakPagefileUsage.ToUInt64();
        result.WorkingSetBytes = memory.WorkingSet.ToUInt64();
        result.PeakWorkingSetBytes = memory.PeakWorkingSet.ToUInt64();
        result.PageFaults = memory.PageFaults;
        if (!GetProcessTimes(process, out _, out _, out result.KernelTime100ns, out result.UserTime100ns)) {
            throw LastError("GetProcessTimes");
        }
        if (!GetProcessIoCounters(process, out result.Io)) {
            throw LastError("GetProcessIoCounters");
        }
        if (!GetProcessHandleCount(process, out result.Handles)) {
            throw LastError("GetProcessHandleCount");
        }
        result.GdiObjects = ReadGuiResources(process, 0);
        result.UserObjects = ReadGuiResources(process, 1);
        var system = new PerformanceInformation();
        system.Size = (uint)Marshal.SizeOf<PerformanceInformation>();
        if (!K32GetPerformanceInfo(ref system, system.Size)) {
            throw LastError("K32GetPerformanceInfo");
        }
        result.SystemCommitBytes = checked(system.CommitTotal.ToUInt64() * system.PageSize.ToUInt64());
        result.SystemCommitLimitBytes = checked(system.CommitLimit.ToUInt64() * system.PageSize.ToUInt64());
        return result;
    }
}
'@
}
