// Mem Reduct core unit tests.
// Build and run through scripts/test-core.ps1 (MSVC x64).

#include "../src/core.h"

#include <stdio.h>
#include <string.h>
#include <wchar.h>

static int g_checks = 0;
static int g_failures = 0;

#define CHECK(condition, message) \
	do \
	{ \
		++g_checks; \
		if (!(condition)) \
		{ \
			++g_failures; \
			printf ("FAIL line %d: %s\n", __LINE__, message); \
		} \
	} while (0)

static int wcseq (const wchar_t* left, const wchar_t* right)
{
	if (!left || !right)
		return 0;

	while (*left && *right)
	{
		if (*left++ != *right++)
			return 0;
	}

	return *left == 0 && *right == 0;
}

typedef struct _PARSE_CASE
{
	const char* name;
	int argc;
	const wchar_t* argv[6];
	int expected_result;
	MR_CLI_ACTION expected_action;
	unsigned expected_options;
	int expected_full;
} PARSE_CASE;

static const PARSE_CASE g_parse_cases[] =
{
	/* Supported commands and option combinations. */
	{ "no arguments", 0, {0}, 0, MR_CLI_ACTION_NONE, 0, 0 },
	{ "--help", 1, { L"--help" }, 0, MR_CLI_ACTION_HELP, 0, 0 },
	{ "-help", 1, { L"-help" }, 0, MR_CLI_ACTION_HELP, 0, 0 },
	{ "/?", 1, { L"/?" }, 0, MR_CLI_ACTION_HELP, 0, 0 },
	{ "/help", 1, { L"/help" }, 0, MR_CLI_ACTION_HELP, 0, 0 },
	{ "--HELP case-insensitive", 1, { L"--HeLp" }, 0, MR_CLI_ACTION_HELP, 0, 0 },
	{ "--version", 1, { L"--version" }, 0, MR_CLI_ACTION_VERSION, 0, 0 },
	{ "-version", 1, { L"-VERSION" }, 0, MR_CLI_ACTION_VERSION, 0, 0 },
	{ "--status", 1, { L"--status" }, 0, MR_CLI_ACTION_STATUS, 0, 0 },
	{ "-status --json", 2, { L"-status", L"--json" }, 0, MR_CLI_ACTION_STATUS, MR_CLI_OPTION_JSON, 0 },
	{ "--json --status", 2, { L"--json", L"--status" }, 0, MR_CLI_ACTION_STATUS, MR_CLI_OPTION_JSON, 0 },
	{ "--clean", 1, { L"--clean" }, 0, MR_CLI_ACTION_CLEAN, 0, 0 },
	{ "-clean", 1, { L"-clean" }, 0, MR_CLI_ACTION_CLEAN, 0, 0 },
	{ "--clean:full", 1, { L"--clean:full" }, 0, MR_CLI_ACTION_CLEAN, 0, 1 },
	{ "-clean:full", 1, { L"-clean:full" }, 0, MR_CLI_ACTION_CLEAN, 0, 1 },
	{ "--clean --json", 2, { L"--clean", L"--json" }, 0, MR_CLI_ACTION_CLEAN, MR_CLI_OPTION_JSON, 0 },
	{ "--clean --quiet", 2, { L"--clean", L"--quiet" }, 0, MR_CLI_ACTION_CLEAN, MR_CLI_OPTION_QUIET, 0 },
	{ "-clean -q", 2, { L"-clean", L"-q" }, 0, MR_CLI_ACTION_CLEAN, MR_CLI_OPTION_QUIET, 0 },
	{ "--clean:full --json", 2, { L"--clean:full", L"--json" }, 0, MR_CLI_ACTION_CLEAN, MR_CLI_OPTION_JSON, 1 },
	{ "--clean:full --quiet", 2, { L"--clean:full", L"--quiet" }, 0, MR_CLI_ACTION_CLEAN, MR_CLI_OPTION_QUIET, 1 },
	{ "--clean -minimized", 2, { L"--clean", L"-minimized" }, 0, MR_CLI_ACTION_CLEAN, 0, 0 },
	{ "-minimized --help", 2, { L"-minimized", L"--help" }, 0, MR_CLI_ACTION_HELP, 0, 0 },
	{ "/clean:full /json", 2, { L"/clean:full", L"/json" }, 0, MR_CLI_ACTION_CLEAN, MR_CLI_OPTION_JSON, 1 },

	/* Routine's legacy switches do not start a CLI command. */
	{ "legacy minimized", 1, { L"-minimized" }, 0, MR_CLI_ACTION_NONE, 0, 0 },
	{ "legacy portable minimized", 2, { L"--portable", L"-minimized" }, 0, MR_CLI_ACTION_NONE, 0, 0 },
	{ "legacy nowow64", 1, { L"-nowow64" }, 0, MR_CLI_ACTION_NONE, 0, 0 },
	{ "legacy install", 1, { L"-install" }, 0, MR_CLI_ACTION_NONE, 0, 0 },
	{ "legacy uninstall", 1, { L"-uninstall" }, 0, MR_CLI_ACTION_NONE, 0, 0 },

	/* Invalid command lines. */
	{ "unknown long option", 1, { L"--bogus" }, -1, MR_CLI_ACTION_NONE, 0, 0 },
	{ "unknown after valid action", 2, { L"--clean", L"--bogus" }, -1, MR_CLI_ACTION_NONE, 0, 0 },
	{ "plain argument", 1, { L"clean" }, -1, MR_CLI_ACTION_NONE, 0, 0 },
	{ "empty argument", 1, { L"" }, -1, MR_CLI_ACTION_NONE, 0, 0 },
	{ "single dash", 1, { L"-" }, -1, MR_CLI_ACTION_NONE, 0, 0 },
	{ "triple dash", 1, { L"---help" }, -1, MR_CLI_ACTION_NONE, 0, 0 },
	{ "double slash", 1, { L"//help" }, -1, MR_CLI_ACTION_NONE, 0, 0 },
	{ "options without action", 1, { L"--json" }, -1, MR_CLI_ACTION_NONE, 0, 0 },
	{ "quiet without action", 1, { L"--quiet" }, -1, MR_CLI_ACTION_NONE, 0, 0 },
	{ "quiet and json", 3, { L"--clean", L"--quiet", L"--json" }, -1, MR_CLI_ACTION_NONE, 0, 0 },
	{ "status quiet", 2, { L"--status", L"--quiet" }, -1, MR_CLI_ACTION_NONE, 0, 0 },
	{ "help with json", 2, { L"--help", L"--json" }, -1, MR_CLI_ACTION_NONE, 0, 0 },
	{ "version with quiet", 2, { L"--version", L"--quiet" }, -1, MR_CLI_ACTION_NONE, 0, 0 },
	{ "duplicate help", 2, { L"--help", L"--help" }, -1, MR_CLI_ACTION_NONE, 0, 0 },
	{ "duplicate clean", 2, { L"--clean", L"--clean" }, -1, MR_CLI_ACTION_NONE, 0, 0 },
	{ "two different actions", 2, { L"--help", L"--version" }, -1, MR_CLI_ACTION_NONE, 0, 0 },
	{ "clean and clean:full", 2, { L"--clean", L"--clean:full" }, -1, MR_CLI_ACTION_NONE, 0, 0 },
	{ "legacy with json only", 2, { L"-minimized", L"--json" }, -1, MR_CLI_ACTION_NONE, 0, 0 },
	{ "null argument", 2, { L"--help", NULL }, -1, MR_CLI_ACTION_NONE, 0, 0 },
};

