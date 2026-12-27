// In-process workload and read-only external sampler for measure-preview-trial.ps1.
// No process launch, cleanup, registry, persistent files or network access.
using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.Runtime.InteropServices;
using System.Security.Cryptography;
using System.Text;
using System.Threading;

namespace MemReduct.Trials
{
    [StructLayout(LayoutKind.Sequential)]
    internal struct PerformanceInfo
    {
        public uint Size;
        public ulong Commit, Limit, Peak, Total, Available, Cache, Kernel, Paged, Nonpaged, Page;
        public uint Handles, Processes, Threads;
        [DllImport("psapi.dll", SetLastError = true)]
        internal static extern bool GetPerformanceInfo(out PerformanceInfo info, uint size);
        [DllImport("kernel32.dll")]
        internal static extern bool GetSystemTimes(out ulong idle, out ulong kernel, out ulong user);
        [DllImport("kernel32.dll")]
        internal static extern uint GetActiveProcessorCount(ushort group);
    }

    public sealed class Sample
    {
        public string point;
        public long atUs, fromEndUs, readUs;
        public long? dueUs;
        public int? error;
        public ulong? totalBytes, availableBytes, commitBytes, commitLimitBytes, commitPeakBytes, systemCacheBytes;
        public ulong? idle100ns, kernel100ns, user100ns;
        public uint? processes, threads, handles;
        public double? load;
        public double? pageReadsPerSec, pagesInputPerSec, diskReadBytesPerSec, diskWriteBytesPerSec;
        public double? diskReadSeconds, diskWriteSeconds;
        public uint[] counterStatus;
    }

    // PDH is supplementary. Missing providers, an empty first interval or a
    // counter error must not turn into a reported zero. Collect only on the
    // sampling thread, never between the command and the editor's first use.
    internal sealed class Counters : IDisposable
    {
        [StructLayout(LayoutKind.Sequential)]
        struct Value { public uint status; public double number; }
        [DllImport("pdh.dll", CharSet = CharSet.Unicode)]
        static extern uint PdhOpenQueryW(string source, IntPtr user, out IntPtr query);
        [DllImport("pdh.dll", CharSet = CharSet.Unicode)]
        static extern uint PdhAddEnglishCounterW(IntPtr query, string name, IntPtr user, out IntPtr counter);
        [DllImport("pdh.dll")]
        static extern uint PdhCollectQueryData(IntPtr query);
        [DllImport("pdh.dll")]
        static extern uint PdhGetFormattedCounterValue(IntPtr counter, uint format, IntPtr type, out Value value);
        [DllImport("pdh.dll")]
        static extern uint PdhCloseQuery(IntPtr query);
        readonly IntPtr[] counters = new IntPtr[6];
        readonly uint[] init = new uint[6];
        IntPtr query;

        internal Counters()
        {
            string[] names = { @"\Memory\Page Reads/sec", @"\Memory\Pages Input/sec",
                @"\PhysicalDisk(_Total)\Disk Read Bytes/sec", @"\PhysicalDisk(_Total)\Disk Write Bytes/sec",
                @"\PhysicalDisk(_Total)\Avg. Disk sec/Read", @"\PhysicalDisk(_Total)\Avg. Disk sec/Write" };
            uint result = PdhOpenQueryW(null, IntPtr.Zero, out query);
            for (int i = 0; i < names.Length; ++i)
                init[i] = result != 0 ? result : PdhAddEnglishCounterW(query, names[i], IntPtr.Zero, out counters[i]);
        }

        internal void Read(Sample sample)
        {
            sample.counterStatus = new uint[6];
            uint result = query == IntPtr.Zero ? init[0] : PdhCollectQueryData(query);
            double? Get(int index)
            {
                uint status = init[index] != 0 ? init[index] : result;
                if (status == 0)
                {
                    status = PdhGetFormattedCounterValue(counters[index], 0x200, IntPtr.Zero, out Value data);
                    if (status == 0)
                    {
                        status = data.status;
                        if (status <= 1 && double.IsFinite(data.number) && data.number >= 0)
                        {
                            sample.counterStatus[index] = status;
                            return data.number;
                        }
                    }
                }
                sample.counterStatus[index] = status;
                return null;
            }
            sample.pageReadsPerSec = Get(0);
            sample.pagesInputPerSec = Get(1);
            sample.diskReadBytesPerSec = Get(2);
            sample.diskWriteBytesPerSec = Get(3);
            sample.diskReadSeconds = Get(4);
            sample.diskWriteSeconds = Get(5);
        }
        public void Dispose() { if (query != IntPtr.Zero) PdhCloseQuery(query); }
    }

    public sealed class Metrics
    {
        public string name = "BGRA editor + snapshot to binary PPM + editor thumbnail v1";
        public int width = 8192, height = 4096, warmups = 2, tileRows = 32;
        public int editorBytes, exportBytes;
        public string editorSha256, exportSha256, returnedEditorSha256, returnedExportSha256;
        public uint activeProcessors;
        public long activationUs, exportUs, firstReturnUs, totalUs, fromT0Us;
        public long maxTileUs, p95TileUs, tileDeadlineUs = 16667;
        public int missedTileDeadlines;
        public long[] tileUs = new long[128];
        public ulong expectedChecksum, returnedChecksum;
        public bool verified;
    }

