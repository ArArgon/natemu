// clang's intrin.h declares _setjmp with this type of Visual C++; nothing in the driver calls it.
#pragma once
typedef struct { __declspec(align(16)) unsigned char state[256]; } jmp_buf[1];