static void test_parse_cli (void)
{
	for (size_t i = 0; i < sizeof (g_parse_cases) / sizeof (g_parse_cases[0]); i++)
	{
		const PARSE_CASE* test = &g_parse_cases[i];
		MR_CLI_ACTION action = MR_CLI_ACTION_HELP;
		unsigned options = 0xFFFFFFFFu;
		int clean_full = -99;
		int result;

		result = mr_parse_cli (
			test->argc,
			(const wchar_t* const*)test->argv,
			&action,
			&options,
			&clean_full
		);

		++g_checks;

		if (result != test->expected_result)
		{
			++g_failures;
			printf ("FAIL parse %s: result %d, expected %d\n", test->name, result, test->expected_result);
			continue;
		}

		if (result == 0 &&
			(action != test->expected_action ||
			 options != test->expected_options ||
			 clean_full != test->expected_full))
		{
			++g_failures;
			printf (
				"FAIL parse %s: action %d options %u full %d; expected %d %u %d\n",
				test->name,
				(int)action,
				options,
				clean_full,
				(int)test->expected_action,
				test->expected_options,
				test->expected_full
			);
		}
	}

	{
		MR_CLI_ACTION action = MR_CLI_ACTION_NONE;
		unsigned options = 0;
		int clean_full = 0;

		CHECK (mr_parse_cli (0, NULL, &action, &options, &clean_full) == 0, "argc 0 and argv NULL is accepted");
		CHECK (mr_parse_cli (-1, NULL, &action, &options, &clean_full) == -1, "negative argc is rejected");
		CHECK (mr_parse_cli (1, NULL, &action, &options, &clean_full) == -1, "argc > 0 and argv NULL is rejected");
		CHECK (mr_parse_cli (1, g_parse_cases[1].argv, NULL, &options, &clean_full) == -1, "NULL action output is rejected");
		CHECK (mr_parse_cli (1, g_parse_cases[1].argv, &action, NULL, &clean_full) == -1, "NULL options output is rejected");
		CHECK (mr_parse_cli (1, g_parse_cases[1].argv, &action, &options, NULL) == -1, "NULL full output is rejected");
	}
}

