// Windows Installer authoring API. Never open an installation session here.
using System;
using System.Collections.Generic;
using System.ComponentModel;
using System.IO;
using System.Runtime.InteropServices;
using System.Text;

[assembly: DefaultDllImportSearchPaths(DllImportSearchPath.System32)]
namespace MemReduct.Preview
{
    public sealed class Database : IDisposable
    {
        const string Msi = "msi.dll";
        [DllImport(Msi, CharSet = CharSet.Unicode)] static extern uint MsiOpenDatabase(string name, IntPtr mode, out uint db);
        [DllImport(Msi)] static extern uint MsiCloseHandle(uint handle);
        [DllImport(Msi)] static extern uint MsiDatabaseCommit(uint db);
        [DllImport(Msi, CharSet = CharSet.Unicode)] static extern uint MsiDatabaseOpenView(uint db, string query, out uint view);
        [DllImport(Msi)] static extern uint MsiViewExecute(uint view, uint record);
        [DllImport(Msi)] static extern uint MsiViewFetch(uint view, out uint record);
        [DllImport(Msi)] static extern uint MsiCreateRecord(uint count);
        [DllImport(Msi)] static extern uint MsiRecordGetFieldCount(uint record);
        [DllImport(Msi)] static extern uint MsiRecordSetInteger(uint record, uint field, int number);
        [DllImport(Msi, CharSet = CharSet.Unicode)] static extern uint MsiRecordSetString(uint record, uint field, string text);
        [DllImport(Msi, CharSet = CharSet.Unicode)] static extern uint MsiRecordSetStream(uint record, uint field, string path);
        [DllImport(Msi, CharSet = CharSet.Unicode)] static extern uint MsiRecordGetString(uint record, uint field, StringBuilder text, ref uint length);
        [DllImport(Msi)] static extern uint MsiRecordReadStream(uint record, uint field, byte[] buffer, ref uint length);
        [DllImport(Msi, CharSet = CharSet.Unicode)] static extern uint MsiGetSummaryInformation(uint db, string path, uint count, out uint info);
        [DllImport(Msi, CharSet = CharSet.Unicode)] static extern uint MsiSummaryInfoSetProperty(uint info, uint id, uint type, int number, IntPtr time, string text);
        [DllImport(Msi, CharSet = CharSet.Unicode)] static extern uint MsiSummaryInfoGetProperty(uint info, uint id, out uint type, out int number, out long time, StringBuilder text, ref uint length);
        [DllImport(Msi)] static extern uint MsiSummaryInfoPersist(uint info);

        uint db, summary;
        static void Check(uint result, string action)
        {
            if (result != 0) throw new Win32Exception((int)result, action + " (Windows Installer " + result + ")");
        }

        public Database(string path, bool create)
        {
            if (create && File.Exists(path)) throw new IOException("MSI already exists");
            // MSIDBOPEN_CREATE or MSIDBOPEN_READONLY. No updates to existing files.
            Check(MsiOpenDatabase(path, new IntPtr(create ? 3 : 0), out db), "Open database");
            try { Check(MsiGetSummaryInformation(db, null, create ? 20u : 0u, out summary), "Open summary"); }
            catch { Dispose(); throw; }
        }

        public void SetSummary(uint id, string text)
        {
            uint type = id == 1 ? 2u : (id == 14 || id == 15 || id == 19) ? 3u : 30u;
            Check(MsiSummaryInfoSetProperty(summary, id, type, type == 30 ? 0 : int.Parse(text),
                  IntPtr.Zero, type == 30 ? text : null), "Set summary " + id);
        }

        public string GetSummary(uint id)
        {
            uint length = 1024;
            var text = new StringBuilder((int)length);
            Check(MsiSummaryInfoGetProperty(summary, id, out uint type, out int number, out long time, text, ref length), "Read summary " + id);
            if (type == 2 || type == 3) return number.ToString();
            if (type == 30) return text.ToString();
            throw new InvalidDataException("Unexpected summary property type " + type);
        }

