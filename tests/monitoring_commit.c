/* A one-shot, read-only SDK reference. The optional commit cap applies only
 * to this probe, never the launching shell or an existing process. */
#define WIN32_LEAN_AND_MEAN
#define PSAPI_VERSION 2
#include <windows.h>
#include <psapi.h>
#include <pdh.h>
#include <pdhmsg.h>
#include <stdio.h>
#include <wchar.h>

#if defined(_M_ARM64)
#define ARCH "arm64"
#elif defined(_M_X64)
#define ARCH "x64"
#else
#error Native x64 or ARM64 required
#endif

static int fail(const char *api, DWORD error) {
    fprintf(stderr, "%s failed (0x%08lX)\n", api, error);
    return 1;
}

static DWORD read_counter(PDH_HCOUNTER counter, ULONGLONG *bytes) {
    PDH_RAW_COUNTER raw = {0};
    PDH_STATUS status = PdhGetRawCounterValue(counter, NULL, &raw);
    if (status != ERROR_SUCCESS) return (DWORD)status;
    if (raw.CStatus != PDH_CSTATUS_VALID_DATA && raw.CStatus != PDH_CSTATUS_NEW_DATA)
        return raw.CStatus;
    if (raw.FirstValue < 0) return ERROR_INVALID_DATA;
    *bytes = (ULONGLONG)raw.FirstValue;
    return ERROR_SUCCESS;
}

static int blocked(const char *reason, DWORD error) {
    /* A hosted job can prohibit nesting. Do not retry outside the job. */
    printf("{\"architecture\":\"%s\",\"status\":\"blocked\",\"inheritedJob\":true,"
            "\"reason\":\"%s\",\"win32\":%lu}\n", ARCH, reason, error);
    return 0;
}

static int compare(SIZE_T cap, BOOL inherited) {
    PDH_HQUERY query = NULL;
    PDH_HCOUNTER limit = NULL, used = NULL;
    PDH_STATUS status = PdhOpenQueryW(NULL, 0, &query);
    if (status) return fail("PdhOpenQueryW", (DWORD)status);
    int result = 1;
    do {
        status = PdhAddEnglishCounterW(query, L"\\Memory\\Commit Limit", 0, &limit);
        if (status) { fail("Commit Limit", (DWORD)status); break; }
        status = PdhAddEnglishCounterW(query, L"\\Memory\\Committed Bytes", 0, &used);
        if (status) { fail("Committed Bytes", (DWORD)status); break; }
        PERFORMANCE_INFORMATION first = {0}, last = {0};
        MEMORYSTATUSEX process = {0};
        process.dwLength = sizeof(process);
        if (!GetPerformanceInfo(&first, sizeof(first))) { fail("GetPerformanceInfo", GetLastError()); break; }
        status = PdhCollectQueryData(query);
        if (status) { fail("PdhCollectQueryData", (DWORD)status); break; }
        if (!GlobalMemoryStatusEx(&process)) { fail("GlobalMemoryStatusEx", GetLastError()); break; }
        if (!GetPerformanceInfo(&last, sizeof(last))) { fail("GetPerformanceInfo", GetLastError()); break; }
        ULONGLONG pdh_limit = 0, pdh_used = 0;
        DWORD error = read_counter(limit, &pdh_limit);
        if (!error) error = read_counter(used, &pdh_used);
        if (error) { fail("PdhGetRawCounterValue", error); break; }
        if (!last.PageSize || !last.CommitLimit || last.CommitTotal > last.CommitLimit ||
                first.PageSize != last.PageSize || first.CommitLimit > MAXULONGLONG / first.PageSize ||
                last.CommitLimit > MAXULONGLONG / last.PageSize || first.CommitTotal > first.CommitLimit) {
            fail("PERFORMANCE_INFORMATION", ERROR_INVALID_DATA);
            break;
        }
        printf("{\"architecture\":\"%s\",\"status\":\"measured\",\"inheritedJob\":%s,"
               "\"processCapBytes\":%llu,"
               "\"pageBytes\":%llu,\"limitBefore\":%llu,\"usedBefore\":%llu,"
               "\"limit\":%llu,\"used\":%llu,\"headroom\":%llu,"
               "\"pdhLimit\":%llu,\"pdhUsed\":%llu,"
               "\"processLimit\":%llu,\"processAvailable\":%llu}\n",
               ARCH, inherited ? "true" : "false", cap, last.PageSize, first.CommitLimit * first.PageSize,
               first.CommitTotal * first.PageSize, last.CommitLimit * last.PageSize,
               last.CommitTotal * last.PageSize, (last.CommitLimit - last.CommitTotal) * last.PageSize,
               pdh_limit, pdh_used, process.ullTotalPageFile, process.ullAvailPageFile);
        result = 0;
    } while (0);
    PdhCloseQuery(query);
    return result;
}

int wmain(int argc, wchar_t **argv) {
    if (argc != 1 && (argc != 2 || wcscmp(argv[1], L"--limited") != 0)) return 2;
    BOOL inherited = FALSE;
    if (!IsProcessInJob(GetCurrentProcess(), NULL, &inherited))
        return fail("IsProcessInJob", GetLastError());
    if (inherited) {
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION existing = {0};
        if (!QueryInformationJobObject(NULL, JobObjectExtendedLimitInformation, &existing, sizeof(existing), NULL))
            return blocked("inherited-job-unreadable", GetLastError());
        if (existing.BasicLimitInformation.LimitFlags & (JOB_OBJECT_LIMIT_PROCESS_MEMORY | JOB_OBJECT_LIMIT_JOB_MEMORY))
            return blocked("inherited-memory-limit", ERROR_SUCCESS);
    }
    if (argc == 1) return compare(0, inherited);
    HANDLE job = CreateJobObjectW(NULL, NULL);
    if (!job) return fail("CreateJobObject", GetLastError());
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION config = {0};
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION actual = {0};
    BOOL assigned = FALSE;
    config.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_PROCESS_MEMORY;
    config.ProcessMemoryLimit = 256u * 1024u * 1024u;
    int result;
    if (!SetInformationJobObject(job, JobObjectExtendedLimitInformation, &config, sizeof(config))) {
        result = fail("SetInformationJobObject", GetLastError());
    } else if (!AssignProcessToJobObject(job, GetCurrentProcess())) {
        DWORD error = GetLastError();
        result = inherited ? blocked("nested-job-refused", error) : fail("AssignProcessToJobObject", error);
    } else if (!IsProcessInJob(GetCurrentProcess(), job, &assigned) ||
               !QueryInformationJobObject(job, JobObjectExtendedLimitInformation, &actual, sizeof(actual), NULL)) {
        result = fail("Read back probe job", GetLastError());
    } else if (!assigned || !(actual.BasicLimitInformation.LimitFlags & JOB_OBJECT_LIMIT_PROCESS_MEMORY) ||
               actual.ProcessMemoryLimit != config.ProcessMemoryLimit) {
        result = fail("Verify probe process cap", ERROR_INVALID_DATA);
    } else {
        result = compare(actual.ProcessMemoryLimit, inherited);
    }
    CloseHandle(job);
    return result;
}
