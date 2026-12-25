// Mem Reduct
// Copyright (c) 2011-2026 Henry++

#include "core.h"

#include <stdint.h>

static int mr_is_switch (
	_In_ const wchar_t* value,
	_Out_ const wchar_t** body
)
{
	if ((value[0] == L'-' || value[0] == L'/') && value[1])
	{
		if (value[1] == L'-')
		{
			if (!value[2])
				return 0;

			*body = &value[2];
		}
		else
		{
			*body = &value[1];
		}

		return 1;
	}

	return 0;
}

static int mr_token_equals (
	_In_ const wchar_t* value,
	_In_ const wchar_t* expected
)
{
	while (*value && *expected)
	{
		wchar_t left = *value++;
		wchar_t right = *expected++;

		if (left >= L'A' && left <= L'Z')
			left = (wchar_t)(left + (L'a' - L'A'));

		if (right >= L'A' && right <= L'Z')
			right = (wchar_t)(right + (L'a' - L'A'));

		if (left != right)
			return 0;
	}

	return *value == 0 && *expected == 0;
}

static int mr_is_legacy_switch (
	_In_ const wchar_t* value
)
{
	// These switches are consumed by routine's application bootstrap. We must
	// not reject them, otherwise existing GUI launch shortcuts stop working.
	return mr_token_equals (value, L"minimized") ||
		mr_token_equals (value, L"portable") ||
		mr_token_equals (value, L"nowow64") ||
		mr_token_equals (value, L"install") ||
		mr_token_equals (value, L"uninstall");
}

int mr_parse_cli (
	_In_ int argc,
	_In_reads_opt_ (argc) const wchar_t* const* argv,
	_Out_ MR_CLI_ACTION* action,
	_Out_ unsigned* options,
	_Out_ int* clean_full
)
{
	MR_CLI_ACTION parsed_action = MR_CLI_ACTION_NONE;
	unsigned parsed_options = 0;
	int parsed_full = 0;

	if (!action || !options || !clean_full || argc < 0 || (argc > 0 && !argv))
		return -1;

	for (int i = 0; i < argc; i++)
	{
		const wchar_t* arg = argv[i];
		const wchar_t* body = NULL;
		MR_CLI_ACTION token_action = MR_CLI_ACTION_NONE;

		if (!arg || !mr_is_switch (arg, &body))
			return -1;

		if (mr_token_equals (body, L"help") || mr_token_equals (body, L"?"))
			token_action = MR_CLI_ACTION_HELP;
		else if (mr_token_equals (body, L"version"))
			token_action = MR_CLI_ACTION_VERSION;
		else if (mr_token_equals (body, L"status"))
			token_action = MR_CLI_ACTION_STATUS;
		else if (mr_token_equals (body, L"clean"))
			token_action = MR_CLI_ACTION_CLEAN;
		else if (mr_token_equals (body, L"clean:full"))
		{
			token_action = MR_CLI_ACTION_CLEAN;
			parsed_full = 1;
		}
		else if (mr_token_equals (body, L"quiet") || mr_token_equals (body, L"q"))
			parsed_options |= MR_CLI_OPTION_QUIET;
		else if (mr_token_equals (body, L"json"))
			parsed_options |= MR_CLI_OPTION_JSON;
		else if (mr_is_legacy_switch (body))
			continue;
		else
			return -1;

		if (token_action != MR_CLI_ACTION_NONE)
		{
			if (parsed_action != MR_CLI_ACTION_NONE)
				return -1;

			parsed_action = token_action;
		}
	}

	if (parsed_action == MR_CLI_ACTION_NONE)
	{
		if (parsed_options || parsed_full)
			return -1;
	}
	else if (parsed_action == MR_CLI_ACTION_HELP || parsed_action == MR_CLI_ACTION_VERSION)
	{
		if (parsed_options || parsed_full)
			return -1;
	}
	else
	{
		if ((parsed_options & MR_CLI_OPTION_QUIET) && (parsed_options & MR_CLI_OPTION_JSON))
			return -1;

		if (parsed_action == MR_CLI_ACTION_STATUS && (parsed_options & MR_CLI_OPTION_QUIET))
			return -1;
	}

	*action = parsed_action;
	*options = parsed_options;
	*clean_full = parsed_full;

	return 0;
}

unsigned mr_resolve_clean_mask (
	_In_ unsigned raw_mask,
	_In_ int is_full
)
{
	unsigned mask;

	if (is_full)
		return MR_CLEAN_MASK_ALL;

	mask = raw_mask & MR_CLEAN_MASK_ALL;

	return mask ? mask : MR_CLEAN_MASK_DEFAULT;
}

unsigned mr_filter_auto_mask (
	_In_ unsigned mask,
	_In_ int allow_freeze
)
{
	if (!allow_freeze)
		mask &= ~MR_CLEAN_MASK_FREEZES;

	return mask;
}

int mr_status_template_is_safe (
	_In_opt_ const wchar_t* tmpl
)
{
	unsigned count = 0;

	if (!tmpl)
		return 0;

	for (const wchar_t* p = tmpl; *p; ++p)
	{
		if (*p != L'%')
			continue;

		++p;

		if (*p == L'%')
			continue;

		if (*p == L's')
		{
			++count;
			continue;
		}

		return 0;
	}

	return count == 1;
}

