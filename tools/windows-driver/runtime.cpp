// What Visual C++'s start-up library would give the driver's user-mode parts. Everything else comes from Windows' own DLLs (imports.txt).
#include <windows.h>
#include <stdlib.h>
#pragma section(".CRT$XCA", read)
#pragma section(".CRT$XCZ", read)
#pragma section(".CRT$XLA", read)
#pragma section(".CRT$XLZ", read)
#pragma section(".tls", read, write)
#pragma section(".tls$ZZZ", read, write)
#pragma section(".rdata$T", read)

extern "C" {
int _fltused = 1;

#ifdef PROGRAM
int __cdecl wmain(ULONG argc, PWCHAR argv[]);
__declspec(dllimport) int __cdecl _configure_wide_argv(int mode);
__declspec(dllimport) int *__cdecl __p___argc(void);
__declspec(dllimport) wchar_t ***__cdecl __p___wargv(void);
typedef void(__cdecl *Init)(void);
__declspec(dllimport) int __cdecl _crt_atexit(Init f);
int __cdecl atexit(Init f) { return _crt_atexit(f); }
__declspec(allocate(".CRT$XCA")) const Init first = nullptr;    // the linker sorts the constructors of global objects in between
__declspec(allocate(".CRT$XCZ")) const Init last = nullptr;

void __cdecl start(void)
{
    for (const Init *f = &first; f != &last; f++)
        if (*f) (*f)();
    _configure_wide_argv(1);
    exit(wmain(*__p___argc(), *__p___wargv()));
}
#else
// The one block of thread-local data: Windows reads this table when it loads the DLL.
ULONG _tls_index;
__declspec(allocate(".tls")) char _tls_start = 0;
__declspec(allocate(".tls$ZZZ")) char _tls_end = 0;
__declspec(allocate(".CRT$XLA")) PIMAGE_TLS_CALLBACK tls_first = nullptr;
__declspec(allocate(".CRT$XLZ")) PIMAGE_TLS_CALLBACK tls_last = nullptr;
extern const IMAGE_TLS_DIRECTORY _tls_used;
__declspec(allocate(".rdata$T")) const IMAGE_TLS_DIRECTORY _tls_used = {
    (ULONG_PTR)&_tls_start, (ULONG_PTR)&_tls_end, (ULONG_PTR)&_tls_index, (ULONG_PTR)(&tls_first + 1), 0, 0};
#ifdef _M_IX86
__asm__(".globl __tls_array\n__tls_array = 44");                // where the 32-bit thread block keeps its table
#endif

// Functions for the unloading of the DLL. When the program ends instead, its memory goes with it.
static void(__cdecl *at_exit[8])(void);
static LONG at_exits;
int __cdecl atexit(void(__cdecl *f)(void))
{
    LONG n = InterlockedIncrement(&at_exits) - 1;
    if (n >= (LONG)ARRAYSIZE(at_exit)) return -1;
    at_exit[n] = f;
    return 0;
}

BOOL WINAPI DllMain(HINSTANCE, DWORD, LPVOID);
BOOL WINAPI start(HINSTANCE dll, DWORD reason, LPVOID process_ends)
{
    BOOL ok = DllMain(dll, reason, process_ends);
    if (reason == DLL_PROCESS_DETACH && !process_ends)
        for (LONG n = min(at_exits, (LONG)ARRAYSIZE(at_exit)); n--;)
            if (at_exit[n]) at_exit[n]();
    return ok;
}
#endif
}

#ifdef PROGRAM
void *__cdecl operator new(size_t n) { if (void *p = malloc(n)) return p; abort(); }
void *__cdecl operator new[](size_t n) { return operator new(n); }
void __cdecl operator delete(void *p) noexcept { free(p); }
void __cdecl operator delete[](void *p) noexcept { free(p); }
void __cdecl operator delete(void *p, size_t) noexcept { free(p); }
void __cdecl operator delete[](void *p, size_t) noexcept { free(p); }
#endif
