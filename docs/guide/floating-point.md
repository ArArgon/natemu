# Floating point: fast and accurate modes

How natemu runs x86 floating point, and when to change the mode. Internals and the exact deviation lists:
[design/floating-point.md](../design/floating-point.md).

## The two modes

- **Fast** (the default). On an M3 or M4 SSE and AVX are exact. On an M1 or M2 a few rare corner cases differ from real x86: the sign or
  choice of a NaN result, some exception flags (denormal, underflow), and results just below the smallest normal number
  when flush-to-zero is set. Ordinary programs never notice; a program that prints such a NaN shows `nan` where x86 shows
  `-nan`.
- **Accurate** (`--fp accurate`, or `[engine] fp = "accurate"` in the launch file). Those cases are exact on an M1 or M2, and on every
  Mac old 32-bit floating point (x87) is computed in its full 80 bits. SSE and AVX code on an M3 or M4 does not change.

At startup natemu prints `natemu: fp: fast mode`, `fast mode, degraded (host lacks FEAT_AFP)` (M1, M2) or
`accurate mode`.

## Choosing

Stay in fast mode unless you are checking x86 floating-point results or flags bit for bit (a conformance suite, a
numerical library's tests), or a 32-bit program needs the x87's extra precision. Accurate mode needs a Mac that reports precise floating-point traps; M1 Pro, M2 Max and M4 do.

## The cost

On an M1 or M2, only programs that really hit the corner cases, or are built to, slow down: from about 0% (zstd) and 2.5% (avx) to 5%
(sqlite), 17 to 29% (LuaJIT) and 160 to 270% (the c-ray renderer, which uses flush-to-zero).

On every Mac, 32-bit programs doing their arithmetic in the old x87 unit slow down most: from about 7 times
(SciMark 2.0) to 15 times (the 32-bit c-ray renderer), because natemu then does the x87's 80-bit arithmetic in software.

## 32-bit programs on every Mac

In fast mode natemu computes x87 code with 64-bit doubles, not the x87's 80-bit format. A 32-bit program's `long double`
arithmetic therefore has the precision of `double`, and a few libm functions of 32-bit musl systems give wrong results; accurate
mode fixes both. Data that a program only copies through x87 registers arrives unchanged in both modes. 64-bit programs use SSE
and are mostly not affected. Details in the design page.

## Checking your Mac

`sh tools/fp_check/run.sh` runs the trap probe and the floating-point test families in both modes and writes
`$TMPDIR/fp_check/report.txt`.
