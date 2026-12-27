// Visual C++'s va_list, in clang's terms (clang's own vadefs.h asks for this one).
#pragma once
#define _INC_VADEFS
typedef char *va_list;
#define _VA_LIST_DEFINED
#ifdef _WIN64
typedef unsigned __int64 uintptr_t;
#else
typedef unsigned int uintptr_t;
#endif
#define _UINTPTR_T_DEFINED
#define __crt_va_start(ap, x) __builtin_va_start(ap, x)
#define __crt_va_arg(ap, t) __builtin_va_arg(ap, t)
#define __crt_va_end(ap) __builtin_va_end(ap)
#define __crt_va_copy(d, s) __builtin_va_copy(d, s)
