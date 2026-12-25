/* Compile-only comparison with the layouts and values in rust/src/win.rs. */

#include "routine.h"
#define SIZE(type, expected) _Static_assert(sizeof(type) == expected, #type " size")
#define ALIGN(type, expected) _Static_assert(_Alignof(type) == expected, #type " alignment")
#define OFFSET(type, field, expected) _Static_assert(offsetof(type, field) == expected, #type "." #field)
#define VALUE(name, expected) _Static_assert((name) == (expected), #name)
VALUE(STD_OUTPUT_HANDLE, 0xFFFFFFF5u);
VALUE(STD_ERROR_HANDLE, 0xFFFFFFF4u);
SIZE(MEMORYSTATUSEX, 64);
ALIGN(MEMORYSTATUSEX, 8);
OFFSET(MEMORYSTATUSEX, ullTotalPhys, 8);
OFFSET(MEMORYSTATUSEX, ullAvailPhys, 16);
OFFSET(MEMORYSTATUSEX, ullAvailExtendedVirtual, 56);
SIZE(TOKEN_ELEVATION, 4);
ALIGN(TOKEN_ELEVATION, 4);
SIZE(LUID_AND_ATTRIBUTES, 12);
OFFSET(LUID_AND_ATTRIBUTES, Attributes, 8);
SIZE(TOKEN_PRIVILEGES, 16);
OFFSET(TOKEN_PRIVILEGES, Privileges, 4);
_Static_assert(offsetof(TOKEN_PRIVILEGES, Privileges) + 2 * sizeof(LUID_AND_ATTRIBUTES) == 28, "two privileges");
SIZE(SYSTEM_FILECACHE_INFORMATION, 64);
SIZE(SYSTEM_BASIC_INFORMATION, 64);
OFFSET(SYSTEM_BASIC_INFORMATION, PageSize, 8);
OFFSET(SYSTEM_BASIC_INFORMATION, NumberOfPhysicalPages, 12);
SIZE(SYSTEM_PERFORMANCE_INFORMATION, 376);
OFFSET(SYSTEM_PERFORMANCE_INFORMATION, AvailablePages, 44);
SIZE(SYSTEM_PAGEFILE_INFORMATION, 32);
OFFSET(SYSTEM_PAGEFILE_INFORMATION, PageFileName, 16);
VALUE(SystemBasicInformation, 0);
VALUE(SystemPerformanceInformation, 2);
VALUE(SystemPageFileInformation, 18);
VALUE(SystemFileCacheInformation, 21);
ALIGN(SYSTEM_FILECACHE_INFORMATION, 8);
OFFSET(SYSTEM_FILECACHE_INFORMATION, PageFaultCount, 16);
OFFSET(SYSTEM_FILECACHE_INFORMATION, MinimumWorkingSet, 24);
OFFSET(SYSTEM_FILECACHE_INFORMATION, MaximumWorkingSet, 32);
OFFSET(SYSTEM_FILECACHE_INFORMATION, Flags, 60);
SIZE(MEMORY_COMBINE_INFORMATION, 16);
SIZE(MEMORY_COMBINE_INFORMATION_EX, 24);
SIZE(MEMORY_COMBINE_INFORMATION_EX2, 32);
ALIGN(MEMORY_COMBINE_INFORMATION_EX2, 8);
OFFSET(MEMORY_COMBINE_INFORMATION_EX2, PagesCombined, 8);
OFFSET(MEMORY_COMBINE_INFORMATION_EX2, Flags, 16);
OFFSET(MEMORY_COMBINE_INFORMATION_EX2, ProcessHandle, 24);
SIZE(IO_STATUS_BLOCK, 16);
ALIGN(IO_STATUS_BLOCK, 8);
OFFSET(IO_STATUS_BLOCK, Information, 8);
SIZE(SYSTEM_MEMORY_LIST_COMMAND, 4);
VALUE(MemoryEmptyWorkingSets, 2);
VALUE(MemoryFlushModifiedList, 3);
VALUE(MemoryPurgeStandbyList, 4);
VALUE(MemoryPurgeLowPriorityStandbyList, 5);
VALUE(SystemMemoryListInformation, 80);
VALUE(SystemFileCacheInformationEx, 81);
VALUE(SystemCombinePhysicalMemoryInformation, 130);
VALUE(SystemRegistryReconciliationInformation, 155);
VALUE(NTSTATUS_FROM_WIN32(ERROR_ACCESS_DENIED), (NTSTATUS)0xC0070005u);
