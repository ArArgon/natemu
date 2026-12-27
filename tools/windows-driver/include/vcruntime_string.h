// The string functions Visual C++'s run-time library keeps outside Microsoft's string.h; Windows' ucrtbase.dll has them all.
#pragma once
#include <vcruntime.h>
_CRT_BEGIN_C_HEADER
int __cdecl memcmp(const void *, const void *, size_t);
void *__cdecl memcpy(void *, const void *, size_t);
void *__cdecl memmove(void *, const void *, size_t);
void *__cdecl memset(void *, int, size_t);
_CONST_RETURN void *__cdecl memchr(const void *, int, size_t);
_CONST_RETURN char *__cdecl strchr(const char *, int);
_CONST_RETURN char *__cdecl strrchr(const char *, int);
_CONST_RETURN char *__cdecl strstr(const char *, const char *);
_CONST_RETURN wchar_t *__cdecl wcschr(const wchar_t *, wchar_t);
_CONST_RETURN wchar_t *__cdecl wcsrchr(const wchar_t *, wchar_t);
_CONST_RETURN wchar_t *__cdecl wcsstr(const wchar_t *, const wchar_t *);
_CRT_END_C_HEADER