        public void Execute(string sql, object[] values)
        {
            Check(MsiDatabaseOpenView(db, sql, out uint view), sql);
            uint record = 0;
            try
            {
                if (values != null)
                {
                    record = MsiCreateRecord((uint)values.Length);
                    if (record == 0) throw new InvalidOperationException("Create record");
                    for (int i = 0; i < values.Length; ++i)
                    {
                        object value = values[i];
                        uint field = (uint)i + 1;
                        if (value is int n) Check(MsiRecordSetInteger(record, field, n), sql);
                        else if (value is FileInfo cab) Check(MsiRecordSetStream(record, field, cab.FullName), sql);
                        else if (value != null) Check(MsiRecordSetString(record, field, value.ToString()), sql);
                    }
                }
                Check(MsiViewExecute(view, record), sql);
            }
            finally
            {
                if (record != 0) MsiCloseHandle(record);
                MsiCloseHandle(view);
            }
        }

        public string[][] ReadRows(string sql)
        {
            Check(MsiDatabaseOpenView(db, sql, out uint view), sql);
            try
            {
                var rows = new List<string[]>();
                Check(MsiViewExecute(view, 0), sql);
                for (;;)
                {
                    uint result = MsiViewFetch(view, out uint record);
                    if (result == 259) return rows.ToArray(); // ERROR_NO_MORE_ITEMS
                    Check(result, sql);
                    try
                    {
                        var row = new string[MsiRecordGetFieldCount(record)];
                        for (int i = 0; i < row.Length; ++i)
                        {
                            uint length = 4096;
                            var text = new StringBuilder((int)length);
                            Check(MsiRecordGetString(record, (uint)i + 1, text, ref length), sql);
                            row[i] = text.ToString();
                        }
                        rows.Add(row);
                        if (rows.Count > 128) throw new InvalidDataException("Unexpectedly large table");
                    }
                    finally { MsiCloseHandle(record); }
                }
            }
            finally { MsiCloseHandle(view); }
        }

        public byte[] ReadCabinet()
        {
            return ReadBlob("SELECT `Data` FROM `_Streams` WHERE `Name` = 'payload.cab'", 8 * 1024 * 1024);
        }

        public byte[] ReadIcon()
        {
            return ReadBlob("SELECT `Data` FROM `Icon` WHERE `Name` = 'MemReduct.ico'", 1024 * 1024);
        }

        byte[] ReadBlob(string sql, int limit)
        {
            Check(MsiDatabaseOpenView(db, sql, out uint view), "Open stream");
            uint record = 0;
            try
            {
                Check(MsiViewExecute(view, 0), "Read stream");
                Check(MsiViewFetch(view, out record), "Find stream");
                var block = new byte[32768];
                using (var data = new MemoryStream())
                {
                    for (;;)
                    {
                        uint length = (uint)block.Length;
                        Check(MsiRecordReadStream(record, 1, block, ref length), "Read stream data");
                        if (length == 0) return data.ToArray();
                        data.Write(block, 0, (int)length);
                        if (data.Length > limit) throw new InvalidDataException("Oversized stream");
                    }
                }
            }
            finally
            {
                if (record != 0) MsiCloseHandle(record);
                MsiCloseHandle(view);
            }
        }

        public void Commit()
        {
            Check(MsiSummaryInfoPersist(summary), "Persist summary");
            Check(MsiDatabaseCommit(db), "Commit database");
        }

        public void Dispose()
        {
            if (summary != 0) MsiCloseHandle(summary);
            if (db != 0) MsiCloseHandle(db);
            summary = db = 0;
        }

        // IStorage stamps its root at commit. Only normalize that FILETIME
        // in our newly created unsigned database. Check MS-CFB layout first.
        public static void NormalizeRootTimestamp(string path)
        {
            byte[] data = File.ReadAllBytes(path);
            int shift = BitConverter.ToUInt16(data, 30);
            if (BitConverter.ToUInt64(data, 0) != 0xe11ab1a1e011cfd0UL || (shift != 9 && shift != 12))
                throw new InvalidDataException("Unexpected compound file header");
            int root = checked((BitConverter.ToInt32(data, 48) + 1) * (1 << shift));
            if (root < (1 << shift) || root > data.Length - 128 || data[root + 66] != 5 ||
                Encoding.Unicode.GetString(data, root, 22) != "Root Entry\0")
                throw new InvalidDataException("Unexpected storage root");
            Array.Clear(data, root + 108, 8);
            File.WriteAllBytes(path, data);
        }
    }
}
