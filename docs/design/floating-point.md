# Floating point: design

How natemu keeps x86 floating point exact on Arm, and where it does not. For using the modes see
[guide/floating-point.md](../guide/floating-point.md). Code: the translator is FEX's (`third_party/FEX`); the trap path is
`crates/abi/src/fptrap.rs` and the resident's FP trap handler (`crates/abi/src/execution.rs`); the mode switch is
`Compiler::accurate_fp` in `crates/host/src/linux.rs`; the deviation registry is `tests/lib/fp_deviations.py`.

## Host checks and startup lines (all Macs)

The minimum is macOS 15: natemu uses Hypervisor.framework's interrupt-controller API (`hv_gic_*`), which is linked as a required import, so an older macOS refuses to load the binary. There is no runtime check for it. At startup natemu checks the vCPU for the hardware features it needs (FlagM, LSE, LSE2, the crypto extensions, Apple's TSO bit) and fails with one line naming everything missing, for example `natemu: host lacks lse2 pmull128`. Trapped floating-point exceptions are checked separately, by the resident at its first run (after the Linux path's startup lines): a host without them stops with `natemu: host lacks fptraps`, not merged into that line. A boot prints startup lines of the form `natemu: <topic>: <value>`, one decision each: `cpu` (the x86-64-v3 level plus what the guest CPU adds, computed from the host's features), `fp` (`fast mode`; on a Mac without FEAT_AFP, M1 or M2, `fast mode, degraded (host lacks FEAT_AFP)`: a few x86 floating-point corner cases differ, listed below; `--fp accurate` or `[engine] fp = "accurate"` prints `accurate mode`, which makes them exact (below)), `acceleration` (each host feature natemu can use for speed, `+` used and `-` the slower fallback code), `meltdown` (`speculation barriers` or `none`), and `code cache` (`pool on, disk 8192 MiB at ~/Library/Caches/natemu/fexc`: the shared template pool and the compile cache on disk, or `disk off`). Tools recognise these lines by those topics only: errors and warnings can also read `natemu: disk lock: ...`. If the compile cache cannot be opened, a later `natemu: code cache: disk off (reason)` line corrects it.


## Fast mode on a Mac without FEAT_AFP

On a Mac without FEAT_AFP (M1, M2) natemu's default floating-point mode, fast, keeps x86 results exact except for these
documented deviations (the M4 has none; the names are the ones `tests/lib/fp_deviations.py` and the test runners use):

- `masked-sse-de`: with DE masked, an SSE or AVX instruction on a denormal operand does not set MXCSR.DE (the result is right).
- `nan-results`: a NaN result can differ from x86 in sign or choice: the default NaN is positive, the one-instruction negated FMA forms (the scalar ones, the packed FNMADD and the first multiplicand of FNMSUB) flip a NaN's sign, two-NaN and three-NaN choices follow Arm's order (the addend of the packed FMSUB and FNMSUB and the subtracted lanes of FMADDSUB and FMSUBADD arrive quieted, so an SNaN there takes no priority), RSQRT's NaN has the other sign.
- `fma-invalid-flag`: an FMA of infinity times zero plus a QNaN, or plus an SNaN addend of the packed FMSUB, FNMSUB or the subtracted lanes of FMADDSUB and FMSUBADD, returns the default NaN and sets MXCSR.IE (x86: the NaN, quieted; no flag for a QNaN).
- `band-ue-flag`: with UE masked, a result just below the smallest normal number that rounds up to it can set MXCSR.UE (x86 judges tininess after rounding).
- `daz-ftz-band`: with DAZ and FTZ both set, a result just below the smallest normal number that rounds up to it is 0 instead of the smallest normal.
- `ftz-band`: with FTZ set and DAZ clear, a result whose exact value lies just below the smallest normal number, which x86 flushes to 0 (tiny after rounding to the destination precision) but Arm's denormal rounding carries up to the smallest normal, is the smallest normal instead of 0 (the flags are right).
- `x87-nan-results`: an x87 NaN result can differ from x86 in sign or choice: an invalid operation (0/0, infinity minus infinity, infinity times 0, the square root of a negative number) gives the positive default NaN where x86 gives the negative one, and an operation whose first operand is a quiet NaN and whose second is a signalling NaN returns the signalling one quieted where x86 keeps the quiet one (the first operand is ST(0), or the memory operand of FSUBR and FDIVR; a signalling NaN reaches an operation as an m64 operand or in a register loaded by FLD m80, FRSTOR or FXRSTOR; a signalling m32 operand is quieted when it is converted and never shows it; the flags are right).
- `masked-x87-de`: with DE masked, an x87 instruction on a denormal m32 or m64 operand does not set the status word's DE flag (the result is right).

