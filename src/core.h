// Mem Reduct
// Copyright (c) 2011-2026 Henry++

#pragma once

#include <stddef.h>

#if defined(_MSC_VER)
#include <sal.h>
#endif

#ifndef _In_
#define _In_
#endif
#ifndef _In_opt_
#define _In_opt_
#endif
#ifndef _Inout_
#define _Inout_
#endif
#ifndef _Out_
#define _Out_
#endif
#ifndef _In_reads_opt_
#define _In_reads_opt_(size)
#endif
#ifndef _Out_writes_opt_
#define _Out_writes_opt_(size)
#endif

#ifdef __cplusplus
extern "C" {
#endif

typedef enum _MR_CLI_ACTION
{
	MR_CLI_ACTION_NONE = 0,
	MR_CLI_ACTION_HELP,
	MR_CLI_ACTION_VERSION,
	MR_CLI_ACTION_STATUS,
	MR_CLI_ACTION_CLEAN
} MR_CLI_ACTION;

#define MR_CLI_OPTION_QUIET 0x00000001u
#define MR_CLI_OPTION_JSON 0x00000002u

// Cleanup region bits used by mr_resolve_clean_mask. They mirror
// REDUCT_MASK_ALL / REDUCT_MASK_DEFAULT / REDUCT_MASK_FREEZES in main.h;
// main.c verifies the values at compile time.
#define MR_CLEAN_MASK_ALL 0x000000FFu
#define MR_CLEAN_MASK_DEFAULT 0x000000E7u
#define MR_CLEAN_MASK_FREEZES 0x00000018u

// Parses only the arguments owned by Mem Reduct. The legacy switches used by
// routine's application bootstrap are left for routine; an unknown switch is
// rejected so that a mistyped command never starts the GUI by accident.
// argv excludes the executable name. Returns 0 for a supported command line
// (including an empty one, which means the normal GUI) and -1 for a usage error.
int mr_parse_cli (
	_In_ int argc,
	_In_reads_opt_ (argc) const wchar_t* const* argv,
	_Out_ MR_CLI_ACTION* action,
	_Out_ unsigned* options,
	_Out_ int* clean_full
);

// Returns the effective cleanup mask. Unknown bits are discarded, and a mask
// without any known bit falls back to MR_CLEAN_MASK_DEFAULT. A non-zero
// is_full is an explicit "all regions" request and overrides raw_mask.
unsigned mr_resolve_clean_mask (
	_In_ unsigned raw_mask,
	_In_ int is_full
);

// Applies the automatic-cleanup restriction to an already resolved mask: the
// freeze lists (MR_CLEAN_MASK_FREEZES) are removed unless freezing is allowed.
// Returns 0 when only the excluded bits were selected.
unsigned mr_filter_auto_mask (
	_In_ unsigned mask,
	_In_ int allow_freeze
);

// A localized status template is safe only when it contains exactly one %s
// conversion and all other percent signs are written as %%. No width, flags,
// positional parameters, %n, %hs/%ls or incomplete conversions are accepted.
int mr_status_template_is_safe (
	_In_opt_ const wchar_t* tmpl
);

// Expands a validated localized template into a distinct output buffer.
// If the template is invalid or the primary output does not fit, an English
// %s fallback is tried, then the value alone is copied with truncation.
// Returns 1 only when the primary template was rendered completely.
int mr_format_status (
	_Out_writes_opt_ (out_cch) wchar_t* out,
	_In_ size_t out_cch,
	_In_opt_ const wchar_t* tmpl,
	_In_opt_ const wchar_t* value,
	_In_opt_ const wchar_t* fallback
);

// Escapes a UTF-16 string for a JSON string literal in a UTF-8 buffer.
// The terminating NUL is written. Returns 0 when the output is truncated.
int mr_json_escape_utf8 (
	_In_opt_ const wchar_t* input,
	_Out_writes_opt_ (out_cch) char* out,
	_In_ size_t out_cch
);

#ifdef __cplusplus
}
#endif
