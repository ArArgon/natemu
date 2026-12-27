.text
// 80-bit x87 operations for ordinary numbers and zeros, FCW round-to-nearest and 64-bit precision.
// Forward branches only. x0-x3 and T0-T5 are written; x28 is the guest-state page. In v0, v1; out v0 (or x0).
// Each op: falls out at its end when done; branches to its SLOW label otherwise (nothing written before that but scratch).
#ifndef T0
#define T0 9
#define T1 10
#define T2 11
#define T3 12
#define T4 13
#define T5 14
#endif
#define CAT_(a,b) a##b
#define CAT(a,b) CAT_(a,b)
#define xA CAT(x,T0)
#define wA CAT(w,T0)
#define xB CAT(x,T1)
#define wB CAT(w,T1)
#define xC CAT(x,T2)
#define wC CAT(w,T2)
#define xD CAT(x,T3)
#define wD CAT(w,T3)
#define xE CAT(x,T4)
#define xF CAT(x,T5)
// REG (32-bit code): the operands are (significand, sign and exponent) in general registers, a = (I0, I1), b = (I2, I3).
#ifdef REG
#define NAME(n) f80r_##n
#define xIA CAT(x,I0)
#define wIA CAT(w,I1)
#define xIAe CAT(x,I1)
#define xIB CAT(x,I2)
#define wIB CAT(w,I3)
#define xIBe CAT(x,I3)
#endif
#define FCW 0x4b0
#define EXC 0x4b4

.macro BEGIN name
.p2align 4
.globl _\name
_\name:
.endm
.macro FINISH name
.globl _\name\()_end
_\name\()_end:
        ret
