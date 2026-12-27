// The part of Visual C++'s vcruntime_startup.h that Microsoft's corecrt_startup.h uses. Written for natemu.
#pragma once
#include <vcruntime.h>
typedef enum _crt_argv_mode { _crt_argv_no_arguments, _crt_argv_unexpanded_arguments, _crt_argv_expanded_arguments } _crt_argv_mode;