static void test_template_validation (void)
{
	CHECK (mr_status_template_is_safe (L"Memory was released with %s result.") == 1, "typical template is safe");
	CHECK (mr_status_template_is_safe (L"%s") == 1, "just %s is safe");
	CHECK (mr_status_template_is_safe (L"%s %%") == 1, "escaped percent is safe");
	CHECK (mr_status_template_is_safe (L"100%%: %s") == 1, "escaped percent before value is safe");
	CHECK (mr_status_template_is_safe (L"%%: %s: %%") == 1, "escaped percents around value are safe");

	CHECK (mr_status_template_is_safe (NULL) == 0, "NULL template is unsafe");
	CHECK (mr_status_template_is_safe (L"") == 0, "empty template is unsafe");
	CHECK (mr_status_template_is_safe (L"no placeholder") == 0, "template without a conversion is unsafe");
	CHECK (mr_status_template_is_safe (L"%d") == 0, "%d is unsafe");
	CHECK (mr_status_template_is_safe (L"%n") == 0, "%n is unsafe");
	CHECK (mr_status_template_is_safe (L"%hs") == 0, "%hs is unsafe");
	CHECK (mr_status_template_is_safe (L"%ls") == 0, "%ls is unsafe");
	CHECK (mr_status_template_is_safe (L"%S") == 0, "%S is unsafe");
	CHECK (mr_status_template_is_safe (L"%10s") == 0, "field width is unsafe");
	CHECK (mr_status_template_is_safe (L"%-s") == 0, "field flags are unsafe");
	CHECK (mr_status_template_is_safe (L"%1$s") == 0, "positional parameters are unsafe");
	CHECK (mr_status_template_is_safe (L"%") == 0, "incomplete conversion is unsafe");
	CHECK (mr_status_template_is_safe (L"%%") == 0, "escaped percent without %s is unsafe");
	CHECK (mr_status_template_is_safe (L"%s %s") == 0, "two conversions are unsafe");
	CHECK (mr_status_template_is_safe (L"%s%%%s") == 0, "two conversions separated by an escape are unsafe");
}

static void test_status_formatting (void)
{
	wchar_t output[64];

	CHECK (mr_format_status (output, 64, L"%s", L"42 MB", NULL) == 1, "simple format succeeds");
	CHECK (wcseq (output, L"42 MB"), "simple format content");

	CHECK (mr_format_status (output, 64, L"Memory was released with %%s and %s result.", L"42 MB", NULL) == 1, "template expands escaped percent");
	CHECK (wcseq (output, L"Memory was released with %s and 42 MB result."), "escaped percent content");

	CHECK (mr_format_status (output, 64, L"Value: %s", L"%s", NULL) == 1, "value was not interpreted as a format");
	CHECK (wcseq (output, L"Value: %s"), "value with percent is copied literally");

	CHECK (mr_format_status (output, 64, L"%d", L"42 MB", L"fallback: %s") == 0, "invalid template uses fallback");
	CHECK (wcseq (output, L"fallback: 42 MB"), "fallback content");

	CHECK (mr_format_status (output, 64, L"%n", L"42 MB", NULL) == 0, "invalid template without fallback returns 0");
	CHECK (wcseq (output, L"42 MB"), "invalid template without fallback copies value");

	CHECK (mr_format_status (output, 8, L"prefix prefix %s suffix", L"42 MB", L"%s") == 0, "overflowing primary uses fallback");
	CHECK (wcseq (output, L"42 MB"), "overflow fallback content");

	CHECK (mr_format_status (output, 5, L"prefix %s", L"42 MB", NULL) == 0, "truncated value returns 0");
	CHECK (wcseq (output, L"42 M"), "value is truncated with a NUL terminator");

	CHECK (mr_format_status (output, 1, L"%s", L"42 MB", NULL) == 0, "one-character output is handled");
	CHECK (output[0] == 0, "one-character output contains only NUL");

	CHECK (mr_format_status (output, 64, NULL, L"42 MB", L"fallback %s") == 0, "NULL template uses fallback");
	CHECK (wcseq (output, L"fallback 42 MB"), "NULL template fallback content");

	CHECK (mr_format_status (output, 64, L"%d", L"42 MB", L"%d") == 0, "invalid fallback is skipped");
	CHECK (wcseq (output, L"42 MB"), "invalid fallback copies value");

	{
		const wchar_t* same = L"%d";
		CHECK (mr_format_status (output, 64, same, L"42 MB", same) == 0, "same pointer template and fallback is handled");
		CHECK (wcseq (output, L"42 MB"), "same pointer fallback content");
	}

	CHECK (mr_format_status (output, 64, L"%s", NULL, NULL) == 1, "NULL value renders as empty");
	CHECK (output[0] == 0, "NULL value leaves just the terminator");

	CHECK (mr_format_status (NULL, 64, L"%s", L"42 MB", NULL) == 0, "NULL output is rejected");
	CHECK (mr_format_status (output, 0, L"%s", L"42 MB", NULL) == 0, "zero capacity is rejected");
}