.endm
// FCW bits 11:8 must be 0011: round to nearest, 64-bit precision.
.macro CONTROL slow
        ldrh    w0, [x28, #FCW]
        ubfx    w0, w0, #8, #4
        eor     w0, w0, #3
        cbnz    w0, \slow
.endm
// FCW bits 11:10 (rounding control) only: conversions ignore the precision control.
.macro CONTROL_RC slow
        ldrh    w3, [x28, #FCW]
        ubfx    w3, w3, #10, #2
        cbnz    w3, \slow
.endm
.macro SLOW code
#ifdef TEST
        mov     x17, #1
#else
#ifdef REG
        fmov    d0, xIA
        mov     v0.d[1], xIAe
        fmov    d1, xIB
        mov     v1.d[1], xIBe
#endif
        movz    w0, #\code
        svc     #7
#endif
.endm
.macro UNPACKA
#ifdef REG
        mov     x0, xIA
        mov     w1, wIA
#else
        fmov    x0, d0
        umov    w1, v0.h[4]
#endif
.endm
.macro UNPACK
        UNPACKA
#ifdef REG
        mov     x2, xIB
        mov     w3, wIB
#else
        fmov    x2, d1
        umov    w3, v1.h[4]
#endif
        and     wA, w1, #0x7fff
        and     wB, w3, #0x7fff
.endm
.macro ORDINARY other
        and     xC, x0, x2
        tbz     xC, #63, \other
        add     wC, wA, #1
        add     wD, wB, #1
        orr     wC, wC, wD
        tbnz    wC, #15, \other
        cbz     wA, \other              // (a pseudo-denormal: exponent 0 with the integer bit)
        cbz     wB, \other
.endm
// PE when x2 (the bits below the result) is not zero.
.macro INEXACT
        cbz     x2, 77f
        ldrb    wC, [x28, #EXC]
        tbnz    wC, #4, 77f
        orr     wC, wC, #0x10
        strb    wC, [x28, #EXC]
77:
.endm
// x0 (bit 63 set) rounded by x2; exponent wA, sign bit 15 of w1.
.macro ROUNDPACK slow
        and     xB, x0, #1
        orr     xB, xB, x2, lsl #1
        neg     xC, xB
        orr     xB, xB, xC
        and     xB, xB, x2
        add     x0, x0, xB, lsr #63
        cbnz    x0, 71f
        mov     x0, #0x8000000000000000
        add     wA, wA, #1
71:     sub     wB, wA, #1
        mov     wC, #0x7ffd
        sub     wC, wC, wB
        orr     wB, wB, wC
        tbnz    wB, #31, \slow
        and     w1, w1, #0x8000
        orr     wA, wA, w1
        fmov    d0, x0
        mov     v0.d[1], xA
        INEXACT
.endm

BEGIN f80_mul
        CONTROL 9f
        UNPACK
        ORDINARY 20f
        eor     w1, w1, w3
        add     wA, wA, wB
        mov     wB, #16382
        sub     wA, wA, wB
        umulh   x3, x0, x2
        mul     x2, x0, x2
        mov     x0, x3
        tbnz    x0, #63, 2f
        extr    x0, x0, x2, #63
        lsl     x2, x2, #1
        sub     wA, wA, #1
2:      ROUNDPACK 9f
        b       8f
20:     // a zero times an ordinary number or a zero
        orr     xC, x0, xA              // a is zero
        orr     xD, x2, xB              // b is zero
        cbz     xC, 21f
        cbnz    xD, 9f
        mov     x2, x0
        mov     wB, wA
21:     // the other: (x2, wB), zero or ordinary
        orr     xD, x2, xB
        cbz     xD, 22f
        tbz     x2, #63, 9f
        cbz     wB, 9f                  // a pseudo-denormal: DE
        add     wD, wB, #1
        tbnz    wD, #15, 9f
22:     eor     w1, w1, w3
        and     w1, w1, #0x8000
        movi    d0, #0
        mov     v0.d[1], x1
        b       8f
9:      SLOW    1
8:
FINISH f80_mul

.macro ADDSUB
        ORDINARY 20f
        sub     wC, wA, wB
        tbz     wC, #31, 2f
        neg     wC, wC
        mov     xD, x0
        mov     x0, x2
        mov     x2, xD
        mov     wD, w1
        mov     w1, w3
        mov     w3, wD
        mov     wA, wB
2:      eor     wD, w1, w3
        lsr     wB, wC, #6
        cbnz    wB, 30f                 // 64 or more apart
        cbnz    wC, 3f
        tbnz    wD, #15, 5f
        // the same exponent and sign: a carry always
        mov     x3, #0
        b       6f
3:      neg     wB, wC
        lsl     x3, x2, xB
        lsr     x2, x2, xC
        tbnz    wD, #15, 4f
        // the same sign, d in 1..63: carried iff bit 63 is now clear
        // or the sum passed 2^64 leaving it set: impossible, the addend is below 2^63 and the sum below 2^64 + 2^63
        add     x0, x0, x2
        mov     x2, x3
        tbnz    x0, #63, 7f
        b       61f
6:      add     x0, x0, x2
        mov     x2, #0
61:     // the carry: (1:x0:x2) >> 1, sticky
        and     xD, x0, #1
        and     x3, x2, #1
        orr     x2, x3, x2, lsr #1
        orr     x2, x2, xD, lsl #63
        lsr     x0, x0, #1
        orr     x0, x0, #0x8000000000000000
        add     wA, wA, #1
        b       7f
5:      // the same exponent, opposite signs: exact
        sub     xD, x0, x2
        cbz     xD, 23f
        lsr     x0, x0, #1              // |a - b| < 2^63, so the sign of the halves' difference (or of xD) tells
        lsr     x2, x2, #1
        sub     x0, x0, x2
        cbnz    x0, 51f
        mov     x0, xD                  // the halves are equal: a - b is +1 or -1
51:     asr     x3, x0, #63
        eor     x0, xD, x3
        sub     x0, x0, x3
        and     w3, w3, #0x8000
        eor     w1, w1, w3
        mov     x2, #0
        b       11f
4:      // opposite signs, d in 1..63: (x0:0) - (x2:x3)
        neg     xD, x3
        orr     xB, x3, xD
        sub     x0, x0, x2
        sub     x0, x0, xB, lsr #63
        mov     x2, xD
        tbnz    x0, #63, 7f
        cbnz    x0, 11f
        mov     x0, x2                  // every bit of the high word cancelled
        mov     x2, #0
        sub     wA, wA, #64
11:     clz     xD, x0
        lsl     x0, x0, xD
        sub     wA, wA, wD
        neg     wB, wD
        lsr     x3, x2, xB
        orr     x0, x0, x3
        lsl     x2, x2, xD
7:      ROUNDPACK 9f
        b       8f
30:     // 64 or more apart. The same sign: the larger, inexact (d = 64: rounds by the smaller)
        sub     wB, wC, #64
        cbz     wB, 9f                  // exactly 64: rare, slow
        sub     wB, wC, #65
        cbz     wB, 9f
        // d >= 66: below a quarter unit in the last place even after a borrow normalises: the larger number itself
        lsl     x3, x0, #1
        cbz     x3, 9f                  // a power of two minus a little: slow
        mov     x2, #1
        fmov    d0, x0
        and     w1, w1, #0x8000
        orr     wA, wA, w1
        mov     v0.d[1], xA
        INEXACT
        b       8f
20:     orr     xC, x0, xA
        orr     xD, x2, xB
        cbz     xC, 21f
        cbnz    xD, 9f
        // b is zero: a, when ordinary
        tbz     x0, #63, 9f
        cbz     wA, 9f
        add     wC, wA, #1
        tbnz    wC, #15, 9f
        fmov    d0, x0
        mov     v0.d[1], x1
        b       8f
21:     cbz     xD, 24f
        tbz     x2, #63, 9f
        cbz     wB, 9f
        add     wC, wB, #1
        tbnz    wC, #15, 9f
        fmov    d0, x2
        mov     v0.d[1], x3
        b       8f
24:     and     w1, w1, w3              // both zero: negative only when both are
        movi    d0, #0
        mov     v0.d[1], x1
        b       8f
23:     movi    v0.2d, #0               // x - x: +0
.endm

BEGIN f80_add
        CONTROL 9f
        UNPACK
        ADDSUB
        b       8f
9:      SLOW    2
8:
FINISH f80_add

BEGIN f80_sub
        CONTROL 9f
        UNPACK
        eor     w3, w3, #0x8000
        ADDSUB
        b       8f
9:      SLOW    3
8:
FINISH f80_sub

// One 32-bit digit: x3 = q, x0 = remainder < d, of (x0 : top 32 bits \lo) / x2; xC = x2 >> 32.
.macro DIGIT lo
        udiv    x3, x0, xC
        extr    xD, x0, \lo, #32
        lsr     x0, x0, #32
        mul     xE, x3, x2
        subs    xD, xD, xE
        umulh   xE, x3, x2
        sbc     x0, x0, xE
        tbz     x0, #63, 41f
        sub     x3, x3, #1
        adds    xD, xD, x2
        adc     x0, x0, xzr
        tbz     x0, #63, 41f
        sub     x3, x3, #1
        adds    xD, xD, x2
        adc     x0, x0, xzr
        tbz     x0, #63, 41f
        sub     x3, x3, #1
        add     xD, xD, x2
41:     mov     x0, xD
.endm

BEGIN f80_div
        CONTROL 9f
        UNPACK
        ORDINARY 20f
        mrs     xF, nzcv
        eor     w1, w1, w3
        sub     wA, wA, wB
        mov     wB, #16382
        add     wA, wA, wB
        mov     xB, #0
        cmp     x0, x2
        b.lo    2f
        lsl     xB, x0, #63
        lsr     x0, x0, #1
        add     wA, wA, #1
2:      lsr     xC, x2, #32
        DIGIT   xB
        lsl     xB, x3, #32
        DIGIT   xzr
        orr     x3, x3, xB              // the quotient; x0 the remainder
        sub     xB, x2, x0              // d - r
        cmp     x0, xB
        cset    w2, hs
        cmp     x0, #0
        cset    wB, ne
        orr     x2, xB, x2, lsl #63
        msr     nzcv, xF
        mov     x0, x3
        ROUNDPACK 9f
        b       8f
20:     orr     xC, x0, xA              // zero divided by an ordinary number
        cbnz    xC, 9f
        tbz     x2, #63, 9f
        cbz     wB, 9f                  // a pseudo-denormal: DE
        add     wC, wB, #1
        tbnz    wC, #15, 9f
        eor     w1, w1, w3
        and     w1, w1, #0x8000
        movi    d0, #0
        mov     v0.d[1], x1
        b       8f
9:      SLOW    4
8:
FINISH f80_div

BEGIN f80_sqrt
        CONTROL 9f
        fmov    x0, d0
        umov    w1, v0.h[4]
        tbz     x0, #63, 20f
        tbnz    w1, #15, 9f
        cbz     w1, 9f
        add     wA, w1, #1
        tbnz    wA, #15, 9f
        mrs     xF, nzcv
        // e = 2k + odd (unbiased): the result's exponent is k
        eor     w2, w1, #1
        and     w2, w2, #1              // odd (the bias is odd)
        sub     wA, w1, w2
        mov     wB, #16383
        add     wA, wA, wB
        lsr     wA, wA, #1
        // M = m << (63 + odd); a = M / 2^126 in [1, 4)
        // the estimate: 1 / sqrt(a) from the double 1.m x 2^odd (frsqrte raises no flag for it)
        ubfx    x3, x0, #11, #52
        mov     wB, #1023
        add     wB, wB, w2
        orr     x3, x3, xB, lsl #52
        fmov    d0, x3
        frsqrte d0, d0
        fmov    x3, d0
        lsl     x3, x3, #10
        and     x3, x3, #0x3fffffffffffffff
        orr     x3, x3, #0x4000000000000000   // R, Q1.63
        eor     w1, w2, #1
        lsr     xB, x0, x1              // a, Q2.62 (a bit lost when even)
        mov     xC, #0x3000000000000000
.rept 3
        umulh   xD, x3, x3
        umulh   xD, xD, xB
        sub     xD, xC, xD
        umulh   x3, x3, xD
        lsl     x3, x3, #3
.endr
        // M = (xB : xC)
        lsl     xC, x0, #63
        cmp     w2, #0
        csel    xC, xzr, xC, ne
        // s = a * R, one correction by the remainder
        umulh   x0, xB, x3
        lsl     x0, x0, #2
        mul     xD, x0, x0
        umulh   xE, x0, x0
        subs    xD, xC, xD
        sbc     xE, xB, xE
        extr    xD, xE, xD, #16
        lsr     x3, x3, #1
        smulh   xD, xD, x3
        add     x0, x0, xD, asr #46
        // the remainder again, and s to the floor (at most two steps either way)
        mul     xD, x0, x0
        umulh   xE, x0, x0
        subs    xD, xC, xD
        sbc     xE, xB, xE
.rept 2
        tbz     xE, #63, 42f
        sub     x0, x0, #1
        lsl     x3, x0, #1
        orr     x3, x3, #1
        lsr     x1, x0, #63
        adds    xD, xD, x3
        adc     xE, xE, x1
.endr
42:
.rept 2
        lsl     x3, x0, #1              // 2s + 1 = (x1 : x3)
        orr     x3, x3, #1
        lsr     x1, x0, #63
        subs    x3, xD, x3
        sbcs    x1, xE, x1
        b.lt    43f
        mov     xD, x3
        mov     xE, x1
        add     x0, x0, #1
.endr
43:     // round up iff the remainder is above s
        cmp     xD, x0
        cset    w2, hi
        cmp     xE, #0
        csinc   w2, w2, wzr, eq
        orr     xD, xD, xE
        cmp     xD, #0
        cset    wD, ne
        orr     x2, xD, x2, lsl #63
        msr     nzcv, xF
        mov     w1, #0
        ROUNDPACK 9f
        b       8f
20:     and     wA, w1, #0x7fff         // a zero of either sign: itself
        orr     xA, xA, x0
        cbz     xA, 8f
9:      SLOW    5
8:
FINISH f80_sqrt

// A double or float in d0 to 80 bits, in (T0, T1); an exponent field in the middle half or a zero.
// (No branch on a zero: which operands are zero depends on the data.)
.macro LOADF ebits, bias, code
        add     w2, w1, #(1 << \ebits) - 1
        lsr     w2, w2, #\ebits         // 1: the exponent is not 0
        orr     xA, x0, x2, lsl #63
        sub     x0, xA, #1
        orr     x0, x0, xA
        tbz     x0, #63, 9f             // a denormal
        add     w0, w1, #1
        tbnz    w0, #\ebits, 9f         // an infinity or a NaN
        neg     w2, w2
        and     w2, w2, #\bias
        add     w1, w1, w2
        bfi     w1, w3, #15, #1
        mov     wB, w1
        b       8f
9:      SLOW    \code
#ifndef TEST
        fmov    xA, d0
        umov    wB, v0.h[4]
#endif
8:
#ifdef TEST
        cbnz    x17, 7f
        fmov    d0, xA
        mov     v0.d[1], xB
7:
#endif
.endm
BEGIN f80_ld64
        fmov    x0, d0
        ubfx    x1, x0, #52, #11
        lsr     x3, x0, #63
        ubfiz   x0, x0, #11, #52
        LOADF   11, 0x3c00, 6
FINISH f80_ld64
BEGIN f80_ld32
        fmov    w0, s0
        ubfx    x1, x0, #23, #8
        lsr     w3, w0, #31
        ubfiz   x0, x0, #40, #23
        LOADF   8, 0x3f80, 7
FINISH f80_ld32

.macro STOREF shift, mbits, bias, lim, code
        CONTROL_RC 9f
        UNPACKA
        and     wA, w1, #0x7fff
        tbz     x0, #63, 20f
        mov     wB, #\bias + 1
        sub     wA, wA, wB              // the result's exponent - 1
        mov     wB, #\lim
        sub     wB, wB, wA
        orr     wB, wB, wA
        tbnz    wB, #31, 9f
        and     x2, x0, #(1 << \shift) - 1
        lsr     x0, x0, #\shift
        and     xB, x0, #1
        add     xB, xB, x2
        mov     xC, #(1 << (\shift - 1)) - 1
        add     xB, xB, xC
        add     x0, x0, xB, lsr #\shift
        add     x0, x0, xA, lsl #\mbits
.endm
BEGIN f80_st64
        STOREF  11, 52, 15360, 2044, 8
        ubfx    x1, x1, #15, #1
        orr     x0, x0, x1, lsl #63
        fmov    d0, x0
        INEXACT
        b       8f
20:     orr     xA, xA, x0
        cbnz    xA, 9f
        ubfx    x1, x1, #15, #1
        lsl     x1, x1, #63
        fmov    d0, x1
        b       8f
9:      SLOW    8
8:
FINISH f80_st64
BEGIN f80_st32
        STOREF  40, 23, 16256, 252, 9
        ubfx    x1, x1, #15, #1
        orr     x0, x0, x1, lsl #31
        fmov    s0, w0
        INEXACT
        b       8f
20:     orr     xA, xA, x0
        cbnz    xA, 9f
        ubfx    x1, x1, #15, #1
        lsl     x1, x1, #31
        fmov    s0, w1
        b       8f
9:      SLOW    9
8:
FINISH f80_st32

// v0 against v1: x0 = EQ | LT << 1 | UNORDERED << 2.
BEGIN f80_cmp
        UNPACK
        add     wC, wA, #1
        add     wD, wB, #1
        orr     wC, wC, wD
        tbnz    wC, #15, 9f
        // ordinary or zero: the integer bit is set exactly when the number is not zero
        orr     xC, x0, xA
        cbz     xC, 1f
        tbz     x0, #63, 9f
        cbz     wA, 9f                  // (a pseudo-denormal)
1:      orr     xD, x2, xB
        cbz     xD, 2f
        tbz     x2, #63, 9f
        cbz     wB, 9f
2:      orr     xD, xC, xD
        cbz     xD, 5f                  // both zero: equal
        eor     wC, w1, w3
        tbnz    wC, #15, 4f
        mrs     xC, nzcv
        cmp     wA, wB
        b.ne    3f
        cmp     x0, x2
3:
        cset    w2, eq
        cset    w0, lo
        msr     nzcv, xC
        eor     w3, w2, #1
        ubfx    w1, w1, #15, #1
        and     w1, w1, w3              // both negative and not equal: the other way round
        eor     w0, w0, w1
        orr     w0, w2, w0, lsl #1
        b       8f
4:      ubfx    w0, w1, #15, #1         // different signs
        lsl     w0, w0, #1
        b       8f
5:      mov     w0, #1
        b       8f
9:      SLOW    10
8:
FINISH f80_cmp

// v0 to an integer in x0 (rounding control nearest or toward zero; the truncating forms ignore it).
.macro TOINT lim, trunc, code
        UNPACKA
        and     wA, w1, #0x7fff
.if \trunc
        mov     w3, #3
.else
        ldrh    w3, [x28, #FCW]
        ubfx    w3, w3, #10, #2
        ubfx    wB, w3, #1, #1
        eor     wB, wB, w3
        tbnz    wB, #0, 9f              // up or down
.endif
        tbz     x0, #63, 20f
        mov     wB, #16382
        sub     wA, wA, wB              // E + 1
        tbnz    wA, #31, 21f            // below a half
        mov     wB, #\lim + 1
        sub     wB, wB, wA
        tbnz    wB, #31, 9f
        // integer x0, fraction x2
        neg     wB, wA                  // 64 - (E + 1), 0 for E = -1
        lsl     x2, x0, xA
        lsr     x0, x0, xB
        cbnz    wA, 1f
        mov     x0, #0
1:      tbnz    w3, #0, 2f
        and     xB, x0, #1
        orr     xB, xB, x2, lsl #1
        neg     xC, xB
        orr     xB, xB, xC
        and     xB, xB, x2
        add     x0, x0, xB, lsr #63
2:      tbz     w1, #15, 3f
        neg     x0, x0
3:      INEXACT
        b       8f
20:     orr     xA, xA, x0
        cbnz    xA, 9f
        b       8f
21:     mov     x0, #0
        mov     x2, #1
        INEXACT
        b       8f
9:      SLOW    \code
8:
.endm
.irp t,0,1
BEGIN f80_int16_\t
        TOINT 13, \t, 16 + \t
FINISH f80_int16_\t
BEGIN f80_int32_\t
        TOINT 29, \t, 18 + \t
FINISH f80_int32_\t
BEGIN f80_int64_\t
        TOINT 61, \t, 20 + \t
FINISH f80_int64_\t
.endr

#ifdef TEST
// void f80_run(fn, state*): state = v0, v1, x0, slow, nzcv in/out, page*
.p2align 4
.globl _f80_run
_f80_run:
        stp     x29, x30, [sp, #-32]!
        stp     x28, x19, [sp, #16]
        mov     x19, x1
        mov     x16, x0
        ldp     q0, q1, [x19]
        ldr     x28, [x19, #56]
        ldr     x0, [x19, #48]
        msr     nzcv, x0
        mov     x17, #0
        blr     x16
        str     q0, [x19]
        stp     x0, x17, [x19, #32]
        mrs     x0, nzcv
        str     x0, [x19, #48]
        ldp     x28, x19, [sp, #16]
        ldp     x29, x30, [sp], #32
        ret
#endif
