// The part of Visual C++'s vcruntime.h that Microsoft's C headers (the SDK package's ucrt folder) use. The SDK holds
// everything else; this one file belongs to Visual Studio. Written for natemu from what those headers ask for.
#pragma once
#define _VCRUNTIME_H
#include <sal.h>
#include <vadefs.h>

#ifdef __cplusplus
#define _CRT_BEGIN_C_HEADER __pragma(pack(push, 8)) extern "C" {
#define _CRT_END_C_HEADER } __pragma(pack(pop))
typedef bool __crt_bool;
#else
#define _CRT_BEGIN_C_HEADER __pragma(pack(push, 8))
#define _CRT_END_C_HEADER __pragma(pack(pop))
typedef _Bool __crt_bool;
#endif
#define _CRT_PACKING 8

#define _CRT_STRINGIZE_(x) #x
#define _CRT_STRINGIZE(x) _CRT_STRINGIZE_(x)
#define _CRT_WIDE_(s) L##s
#define _CRT_WIDE(s) _CRT_WIDE_(s)
#define _CRT_CONCATENATE_(a, b) a##b
#define _CRT_CONCATENATE(a, b) _CRT_CONCATENATE_(a, b)
#define _CRT_UNPARENTHESIZE_(...) __VA_ARGS__
#define _CRT_UNPARENTHESIZE(...) _CRT_UNPARENTHESIZE_ __VA_ARGS__

#ifndef _CRTIMP
#define _CRTIMP __declspec(dllimport)
#endif
#ifndef _VCRTIMP
#define _VCRTIMP
#endif
#ifndef _MRTIMP
#define _MRTIMP
#endif
#define __CLRCALL_OR_CDECL __cdecl
#define __CLRCALL_PURE_OR_CDECL __cdecl
#define __CRTDECL __cdecl
#define _CRTNOALIAS __declspec(noalias)
#define _CRTRESTRICT __declspec(restrict)
#define _CRT_ALIGN(x) __declspec(align(x))
#ifndef _CRT_FUNCTIONS_REQUIRED
#define _CRT_FUNCTIONS_REQUIRED 1
#endif
#define _HAS_EXCEPTIONS 0
#define _HAS_NODISCARD 0
#define _NODISCARD
#define _CRT_DEPRECATE_TEXT(text)
#define _CRT_INSECURE_DEPRECATE_MEMORY(replacement)
#if defined __cplusplus
#define _CONST_RETURN const
#else
#define _CONST_RETURN
#endif

#ifdef _WIN64
typedef unsigned __int64 size_t;
typedef __int64 ptrdiff_t;
typedef __int64 intptr_t;
#else
typedef unsigned int size_t;
typedef int ptrdiff_t;
typedef int intptr_t;
#endif
#ifndef __cplusplus
typedef unsigned short wchar_t;
#endif
#define _SIZE_T_DEFINED
#define _PTRDIFF_T_DEFINED
#define _INTPTR_T_DEFINED
#define _WCHAR_T_DEFINED

#ifndef NULL
#ifdef __cplusplus
#define NULL 0
#else
#define NULL ((void *)0)
#endif
#endif
#define __crt_countof(a) (sizeof(a) / sizeof((a)[0]))
