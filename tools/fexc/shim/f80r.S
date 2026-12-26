.text
// 80-bit x87 in 32-bit code, register form: a value is (significand, sign and exponent) in two general registers. a = (I0, I1), b = (I2, I3),
// result (T0, T1); x0-x3 and T2, T3 are scratch. The inputs are not written. Round to nearest, 64-bit precision; exponents
// 0x2000..0x5fff (every double's), others in the resident.
#ifndef T0
#define T0 9
#define T1 10
#define T2 11
#define T3 12
#define I0 20
#define I1 21
#define I2 22
#define I3 23
#endif
#define CAT_(a,b) a##b
#define CAT(a,b) CAT_(a,b)
#define xR CAT(x,T0)
#define xE CAT(x,T1)
#define wE CAT(w,T1)
#define xS CAT(x,T2)
#define wS CAT(w,T2)
#define xF CAT(x,T3)
#define wF CAT(w,T3)
#define xA CAT(x,I0)
#define wAe CAT(w,I1)
#define xAe CAT(x,I1)
#define xB CAT(x,I2)
#define wBe CAT(w,I3)
#define xBe CAT(x,I3)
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
.macro CONTROL slow
        ldrh    w0, [x28, #FCW]
        ubfx    w0, w0, #8, #4
        eor     w0, w0, #3
        cbnz    w0, \slow
.endm
.macro ORDINARY other
        add     w0, wAe, #2, lsl #12
        add     w1, wBe, #2, lsl #12
        and     w0, w0, w1
        and     x1, xA, xB
        tbz     w0, #14, \other
        tbz     x1, #63, \other
.endm
.macro SLOW code
#ifdef TEST
        mov     x17, #1
#else
        fmov    d0, xA
        mov     v0.d[1], xAe
        fmov    d1, xB
        mov     v1.d[1], xBe
        movz    w0, #\code
        svc     #7
        fmov    xR, d0
        umov    wE, v0.h[4]
#endif
.endm
// \r rounded to nearest, ties to even, by the 64 bits \lo below it, with no branch: whether a result is exact or a tie depends on
// the data, so a branch on it is often predicted wrong. \t is scratch.
.macro ROUND r, lo, t
        sub     \t, \lo, #1
        add     \r, \r, \lo, lsr #63    // up from the half on,
        bic     \t, \lo, \t              // (bit 63: \lo is the half)
        bic     \r, \r, \t, lsr #63     // and of a tie to even
.endm
BEGIN f80r_mul
        CONTROL 9f
        ORDINARY 20f
        and     w1, wAe, #0x7fff
        and     w3, wBe, #0x7fff
        eor     wS, wAe, wBe
        umulh   xR, xA, xB
        add     w1, w1, w3
        mul     x2, xA, xB
        sub     w1, w1, #4, lsl #12
        lsr     x0, xR, #63
        add     w1, w1, w0
        add     w1, w1, #1              // the exponent
        eor     w0, w0, #1
        and     x3, x0, x2, lsr #63
        lsl     xR, xR, x0
        lsl     x2, x2, x0
        orr     xR, xR, x3
        add     w3, w1, #8
        tbnz    w3, #15, 9f             // near the overflow threshold
        ROUND   xR, x2, x3
        ldrb    w3, [x28, #EXC]
        tbz     w3, #4, 6f              // the inexact flag is sticky: seldom clear
3:      cbz     xR, 7f                  // a carry out
2:      bfxil   wS, w1, #0, #15
        mov     wE, wS
        b       8f
6:      cbz     x2, 2f                  // exact
        orr     w3, w3, #0x10
        strb    w3, [x28, #EXC]
        cbz     xR, 7f
2:      bfxil   wS, w1, #0, #15
        mov     wE, wS
        b       8f
7:      mov     xR, #0x8000000000000000
        add     w1, w1, #1
        bfxil   wS, w1, #0, #15
        mov     wE, wS
        b       8f
20:     // a zero times an ordinary number or a zero
        and     w1, wAe, #0x7fff
        orr     x1, x1, xA
        and     w2, wBe, #0x7fff
        orr     x2, x2, xB
        eor     wS, wAe, wBe
        and     wS, wS, #0x8000
        cbz     x1, 21f
        cbnz    x2, 9f
        add     w0, wAe, #2, lsl #12
        tbz     w0, #14, 9f
        tbz     xA, #63, 9f
        b       22f
21:     cbz     x2, 22f
        add     w0, wBe, #2, lsl #12
        tbz     w0, #14, 9f
        tbz     xB, #63, 9f
22:     mov     xR, #0
        mov     wE, wS
        b       8f
9:      SLOW    1
8:
FINISH f80r_mul

.macro ADDSUB code
        CONTROL 9f
        ORDINARY 20f
.if \code == 3
        eor     w2, wBe, #0x8000
.else
        mov     w2, wBe
.endif
        and     w0, wAe, #0x7fff
        and     w1, wBe, #0x7fff
        mrs     xF, nzcv
        sub     w3, w0, w1
        eor     wS, wAe, w2
        cmp     xA, xB
        sbcs    wzr, w0, w1             // C: |a| >= |b|
        csel    xR, xA, xB, hs          // the larger
        csel    xE, xB, xA, hs          // the smaller
        csel    w1, wAe, w2, hs         // the larger's sign and exponent
        cneg    w3, w3, lo              // the distance
        lsr     w0, w3, #6
        cbnz    w0, 30f
        mvn     w0, w3
        lsr     x2, xE, #1
        sbfx    xS, xS, #15, #1         // all ones: a difference
        lsr     x2, x2, x3              // the smaller, one place down and shifted: (x2, x0)
        lsl     x0, xE, x0
        eor     x2, x2, xS
        eor     x0, x0, xS
        cmp     xS, #1                  // C: a difference
        lsl     x3, xR, #63             // the larger one place down: (xR >> 1, x3)
        lsr     xR, xR, #1
        adcs    x3, x3, x0
        adc     xR, xR, x2
        msr     nzcv, xF
        cbnz    xR, 41f
        cbz     x3, 42f                 // 64 places cancelled
        mov     xR, x3
        mov     x3, #0
        sub     w1, w1, #64
41:
        clz     x0, xR
        lsl     xR, xR, x0
        mvn     wE, w0
        lsr     x2, x3, #1
        lsr     x2, x2, xE              // (63 - the shift: mod 64)
        lsl     x3, x3, x0
        orr     xR, xR, x2
        sub     w0, w0, #1
        and     wE, w1, #0x7fff
        sub     w0, wE, w0              // the exponent
        and     w1, w1, #0x8000
        ROUND   xR, x3, x2
        ldrb    w2, [x28, #EXC]
        tbz     w2, #4, 6f              // the inexact flag is sticky: seldom clear
3:      cbz     xR, 7f                  // a carry out
2:      orr     wE, w0, w1
        b       8f
6:      cbz     x3, 2f                  // exact
        orr     w2, w2, #0x10
        strb    w2, [x28, #EXC]
        cbz     xR, 7f
2:      orr     wE, w0, w1
        b       8f
7:      mov     xR, #0x8000000000000000
        add     w0, w0, #1
        orr     wE, w0, w1
        b       8f
30:     msr     nzcv, xF                // 64 or more apart: the larger, inexact
        sub     w0, w3, #66
        tbnz    w0, #31, 9f             // (64 and 65: rare)
        lsl     x0, xR, #1
        cbz     x0, 9f                  // (a power of two less a little)
        mov     wE, w1
        ldrb    w3, [x28, #EXC]
        orr     w3, w3, #0x10
        strb    w3, [x28, #EXC]
        b       8f
42:     mov     wE, #0                  // x - x: +0
        b       8f
20:     and     w0, wAe, #0x7fff
        orr     x0, x0, xA
        and     w1, wBe, #0x7fff
        orr     x1, x1, xB
        cbz     x0, 21f
        cbnz    x1, 9f
        add     w0, wAe, #2, lsl #12    // a + 0
        tbz     w0, #14, 9f
        tbz     xA, #63, 9f
        mov     xR, xA
        mov     wE, wAe
        b       8f
21:
.if \code == 3
        eor     w2, wBe, #0x8000
.else
        mov     w2, wBe
.endif
        cbz     x1, 23f
        add     w0, wBe, #2, lsl #12    // 0 + b
        tbz     w0, #14, 9f
        tbz     xB, #63, 9f
        mov     xR, xB
        mov     wE, w2
        b       8f
23:     and     wE, wAe, w2             // both zero: negative only when both are
        mov     xR, #0
        b       8f
9:      SLOW    \code
8:
.endm
BEGIN f80r_add
        ADDSUB  2
FINISH f80r_add
BEGIN f80r_sub
        ADDSUB  3
FINISH f80r_sub