static int mr_render_status (
	_Out_writes_opt_ (out_cch) wchar_t* out,
	_In_ size_t out_cch,
	_In_ const wchar_t* tmpl,
	_In_opt_ const wchar_t* value
)
{
	size_t pos = 0;

	if (!tmpl || !out || out_cch == 0)
		return 0;

	if (!value)
		value = L"";

	for (const wchar_t* p = tmpl; *p;)
	{
		const wchar_t* chunk = NULL;
		size_t chunk_length = 0;
		wchar_t percent = 0;

		if (*p == L'%')
		{
			if (p[1] == L'%')
			{
				percent = L'%';
				chunk = &percent;
				chunk_length = 1;
				p += 2;
			}
			else if (p[1] == L's')
			{
				chunk = value;
				chunk_length = 0;

				while (value[chunk_length])
					++chunk_length;

				p += 2;
			}
			else
			{
				return 0;
			}
		}
		else
		{
			chunk = p;
			chunk_length = 1;
			++p;
		}

		if (pos + chunk_length >= out_cch)
		{
			out[0] = 0;
			return 0;
		}

		for (size_t i = 0; i < chunk_length; i++)
			out[pos++] = chunk[i];
	}

	out[pos] = 0;

	return 1;
}

int mr_format_status (
	_Out_writes_opt_ (out_cch) wchar_t* out,
	_In_ size_t out_cch,
	_In_opt_ const wchar_t* tmpl,
	_In_opt_ const wchar_t* value,
	_In_opt_ const wchar_t* fallback
)
{
	if (!out || out_cch == 0)
		return 0;

	out[0] = 0;

	if (!value)
		value = L"";

	if (mr_status_template_is_safe (tmpl) && mr_render_status (out, out_cch, tmpl, value))
		return 1;

	if (fallback && fallback != tmpl && mr_status_template_is_safe (fallback) &&
		mr_render_status (out, out_cch, fallback, value))
	{
		return 0;
	}

	size_t pos = 0;

	while (value[pos] && pos + 1 < out_cch)
	{
		out[pos] = value[pos];
		++pos;
	}

	out[pos] = 0;

	return 0;
}

static int mr_hex_digit (
	_In_ unsigned value
)
{
	static const char digits[] = "0123456789abcdef";
	return digits[value & 0xFu];
}

static int mr_json_put (
	_In_ char* out,
	_In_ size_t out_cch,
	_Inout_ size_t* pos,
	_In_ char value
)
{
	if (*pos + 1 >= out_cch)
		return 0;

	out[(*pos)++] = value;

	return 1;
}

int mr_json_escape_utf8 (
	_In_opt_ const wchar_t* input,
	_Out_writes_opt_ (out_cch) char* out,
	_In_ size_t out_cch
)
{
	size_t pos = 0;

	if (!out || out_cch == 0)
		return 0;

	if (!input)
		input = L"";

	for (const wchar_t* p = input; *p; ++p)
	{
		uint32_t cp = (uint16_t)*p;

		if (cp >= 0xD800u && cp <= 0xDBFFu)
		{
			const uint32_t low = (uint16_t)p[1];

			if (low >= 0xDC00u && low <= 0xDFFFu)
			{
				cp = 0x10000u + ((cp - 0xD800u) << 10) + (low - 0xDC00u);
				++p;
			}
			else
			{
				cp = 0xFFFDu;
			}
		}
		else if (cp >= 0xDC00u && cp <= 0xDFFFu)
		{
			cp = 0xFFFDu;
		}

		const char* simple = NULL;

		switch (cp)
		{
			case L'"': simple = "\\\""; break;
			case L'\\': simple = "\\\\"; break;
			case L'\b': simple = "\\b"; break;
			case L'\f': simple = "\\f"; break;
			case L'\n': simple = "\\n"; break;
			case L'\r': simple = "\\r"; break;
			case L'\t': simple = "\\t"; break;
		}

		if (simple)
		{
			for (const char* q = simple; *q; ++q)
			{
				if (!mr_json_put (out, out_cch, &pos, *q))
					goto truncated;
			}
		}
		else if (cp < 0x20u)
		{
			if (!mr_json_put (out, out_cch, &pos, '\\') ||
				!mr_json_put (out, out_cch, &pos, 'u') ||
				!mr_json_put (out, out_cch, &pos, '0') ||
				!mr_json_put (out, out_cch, &pos, '0') ||
				!mr_json_put (out, out_cch, &pos, (char)mr_hex_digit (cp >> 4)) ||
				!mr_json_put (out, out_cch, &pos, (char)mr_hex_digit (cp)))
			{
				goto truncated;
			}
		}
		else if (cp < 0x80u)
		{
			if (!mr_json_put (out, out_cch, &pos, (char)cp))
				goto truncated;
		}
		else if (cp < 0x800u)
		{
			if (!mr_json_put (out, out_cch, &pos, (char)(0xC0u | (cp >> 6))) ||
				!mr_json_put (out, out_cch, &pos, (char)(0x80u | (cp & 0x3Fu))))
			{
				goto truncated;
			}
		}
		else if (cp < 0x10000u)
		{
			if (!mr_json_put (out, out_cch, &pos, (char)(0xE0u | (cp >> 12))) ||
				!mr_json_put (out, out_cch, &pos, (char)(0x80u | ((cp >> 6) & 0x3Fu))) ||
				!mr_json_put (out, out_cch, &pos, (char)(0x80u | (cp & 0x3Fu))))
			{
				goto truncated;
			}
		}
		else
		{
			if (!mr_json_put (out, out_cch, &pos, (char)(0xF0u | (cp >> 18))) ||
				!mr_json_put (out, out_cch, &pos, (char)(0x80u | ((cp >> 12) & 0x3Fu))) ||
				!mr_json_put (out, out_cch, &pos, (char)(0x80u | ((cp >> 6) & 0x3Fu))) ||
				!mr_json_put (out, out_cch, &pos, (char)(0x80u | (cp & 0x3Fu))))
			{
				goto truncated;
			}
		}
	}

	out[pos] = 0;

	return 1;

truncated:
	out[0] = 0;

	return 0;
}