The first six are about SSE and AVX code, the last two about x87 code (what 32-bit programs built for i686 use for all
their arithmetic). A program sees `x87-nan-results` when it prints such a NaN: `printf` shows `nan` where x86 shows
`-nan`. The two x87 items exist because keeping them exact costs a lot there: natemu would have to switch and read the
CPU's floating-point status around every single x87 operation, which makes x87-heavy 32-bit code more than a hundred times
slower (the table under "Accurate mode"). In 32-bit fast mode on a Mac without FEAT_AFP (when all exceptions are masked and neither DAZ nor FTZ is active, the default Windows/Linux userland configuration), natemu eliminates per-run and per-store `FPSR`/`FPCR` polling by arming `FPCR`'s sticky exception trap enables (`IOE`, `DZE`, `OFE`, `UFE`, `IXE`) per clear sticky flag and disarming each bit in EL1 on its first trap while shadowing `FPCR` in the guest-state frame (`X87_FPCR_TARGET`, `CUR_FPCR`, `SSE_FPCR_TARGET`). `VCVTPS2PH` with a rounding mode of its own (`PushRoundingMode`/`PopRoundingMode`) also switches via `SSE_FPCR_TARGET` and `CUR_FPCR` so restoring rounding never re-arms a trap bit cleared during execution. `ROUND*` never writes `FPCR`: `FRINTN`/`P`/`M`/`Z` gives the value and, with imm8 bit 3 clear, a `FRINTX` into a scratch register raises `PE`. With an x87 exception unmasked (rare: Linux programs run with all of them masked) x87 code is exact in fast mode too, at the slow speed.


## x87 deviations of fast mode on every Mac: registers hold doubles (`x87-doubles`)

In fast mode natemu's x87 registers are 64-bit doubles, not the x87's 80-bit format: 53 bits of precision instead of 64, and the
double's exponent range. 64-bit programs rarely notice (their floating point is SSE). 32-bit programs use the x87 for
everything, and these are the differences from hardware measured with Debian's i386 programs (M2 checkpoint A):

- `long double` arithmetic has the precision and range of `double`: `1 + LDBL_EPSILON == 1`, `LDBL_MAX / 2` is infinite.
- An unsigned 64-bit integer above 2^63 converted to `double` can be one unit in the last place off (it is rounded
  twice).
- Double code that relies on the extended exponent range overflows early: glibc's i386 `hypot` squares its arguments
  in the x87, so `hypot(5e298, 0)` is infinite.
- glibc's i386 `exp`, `expm1`, `sinh`, `cosh` and `tgamma` are off by tens to hundreds of units in the last place for
  large arguments; for ordinary arguments results agree with hardware to ten digits and more.
- musl's i386 libm is hit harder: it assumes the x87's 64-bit precision (`FLT_EVAL_METHOD` 2). Its argument reduction
  (`__rem_pio2`) rounds to the nearest multiple of π/2 by adding and subtracting `1.5/LDBL_EPSILON`, which gives an
  integer only with 64 bits, so `sin`, `cos` and `tan` of an argument that needs reducing are wrong, not imprecise:
  `cos(-8.79645943005142)` is −5.449 (hardware: −0.809), `cos(pi)` is 2.5e-10 off, and `lgamma`/`gamma` near negative
  integers are far off. `log2(2**1023)` is infinite and `ldexp(6993274598585239, -1126)` is 0 instead of 1e-323
  (observed; their mechanism not traced). Seen as 5 of CPython's 89 `test_math` tests failing in Alpine 3.24's i386
  userland; the same userland passes natively (distro-boot design, section 1b).
- The precision-control field of the x87 control word does nothing. A program that sets it to double (CPython does,
  around float formatting) gets the same results as on hardware.