    public sealed class Workload : IDisposable
    {
        const int W = 8192, H = 4096, TileRows = 32;
        const int PeriodUs = 500000;
        static readonly byte[] Header = Encoding.ASCII.GetBytes("P6\n8192 4096\n255\n");
        readonly byte[] editor = new byte[W * H * 4];
        readonly byte[] snapshot = new byte[W * H * 4];
        readonly byte[] ppm = new byte[Header.Length + W * H * 3];
        readonly Stopwatch clock = Stopwatch.StartNew();
        readonly ManualResetEventSlim stop = new ManualResetEventSlim(false);
        readonly ManualResetEventSlim started = new ManualResetEventSlim(false);
        readonly ManualResetEventSlim ready = new ManualResetEventSlim(false);
        readonly List<Sample> samples = new List<Sample>(350);
        readonly Thread sampler;
        readonly int baselineMs, tailMs;
        long start, t0, end, baselineStart;
        bool normalized;
        public Metrics Data { get; } = new Metrics();
        public string T0Utc { get; private set; }
        public string SamplerError { get; private set; }
        public long CommandUs { get { return end - t0; } }
        long Now { get { return clock.Elapsed.Ticks / 10; } }
        static string Hash(byte[] bytes) => Convert.ToHexString(SHA256.HashData(bytes)).ToLowerInvariant();

        public Workload() : this(false) {}
        // The abbreviated path tests only these pure workload and read-only
        // timing methods. The hosted script always uses the full constructor.
        public Workload(bool selfTest)
        {
            baselineMs = selfTest ? 1100 : 5000;
            tailMs = selfTest ? 1200 : 60000;
            sampler = new Thread(Observe) { IsBackground = true };
            Data.activeProcessors = PerformanceInfo.GetActiveProcessorCount(0xffff);
            Data.editorBytes = editor.Length;
            Data.exportBytes = ppm.Length;
        }

        // An immutable snapshot is exported while the editor's own pages
        // stay untouched. Each thumbnail visits all 32,768 original pages.
        ulong Thumbnail()
        {
            ulong hash = 14695981039346656037UL;
            for (int i = 0; i < editor.Length; i += 4096)
            {
                int luminance = (editor[i] * 29 + editor[i+1] * 150 + editor[i+2] * 77) >> 8;
                hash = unchecked((hash ^ (uint)luminance) * 1099511628211UL);
            }
            return hash;
        }

        void Export()
        {
            Buffer.BlockCopy(Header, 0, ppm, 0, Header.Length);
            int j = Header.Length;
            for (int tile = 0; tile < H / TileRows; ++tile)
            {
                long at = Now;
                int limit = (tile + 1) * W * TileRows * 4;
                for (int i = tile * W * TileRows * 4; i < limit; i += 4)
                {
                    ppm[j++] = snapshot[i+2];
                    ppm[j++] = snapshot[i+1];
                    ppm[j++] = snapshot[i];
                }
                Data.tileUs[tile] = Now - at;
            }
        }

        public void Prepare()
        {
            uint seq = 0x12345678;
            for (int i = 0; i < editor.Length; i += 4)
            {
                seq = unchecked(1664525 * seq + 1013904223);
                editor[i] = (byte)(seq >> 8);
                editor[i+1] = (byte)(seq >> 16);
                editor[i+2] = (byte)(seq >> 24);
                editor[i+3] = 255;
            }
            Buffer.BlockCopy(editor, 0, snapshot, 0, editor.Length);
            for (int i = 0; i < Data.warmups; ++i)
            {
                Data.expectedChecksum = Thumbnail();
                Export();
                if (Thumbnail() != Data.expectedChecksum) throw new InvalidOperationException("Warmup mismatch");
            }
            Data.editorSha256 = Hash(editor);
            Data.exportSha256 = Hash(ppm);
            // Preload the same native libraries on all hosts before baseline.
            Read("warmup", null);
            sampler.Start();
            if (!ready.Wait(12000) || SamplerError != null) throw new InvalidOperationException("Sampler unavailable");
            WaitUntil(baselineStart + baselineMs * 1000L);
        }

        public void Begin()
        {
            if (t0 != 0 || !ready.IsSet || SamplerError != null) throw new InvalidOperationException("Not ready");
            start = Now;
            ulong activated = Thumbnail();
            Data.activationUs = Now - start;
            if (activated != Data.expectedChecksum) throw new InvalidOperationException("Activation mismatch");
            Capture("before");
            T0Utc = DateTime.UtcNow.ToString("o");
            t0 = Now;
            started.Set();
        }

        public void Control()
        {
            Begin();
            Complete(false);
        }