static void test_json_escape (void)
{
	char buffer[128];
	char expected[128];

	CHECK (mr_json_escape_utf8 (L"", buffer, sizeof (buffer)) == 1, "empty JSON string succeeds");
	CHECK (buffer[0] == 0, "empty JSON string is empty");

	CHECK (mr_json_escape_utf8 (L"abc", buffer, sizeof (buffer)) == 1, "plain ASCII JSON string succeeds");
	CHECK (strcmp (buffer, "abc") == 0, "plain ASCII content");

	CHECK (mr_json_escape_utf8 (L"a\"b\\c\n\t\r\b\f", buffer, sizeof (buffer)) == 1, "special JSON characters are escaped");
	CHECK (strcmp (buffer, "a\\\"b\\\\c\\n\\t\\r\\b\\f") == 0, "special JSON characters content");

	CHECK (mr_json_escape_utf8 (L"\x01\x1F", buffer, sizeof (buffer)) == 1, "control characters are escaped");
	CHECK (strcmp (buffer, "\\u0001\\u001f") == 0, "control characters content");

	CHECK (mr_json_escape_utf8 (L"\u0416", buffer, sizeof (buffer)) == 1, "two-byte UTF-8 character is escaped");
	CHECK (strcmp (buffer, "\xD0\x96") == 0, "two-byte UTF-8 content");

	CHECK (mr_json_escape_utf8 (L"\u20AC", buffer, sizeof (buffer)) == 1, "three-byte UTF-8 character is escaped");
	CHECK (strcmp (buffer, "\xE2\x82\xAC") == 0, "three-byte UTF-8 content");

	CHECK (mr_json_escape_utf8 (L"\U0001F600", buffer, sizeof (buffer)) == 1, "surrogate pair is escaped");
	CHECK (strcmp (buffer, "\xF0\x9F\x98\x80") == 0, "surrogate pair content");

	CHECK (mr_json_escape_utf8 (L"\xD800x", buffer, sizeof (buffer)) == 1, "lone high surrogate is replaced");
	CHECK (strcmp (buffer, "\xEF\xBF\xBD" "x") == 0, "lone high surrogate content");

	CHECK (mr_json_escape_utf8 (L"\xDC00", buffer, sizeof (buffer)) == 1, "lone low surrogate is replaced");
	CHECK (strcmp (buffer, "\xEF\xBF\xBD") == 0, "lone low surrogate content");

	CHECK (mr_json_escape_utf8 (NULL, buffer, sizeof (buffer)) == 1, "NULL JSON input succeeds as empty");
	CHECK (buffer[0] == 0, "NULL JSON input content");

	memset (buffer, 'X', sizeof (buffer));
	CHECK (mr_json_escape_utf8 (L"ab", buffer, 3) == 1, "JSON escape fits exactly with terminator");
	CHECK (strcmp (buffer, "ab") == 0, "JSON exact fit content");

	memset (buffer, 'X', sizeof (buffer));
	CHECK (mr_json_escape_utf8 (L"ab", buffer, 2) == 0, "JSON escape without room for terminator fails");
	CHECK (buffer[0] == 0, "truncated JSON escape clears output");

	CHECK (mr_json_escape_utf8 (L"ab", NULL, 2) == 0, "NULL JSON output is rejected");
	CHECK (mr_json_escape_utf8 (L"ab", buffer, 0) == 0, "zero JSON capacity is rejected");

	/* A byte buffer that exactly holds the escaped JSON must succeed. */
	memcpy (expected, "quote=\\\" slash=\\\\ line=\\n", sizeof ("quote=\\\" slash=\\\\ line=\\n"));
	CHECK (mr_json_escape_utf8 (L"quote=\" slash=\\ line=\n", buffer, sizeof ("quote=\\\" slash=\\\\ line=\\n")) == 1, "complex escape at exact size succeeds");
	CHECK (strcmp (buffer, expected) == 0, "complex escape content");
}