- A computation whose intermediate result leaves the double's range or precision but fits the x87's sets the flags a
  double computation sets (UE, OE, PE) where hardware, working in 80 bits, sets none until the value is stored. Loading a
  64-bit integer above 2^53 sets PE at the load; hardware sets it when the value is rounded, and not for a copy (with PE
  unmasked, #MF follows at the next waiting x87 instruction). An 80-bit value loaded from memory is rounded without a flag, so
  storing it as a `double` sets no PE, OE or UE, and an unmasked one does not fault.
- An MMX register in a saved state (FXSAVE, XSAVE, FNSAVE) is its bits read as a `double` and widened to 80 bits, not the bits
  under exponent FFFFH. natemu's own save and restore gives the bits back; a debugger that reads them, or an image made
  elsewhere, does not.

**Copies are exact.** Programs also move data through the x87 without computing: gcc's 64-bit atomics on i686 and old
`memcpy` loops use FILD m64 and FISTP m64, and `long double` variables FLD and FSTP m80. Beside its double each register keeps
the value it stands for, in the upper half of its 16 bytes (`Exact` in `crates/abi/src/x87.rs`, `FEXC_X87_EXACT` in
`tools/fexc/shim/fexc_hook.h`): 0 when that is the double, the 64-bit integer itself, or the number of an entry in a table of
eight 80-bit values per vCPU, which only the resident writes and reads (FLD and FSTP m80 run there). FXCH, FLD ST(i), FCMOV,
branches, faults and state saves carry both halves; FISTP m64 stores the integer without converting back. Arithmetic uses the
double and clears the upper half, as an Arm scalar result does; with FEAT_AFP that needs FPCR.NEP clear, so x87 code runs with
AH alone. A restore of the x87 state (a task switch, a signal) rounds each value to its double to nearest, whatever FCW says: the
image does not tell how the value was rounded when it was loaded. A program that computes with another rounding mode can so see the
double of an integer above 2^53, or of a wider 80-bit value, move by one unit in the last place at a task switch. Tested by
`tests/fp/run_x87_copies.py`.

**In both modes** C1 does not report that an inexact result was rounded up (SDM Vol. 1, 8.1.3.3), and the last instruction and
data pointers and the opcode (8.1.8, 8.1.9) are stored as 0 and ignored by a restore: either would cost something at every x87
instruction.

Otherwise ordinary double arithmetic, casts to integers, the four rounding modes, comparisons, exception flags, and saving and
restoring the x87 state (signal frames included) match hardware, apart from the items in the next section and, in fast
mode on a Mac without FEAT_AFP, the two x87 items in the list above.


## Other x87 deviations of fast mode, by Mac

Two smaller differences in the x87 status word's flags. Both come from how the Mac's own
floating-point unit reports flags, and both were measured against a real x86 processor (an AMD Ryzen 7 8845HS):

- `x87-band-ue-flag` (Macs without FEAT_AFP: M1, M2): with UE masked, a result just below the smallest normal number of
  its format that rounds up to it sets the status word's UE flag: FST or FSTP m32 of a value just below the smallest
  normal `float`, and arithmetic whose result lies just below the smallest normal double. Arm judges "too small" before
  rounding, x86 after: the real processor sets only PE for that store, and for the arithmetic no flag at all (it works
  in 80 bits, `x87-doubles`).
- `x87-register-de` (Macs with FEAT_AFP: M4): an x87 instruction on a register that holds a denormal double sets the
  status word's DE flag. On x86 that register holds an ordinary 80-bit number and DE stays clear. A Mac without FEAT_AFP
  does not set it, which is x86's behaviour. Removing it on an M4 would mean testing every memory operand in software
  instead of taking the CPU's flag, which was measured at 55 to 85% more time on x87-heavy code
  (M2 fast-x87 findings, retired), so it stays.

The complete list of fast mode's x87 deviations is therefore: `x87-doubles`, C1 and the pointers everywhere; `x87-register-de` on Macs with FEAT_AFP;
`x87-band-ue-flag` on Macs without it; and there `x87-nan-results` and `masked-x87-de`.


## Accurate mode

`--fp accurate` (or `[engine] fp = "accurate"` in the launch file) computes x87 code in the x87's own 80 bits on every Mac, and
on a Mac without AFP makes every SSE and AVX item of the fast-mode list exact: the CPU traps on the cases that differ and
natemu's small EL1 runtime corrects the result, so it needs a host with precise floating-point traps (M1 Pro, M2 Max and M4 have
them; a required host feature). On a Mac with AFP SSE and AVX code is exact already and does not change. Fast mode stays the
default because fixing only the underflow or only the NaN cases always-on cost +16% to +18% on average.

**x87 in 80 bits.** A register's 16 bytes hold the 80-bit value. Add, subtract, multiply, divide, square root, compares and
conversions are inline integer code for ordinary numbers (`tools/fexc/shim/f80.S`, `f80r.S`; 32-bit code keeps the values in
general registers between instructions). Everything else calls the resident (`svc #F80`, `crates/runtime/src/f80.c`, SoftFloat and
128-bit cephes): denormals, infinities, NaNs, a rounding or precision control other than the usual one, FRNDINT, and the
transcendental instructions. The measure is Intel's manual (owner, December 26, 2026), not a given processor. Results and flags
of the arithmetic are the manual's, bit for bit, those of an unmasked overflow or underflow (an exponent adjusted by 24576)
included; the transcendental results are within the 1 unit in the last place it allows, and FSIN, FCOS,
FSINCOS and FPTAN reduce by the true π where processors use 66 bits of it. An instruction's flags wait in the pending byte where
it may still be undone (a store that can fault, an exception unmasked) and otherwise go straight to the exception word. What
remains (`x87-80`) is C1 and the instruction and data pointers, above. Tested by `tests/fp/run_x87_exact.py`
against integer arithmetic.

Cost, accurate against fast mode on M2 emulation (the guide has the summary): cray (`-ffast-math`) +163%, cray-strict
+273%, luajit +29%, luajit-interp +17%, sqlite about +5.5% (cause not attributed), avx about +2.5%, zstd about 0. 32-bit x87 code
(bench cases `guest-cray32-small` and `guest-scimark32`, M2 Max, commit `3bf6af3ab`, December 26, 2026, one run in each mode): c-ray
10.3 s against 0.67 s (15 times), SciMark 2.0 146 against 968 Mflops (a seventh of the speed).

To check a Mac: `sh tools/fp_check/run.sh` runs the trap probe and the floating-point and fault families (`tests/fp`,
`tests/faults`) in both modes and writes `$TMPDIR/fp_check/report.txt`.

## Open

- musl's i386 libm assumes 64-bit x87 precision (above): wrong in fast mode, right in accurate mode.