        public void During() { Capture("during"); }
        public void Complete(bool invoked)
        {
            long observed = Now;
            if (t0 == 0 || end != 0) throw new InvalidOperationException("Invalid command interval");
            end = invoked ? observed : t0;
            Capture("after");
            long exportStart = Now;
            Export();
            long first = Now;
            ulong returned = Thumbnail();
            long last = Now;
            Data.returnedChecksum = returned;
            Data.exportUs = first - exportStart;
            Data.firstReturnUs = last - first;
            Data.totalUs = last - start;
            Data.fromT0Us = last - t0;
            // Verify *after* the first return. Never pre-touch the editor.
            Data.returnedEditorSha256 = Hash(editor);
            Data.returnedExportSha256 = Hash(ppm);
            Data.verified = returned == Data.expectedChecksum &&
                Data.editorSha256 == Data.returnedEditorSha256 && Data.exportSha256 == Data.returnedExportSha256;
            var sorted = (long[])Data.tileUs.Clone();
            Array.Sort(sorted);
            Data.maxTileUs = sorted[sorted.Length - 1];
            Data.p95TileUs = sorted[(int)Math.Ceiling(0.95 * sorted.Length) - 1];
            foreach (long us in sorted) if (us > Data.tileDeadlineUs) ++Data.missedTileDeadlines;
        }

        public void FollowUp()
        {
            if (end == 0) throw new InvalidOperationException("Missing command end");
            WaitUntil(end + tailMs * 500L);
            Capture("after30s", end + tailMs * 500L);
            WaitUntil(end + tailMs * 1000L);
            Capture("after60s", end + tailMs * 1000L);
        }

        void WaitUntil(long deadline)
        {
            long wait;
            while ((wait = deadline - Now) > 0)
                if (stop.Wait((int)((wait + 999) / 1000))) break;
        }

        Sample Read(string point, long? due)
        {
            var s = new Sample { point = point, dueUs = due };
            long at = Now;
            if (!PerformanceInfo.GetPerformanceInfo(out var p, (uint)Marshal.SizeOf<PerformanceInfo>()))
                s.error = Marshal.GetLastWin32Error();
            else if (p.Page == 0 || p.Total == 0 || p.Available > p.Total || p.Limit == 0 || p.Commit > p.Limit)
                s.error = -1;
            else
            {
                checked
                {
                    s.totalBytes = p.Total * p.Page;
                    s.availableBytes = p.Available * p.Page;
                    s.commitBytes = p.Commit * p.Page;
                    s.commitLimitBytes = p.Limit * p.Page;
                    s.commitPeakBytes = p.Peak * p.Page;
                    s.systemCacheBytes = p.Cache * p.Page;
                }
                s.load = 100.0 * (p.Total - p.Available) / p.Total;
                s.processes = p.Processes;
                s.threads = p.Threads;
                s.handles = p.Handles;
            }
            if (PerformanceInfo.GetSystemTimes(out ulong idle, out ulong kernel, out ulong user))
            {
                s.idle100ns = idle;
                s.kernel100ns = kernel;
                s.user100ns = user;
            }
            s.atUs = Now;
            s.readUs = s.atUs - at;
            return s;
        }

        void Capture(string point, long? due = null)
        {
            Sample s = Read(point, due);
            lock (samples) samples.Add(s);
            if (s.error.HasValue && point == "before") throw new InvalidOperationException("Invalid baseline");
        }

        void Observe()
        {
            try
            {
                using (var counters = new Counters())
                {
                    counters.Read(new Sample());
                    baselineStart = Now;
                    ready.Set();
                    long next = baselineStart;
                    bool synced = false;
                    while (!stop.IsSet)
                    {
                        if (!synced && started.IsSet)
                        {
                            next = t0 + PeriodUs;
                            synced = true;
                        }
                        if (!synced && next >= baselineStart + baselineMs * 1000L)
                        {
                            started.Wait(100);
                            continue;
                        }
                        WaitUntil(next);
                        if (stop.IsSet) break;
                        Sample sample = Read("periodic", next);
                        counters.Read(sample);
                        lock (samples) samples.Add(sample);
                        // Skip lost slots, keeping the original clock grid.
                        do { next += PeriodUs; } while (next <= Now);
                    }
                }
            }
            catch (Exception ex) { SamplerError = ex.GetType().Name; ready.Set(); }
        }

        public Sample[] Finish()
        {
            stop.Set();
            if (sampler.IsAlive && !sampler.Join(5000)) SamplerError = "SamplerTimeout";
            lock (samples)
            {
                if (!normalized)
                {
                    foreach (var s in samples)
                    {
                        s.fromEndUs = s.atUs - end;
                        s.atUs -= t0;
                        s.dueUs -= t0;
                    }
                    normalized = true;
                }
                samples.Sort((a,b) => a.atUs.CompareTo(b.atUs));
                return samples.ToArray();
            }
        }

        public void Dispose()
        {
            stop.Set();
            if (sampler.IsAlive && !sampler.Join(5000)) return;
            ready.Dispose();
            started.Dispose();
            stop.Dispose();
        }
    }
}