static void test_clean_mask_resolution (void)
{
	/* The configured mask from the profile must not be replaced by 0xE7. */
	CHECK (mr_resolve_clean_mask (0x3Bu, 0) == 0x3Bu, "configured mask 0x3B is kept");
	CHECK (mr_resolve_clean_mask (0x81u, 0) == 0x81u, "configured mask 0x81 is kept");
	CHECK (mr_resolve_clean_mask (0x01u, 0) == 0x01u, "single configured bit is kept");
	CHECK (mr_resolve_clean_mask (0xFFu, 0) == 0xFFu, "configured mask 0xFF is kept");
	CHECK (mr_resolve_clean_mask (0xE7u, 0) == 0xE7u, "configured default mask is kept");

	/* Zero and masks without known bits use the GUI default. */
	CHECK (mr_resolve_clean_mask (0u, 0) == 0xE7u, "zero configured mask uses the default");
	CHECK (mr_resolve_clean_mask (0x100u, 0) == 0xE7u, "only unknown bits fall back to the default");
	CHECK (mr_resolve_clean_mask (0x80000000u, 0) == 0xE7u, "high unknown bit falls back to the default");

	/* Unknown bits are discarded before the zero check. */
	CHECK (mr_resolve_clean_mask (0x1FFu, 0) == 0xFFu, "all known bits survive with an unknown bit");
	CHECK (mr_resolve_clean_mask (0xFFFFFF3Bu, 0) == 0x3Bu, "unknown high bits are masked off");
	CHECK (mr_resolve_clean_mask (0xFFFFu, 0) == 0xFFu, "16-bit mask is reduced to the known bits");
	CHECK (mr_resolve_clean_mask (0x1E7u, 0) == 0xE7u, "unknown bit plus default stays the default");
	CHECK ((mr_resolve_clean_mask (0xFFFFFFFFu, 0) & ~0xFFu) == 0u, "no unknown bit remains in the result");

	/* --clean:full ignores the configured mask and requests every region. */
	CHECK (mr_resolve_clean_mask (0u, 1) == 0xFFu, "full with a zero mask requests all regions");
	CHECK (mr_resolve_clean_mask (0x3Bu, 1) == 0xFFu, "full overrides a configured mask");
	CHECK (mr_resolve_clean_mask (0xFFFFFFFFu, 1) == 0xFFu, "full keeps only known region bits");
	CHECK ((mr_resolve_clean_mask (0xE7u, 1) & ~mr_resolve_clean_mask (0u, 0)) != 0u, "full adds regions outside the default");

	/* Automatic cleanup removes freeze lists (0x18) unless they are allowed. */
	CHECK (mr_filter_auto_mask (0xFFu, 0) == 0xE7u, "auto without permission excludes freezes");
	CHECK (mr_filter_auto_mask (0xFFu, 1) == 0xFFu, "auto with permission keeps freezes");
	CHECK (mr_filter_auto_mask (0x19u, 0) == 0x01u, "auto keeps non-freeze bits");
	CHECK (mr_filter_auto_mask (0x18u, 0) == 0u, "auto may end with an empty mask");
	CHECK (mr_filter_auto_mask (0x18u, 1) == 0x18u, "auto with permission keeps only freezes");
	CHECK (mr_filter_auto_mask (0x00u, 0) == 0x00u, "auto filter leaves an empty mask empty");
}

int main (void)
{
	test_parse_cli ();
	test_template_validation ();
	test_status_formatting ();
	test_json_escape ();
	test_clean_mask_resolution ();

	if (g_failures != 0)
	{
		printf ("%d of %d checks failed.\n", g_failures, g_checks);
		return 1;
	}

	printf ("All %d core checks passed.\n", g_checks);
	return 0;
}
