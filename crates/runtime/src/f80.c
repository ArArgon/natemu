// 80-bit x87: what generated code's inline sequences (tools/fexc/shim/f80.S) leave to the resident, and the D9 helper
// instructions, on SoftFloat's extFloat80 and the 128-bit cephes functions of the FEX tree. Flags are the exception word's (FPSR order).
#include "platform.h"
#include "softfloat.h"
typedef unsigned __int128 u128;
typedef uint64_t u64;
typedef struct { u64 m, s; } reg;   // significand; sign and exponent in bits 15:0
enum { IE = 1, ZE = 2, OE = 4, UE = 8, PE = 16, SF = 64, DE = 128 };
float128_t cephes_f128_atan2l(float128_t, float128_t), cephes_f128_cosl(float128_t), cephes_f128_exp2l(float128_t),
  cephes_f128_log2l(float128_t), cephes_f128_sinl(float128_t), cephes_f128_tanl(float128_t);

static extFloat80_t X(reg r) { extFloat80_t x; x.signif = r.m; x.signExp = r.s; return x; }
static reg R(extFloat80_t x) { return (reg){x.signif, x.signExp}; }
static const reg INDEF = {0xc000000000000000ull, 0xffff};
static struct softfloat_state state(unsigned fcw) {
  static const uint8_t rc[4] = {softfloat_round_near_even, softfloat_round_min, softfloat_round_max, softfloat_round_minMag};
  static const uint8_t pc[4] = {32, 80, 64, 80};
  struct softfloat_state s = {0};
  s.detectTininess = softfloat_tininess_afterRounding; s.roundingMode = rc[fcw >> 10 & 3]; s.roundingPrecision = pc[fcw >> 8 & 3];
  return s;
}
static unsigned flags(const struct softfloat_state* s) {
  unsigned f = s->exceptionFlags;
  return (f & softfloat_flag_invalid ? IE : 0) | (f & softfloat_flag_infinite ? ZE : 0) | (f & softfloat_flag_overflow ? OE : 0) |
         (f & softfloat_flag_underflow ? UE : 0) | (f & softfloat_flag_inexact ? PE : 0);
}
// A pseudo-denormal (exponent 0 with the integer bit set) as the normal number it equals: SoftFloat's compares take the bits.
static reg canonical(reg r) { if (!(r.s & 0x7fff) && r.m >> 63) r.s |= 1; return r; }
static int expo(reg r) { return r.s & 0x7fff; }
static int unsupported(reg r) { return expo(r) && !(r.m >> 63); }
static int isnan80(reg r) { return expo(r) == 0x7fff && r.m << 1; }
static int issnan(reg r) { return isnan80(r) && !(r.m >> 62 & 1); }
static int isinf80(reg r) { return expo(r) == 0x7fff && !(r.m << 1); }
static int iszero(reg r) { return !expo(r) && !r.m; }
static int denormal(reg r) { return !expo(r) && r.m; }

static int masked(unsigned fcw, unsigned fcw_bit) { return fcw & fcw_bit; }
enum { OM = 8, UM = 16, ADJUST = 24576 };       // FCW's masks; the exponent's bias adjustment (SDM Vol.1 8.5.4, 8.5.5)
// Shifts the finite, nonzero `r` to a set integer bit; its biased exponent, which may be below 1. The exponent field is cleared.
static int normalize(reg* r) {
  const int z = __builtin_clzll(r->m), e = expo(*r) ? expo(*r) : 1 - z;
  r->m <<= z;
  r->s &= 0x8000;
  return e;
}
// The operation 1..4 again with its result's exponent `by` higher: the result of an unmasked overflow or underflow.
static reg adjusted(unsigned function, reg a, reg b, unsigned fcw, int by, unsigned* f) {
  struct softfloat_state s = state(fcw);
  int ea = a.m ? normalize(&a) : 0, eb = b.m ? normalize(&b) : 0;
  if (function == 1) { eb += ea - 16383 + by; ea = 16383; }
  else if (function == 4) { ea += 16383 - eb + by; eb = 16383; }
  else {
    // (an operand far below the other only makes the sum inexact)
    const int top = (ea > eb ? ea : eb) + by - 200;
    ea += by; eb += by;
    if (ea < top) ea = top;
    if (eb < top) eb = top;
  }
  if (a.m) a.s |= ea;
  if (b.m) b.s |= eb;
  const reg r = R(function == 1 ? extF80_mul(&s, X(a), X(b)) : function == 2 ? extF80_add(&s, X(a), X(b)) :
                  function == 3 ? extF80_sub(&s, X(a), X(b)) : extF80_div(&s, X(a), X(b)));
  *f = flags(&s);
  return r;
}

// An operation of f80.S (its function number) in full generality; returns its flags. The result in out->m for an integer or
// compare, in out->m's low bits for a stored double or float.
unsigned natemu_f80_op(unsigned function, unsigned fcw, const reg* pa, const reg* pb, reg* out) {
  reg a = *pa, b = *pb;
  struct softfloat_state s = state(fcw);
  // A load for an operation whose other operand is b (0x20; 0x80: its divisor): no DE beside a NaN, an unsupported value (IE)
  // or a zero divisor (ZE), and a signalling NaN stays one: the operation chooses between the NaNs and sets IE.
  const int operand = function & 0x20;
  const int quiet = function & 0x20 && (isnan80(b) || unsupported(b) || (function & 0x80 && !b.m && !(b.s & 0x7fff)));
  function &= 0x1f;
  const int binary = function <= 4 || function == 10 || function == 11;
  unsigned extra = 0;
  if (function != 6 && function != 7) {
    if (unsupported(a) || (binary && unsupported(b))) {
      *out = INDEF;
      if (function == 8) out->m = 0xfff8000000000000ull;
      if (function == 9) out->m = 0xffc00000u;
      if (function == 10 || function == 11) out->m = 4;
      if (function >= 16) out->m = function < 18 ? 0x8000 : function < 20 ? 0x80000000u : 1ull << 63;
      return IE;
    }
    if ((function <= 5 || function >= 10) && function < 16 && !isnan80(a) && !(binary && isnan80(b)) && (denormal(a) || (binary && denormal(b)))) extra = DE;
  }
  if (function != 6 && function != 7) { a = canonical(a); b = canonical(b); }
  switch (function) {
  case 1: *out = R(extF80_mul(&s, X(a), X(b))); break;
  case 2: *out = R(extF80_add(&s, X(a), X(b))); break;
  case 3: *out = R(extF80_sub(&s, X(a), X(b))); break;
  case 4: *out = R(extF80_div(&s, X(a), X(b))); if (s.exceptionFlags & softfloat_flag_infinite) extra = 0; break;
  case 5: *out = R(extF80_sqrt(&s, X(a))); if (s.exceptionFlags & softfloat_flag_invalid) extra = 0; break;
  case 6: {
    float64_t d = {a.m};
    if (operand && (a.m >> 51 & 0xfff) == 0xffe && a.m << 13) { *out = (reg){1ull << 63 | a.m << 11, a.m >> 63 << 15 | 0x7fff}; break; }
    *out = R(f64_to_extF80(&s, d)); if (!(a.m >> 52 & 0x7ff) && a.m << 12 && !quiet) extra = DE; break; }
  case 7: {
    float32_t d = {(uint32_t)a.m};
    if (operand && (d.v >> 22 & 0x1ff) == 0x1fe && d.v << 10) { *out = (reg){1ull << 63 | (u64)d.v << 40, d.v >> 31 << 15 | 0x7fff}; break; }
    *out = R(f32_to_extF80(&s, d)); if (!(d.v >> 23 & 0xff) && d.v << 9 && !quiet) extra = DE; break; }
  // (An unmasked underflow is reported for an exact tiny result too: SDM Vol.1 4.9.1.5.)
  case 8: out->m = extF80_to_f64(&s, X(a)).v; out->s = 0; if (!(fcw >> 4 & 1) && !(out->m >> 52 & 0x7ff) && out->m << 12) extra = UE; break;
  case 9: out->m = extF80_to_f32(&s, X(a)).v; out->s = 0; if (!(fcw >> 4 & 1) && !((uint32_t)out->m >> 23 & 0xff) && (uint32_t)out->m << 9) extra = UE; break;
  case 10: case 11: {
    if (isnan80(a) || isnan80(b)) { out->m = 4; return function == 10 || issnan(a) || issnan(b) ? IE : 0; }
    out->m = extF80_eq(&s, X(a), X(b)) | extF80_lt(&s, X(a), X(b)) << 1;
    break;
  }
  case 12: *out = R(extF80_roundToInt(&s, X(a), s.roundingMode, true)); break;
  case 16: case 17: case 18: case 19: case 20: case 21: {
    const uint8_t m = function & 1 ? softfloat_round_minMag : s.roundingMode;
    const int size = function - 16 >> 1;
    const int64_t v = extF80_to_i64(&s, X(a), m, true);
    const int64_t lim = size == 0 ? 1 << 15 : 1ll << 31;
    if (s.exceptionFlags & softfloat_flag_invalid || (size < 2 && (v < -lim || v >= lim))) {
      out->m = size == 0 ? 0x8000 : size == 1 ? 0x80000000u : 1ull << 63;
      return IE;
    }
    out->m = v;
    break;
  }
  }
  unsigned f = flags(&s);
  if (function <= 4) {
    // (An unmasked underflow is one for an exact tiny result too: SDM Vol.1 4.9.1.5.)
    const unsigned e = f & OE && !masked(fcw, OM) ? OE : (f & UE || denormal(*out)) && !masked(fcw, UM) ? UE : 0;
    if (e) { *out = adjusted(function, a, b, fcw, e == OE ? -ADJUST : ADJUST, &f); f |= e; }
  }
  return f | extra;
}

typedef struct {
  reg st0, st1;         // in and out
  uint8_t valid0, valid1, free;                 // in: ST(0), ST(1) not empty; TOP - 1 empty
  uint8_t write0, write1, pop, push;            // out
  int8_t c[4];                                  // out: C0..C3, -1 unchanged
  reg pushed;
  uint32_t flags;
} effect;

static struct softfloat_state near80(void) { return state(0x37f); }
static float128_t Q(reg r) { struct softfloat_state s = near80(); return extF80_to_f128(&s, X(canonical(r))); }
static float128_t qi(int64_t i) { reg r = {0, 0}; if (i) { u64 m = i < 0 ? -(u64)i : i; int z = __builtin_clzll(m); r.m = m << z; r.s = (i < 0 ? 0x8000 : 0) | (16383 + 63 - z); } return Q(r); }
static float128_t mul(float128_t a, float128_t b) { struct softfloat_state s = near80(); return f128_mul(&s, a, b); }
static float128_t add(float128_t a, float128_t b) { struct softfloat_state s = near80(); return f128_add(&s, a, b); }
static float128_t divq(float128_t a, float128_t b) { struct softfloat_state s = near80(); return f128_div(&s, a, b); }
static const float128_t LN2 = {{0xf35793c7673007e6ull, 0x3ffe62e42fefa39eull}}, LOG2E = {{0xe1777d0ffda0d23aull, 0x3fff71547652b82full}},
  PI = {{0x8469898cc51701b8ull, 0x4000921fb54442d1ull}};
// The sine, cosine and tangent of v, |v| < 2^63, v not 0. cephes' own reduction loses digits from 2^50 on and gives 0 above
// 2^56, so v is reduced here: v = n * pi/2 + r, pi/2 in parts whose products with n are exact (50 bits each) and a last one.
static float128_t neg(float128_t a) { a.v[1] ^= 1ull << 63; return a; }
static int below(float128_t a, int e) { return (a.v[1] >> 48 & 0x7fff) < 16383 + e; }
static int small(float128_t a) { return below(a, -40); }
static float128_t sin_small(float128_t r) { return small(r) ? add(r, divq(mul(r, mul(r, r)), qi(-6))) : cephes_f128_sinl(r); }
// (below 2^-40 a value just under 1, which rounds as the cosine does: cephes goes wrong once r * r underflows)
static float128_t cos_small(float128_t r) { return small(r) ? (float128_t){{~0ull, 0x3ffeffffffffffffull}} : cephes_f128_cosl(r); }
static void trig(float128_t v, float128_t* sine, float128_t* cosine, float128_t* tangent) {
  static const float128_t TWO_OVER_PI = {{0x2a53f84eafa3ea69ull, 0x3ffe45f306dc9c88ull}},
    HALF_PI[4] = {{{0x8000000000000000ull, 0x3fff921fb54442d1ull}}, {{0x0000000000000000ull, 0x3fc91a62633145c0ull}},
                  {{0x0000000000000000ull, 0x3f97b839a2520498ull}}, {{0x05df531d89cd9128ull, 0x3f69044533e63a01ull}}};
  struct softfloat_state s = near80();
  const int64_t n = f128_to_i64(&s, mul(v, TWO_OVER_PI), softfloat_round_near_even, false);
  float128_t r = v;
  if (n) for (int i = 0; i < 4; ++i) r = add(r, neg(mul(qi(n), HALF_PI[i])));
  if (tangent) {
    // (cephes' tangent is its argument alone below 2^-33: up to 0.03 units of the result off)
    const float128_t t = below(r, -30) ? add(r, divq(mul(r, mul(r, r)), qi(3))) : cephes_f128_tanl(r);
    *tangent = n & 1 ? neg(divq(qi(1), t)) : t;
    return;
  }
  const float128_t a = sin_small(r), b = cos_small(r);
  *sine = n & 1 ? b : a;
  *cosine = n & 1 ? a : b;
  if (n & 2) *sine = neg(*sine);
  if ((n + 1) & 2) *cosine = neg(*cosine);
}
// A value with an exponent of any size: v * 2^e, v in [1, 2) or 0.
typedef struct { float128_t v; int e; } wide;
static wide W(float128_t v) {
  wide w = {v, 0};
  if (!(v.v[1] << 1 | v.v[0])) return w;
  if (!(v.v[1] >> 48 & 0x7fff)) { w.v = mul(v, (float128_t){{0, (u64)(16383 + 200) << 48}}); w.e = -200; }
  w.e += (int)(w.v.v[1] >> 48 & 0x7fff) - 16383;
  w.v.v[1] = (w.v.v[1] & ~(0x7fffull << 48)) | 16383ull << 48;
  return w;
}
static wide mulw(wide a, wide b) { wide w = W(mul(a.v, b.v)); w.e += a.e + b.e; return w; }
static wide divw(wide a, wide b) { wide w = W(divq(a.v, b.v)); w.e += a.e - b.e; return w; }
// w, with an exponent in the format's range, rounded to 80 bits by FCW.RC; inexact unless `exact`.
static reg round80(wide w, unsigned fcw, unsigned* f, int exact) {
  struct softfloat_state s = state(fcw | 0x300);
  w.v.v[1] += (u64)w.e << 48;
  const reg r = R(f128_to_extF80(&s, w.v));
  *f = flags(&s) | (exact ? 0 : PE);
  return r;
}
// The working value w rounded to 80 bits by FCW.RC, with its flags; an unmasked overflow or underflow adjusts the exponent.
static reg pack(wide w, unsigned fcw, unsigned* f, int exact) {
  const u64 sign = w.v.v[1] >> 63 << 15;
  unsigned g = 0;
  reg r;
  if (!(w.v.v[1] << 1 | w.v.v[0])) return (reg){0, sign};
  if (w.e >= -16382) {
    if (w.e <= 16383) r = round80(w, fcw, &g, exact);
    if (w.e > 16383 || g & OE) {
      if (!masked(fcw, OM)) { w.e -= ADJUST; r = round80(w, fcw, &g, exact); g |= OE; }
      else {
        struct softfloat_state s = state(fcw | 0x300);
        r = R(extF80_mul(&s, X((reg){1ull << 63, sign | 0x7ffe}), X((reg){1ull << 63, 0x7ffe})));
        g = OE | PE;
      }
    }
    *f |= g;
    return r;
  }
  if (!masked(fcw, UM)) {
    wide up = w;
    up.e += ADJUST;
    r = round80(up, fcw, &g, exact);
    if (expo(r) - ADJUST < 1) { *f |= g | UE; return r; }       // (else it rounds up to a normal number)
  }
  // Below the normal numbers: the significand shifted to the denormals' place, what falls off kept in its last bit.
  u128 m = (u128)(w.v.v[1] & 0xffffffffffffull | 1ull << 48) << 64 | w.v.v[0];
  const int n = -16382 - w.e;
  m = n > 113 ? 1 : m >> n | !!(m << (128 - n));
  const wide low = {{{(u64)m, sign << 48 | (u64)(m >> 64)}}, 0};
  r = round80(low, fcw, &g, exact);
  *f |= g | (!exact && denormal(r) && !(r.m >> 63) ? UE : 0);
  return r;
}
static reg nan_of(reg a, reg b, unsigned* f) {
  struct softfloat_state s = near80();
  const reg r = R(extF80_add(&s, X(a), X(b)));
  *f |= flags(&s) & IE;
  return r;
}
static reg scale2(reg x, int64_t n, unsigned fcw, unsigned* f) {
  struct softfloat_state s = state(fcw | 0x300);
  if (n > 100000) n = 100000;
  if (n < -100000) n = -100000;
  const u64 sign = x.s & 0x8000;
  int64_t e = normalize(&x) + n;
  if (e >= 1 && e < 0x7fff) return (reg){x.m, sign | e};
  if (!masked(fcw, e < 1 ? UM : OM)) {
    // (beyond even the adjusted exponents: infinity or 0, SDM Vol.1 8.5.4, 8.5.5)
    const int64_t a = e < 1 ? e + ADJUST : e - ADJUST;
    *f |= e < 1 ? UE : OE;
    if (a >= 1 && a < 0x7fff) return (reg){x.m, sign | a};
    *f |= PE;
    return e < 1 ? (reg){0, sign} : (reg){1ull << 63, sign | 0x7fff};
  }
  // every step but the last exact: one rounding multiplication
  reg k;
  if (e >= 0x7fff) { x.s = sign | 0x7ffe; k = (reg){1ull << 63, 16383 + 100}; }
  else { if (e < -200) e = -200; x.s = sign | 1; k = (reg){1ull << 63, 16383 + e - 1}; }
  const reg r = R(extF80_mul(&s, X(x), X(k)));
  *f |= flags(&s);
  return r;
}
static void remainder(effect* e, int nearest, unsigned fcw, unsigned* f) {
  reg x = e->st0, y = e->st1;
  const u64 sign = x.s & 0x8000;
  const int ex = normalize(&x), ey = normalize(&y);
  int d = ex - ey, flip = 0;
  u64 q = 0, r = x.m;
  int er = ex;
  if (d < 0) {
    if (nearest && d == -1 && x.m > y.m) { r = (u64)(((u128)y.m << 1) - x.m); q = 1; flip = 1; }   // y - x at x's exponent (below 2^64)
  } else {
    int steps = d;
    if (d >= 64) { steps = 32 + d % 32; e->c[2] = 1; }
    u128 w = r;
    for (int i = 0;; ++i) {
      q <<= 1;
      if (w >= y.m) { w -= y.m; q |= 1; }
      if (i == steps) break;
      w <<= 1;
    }
    r = (u64)w;
    er = ex - steps;
    if (e->c[2] == 1) q = 0;
    else if (nearest && ((u128)r << 1 > y.m || ((u128)r << 1 == y.m && q & 1))) { r = y.m - r; ++q; flip = 1; }
  }
  if (e->c[2] != 1) { e->c[0] = q >> 2 & 1; e->c[3] = q >> 1 & 1; e->c[1] = q & 1; }
  reg out = {0, sign ^ (flip ? 0x8000 : 0)};
  if (r) {
    const int z = __builtin_clzll(r);
    int k = er - z;
    out.m = r << z;
    if (k < 1 && !masked(fcw, UM)) { *f |= UE; k += ADJUST; }
    else if (k < 1) { out.m >>= 1 - k; k = 0; }   // exact: the operands' last places are no finer
    out.s |= k;
  }
  e->st0 = out;
}

// D9 `function` whole; 0 when it is no helper. The rules: crates/abi/src/x87.rs.
unsigned natemu_f80_helper(unsigned fn, unsigned fcw, effect* e) {
  const reg x = e->st0, y = e->st1, one = {1ull << 63, 16383};
  unsigned f = 0;
  e->write0 = e->write1 = e->pop = e->push = 0;
  for (int i = 0; i < 4; ++i) e->c[i] = -1;
  e->c[1] = 0;
  switch (fn) {
  case 0xfe: case 0xff: case 0xf2: case 0xfb: case 0xf4: {
    const int push = fn == 0xf2 || fn == 0xfb || fn == 0xf4;
    if (fn != 0xf4) e->c[2] = 0;
    if (!e->valid0 || (push && !e->free)) {
      f = IE | SF; e->c[1] = e->valid0; e->write0 = 1; e->st0 = INDEF; e->push = push; e->pushed = INDEF;
      break;
    }
    if (unsupported(x) || (fn != 0xf4 && isinf80(x))) { f = IE; e->write0 = 1; e->st0 = INDEF; e->push = push; e->pushed = INDEF; break; }
    if (isnan80(x)) { e->write0 = 1; e->st0 = e->pushed = nan_of(x, x, &f); e->push = push; break; }
    if (denormal(x)) f |= DE;
    if (fn == 0xf4) {
      e->write0 = e->push = 1;
      e->pushed = x;
      if (iszero(x)) { f |= ZE; e->st0 = (reg){1ull << 63, 0xffff}; }
      else if (isinf80(x)) e->st0 = (reg){1ull << 63, 0x7fff};
      else {
        const int z = expo(x) ? 0 : __builtin_clzll(x.m);
        const int64_t E = (expo(x) ? expo(x) : 1 - z) - 16383;
        e->st0 = R(i32_to_extF80(E));
        e->pushed = (reg){x.m << z, (x.s & 0x8000) | 16383};
      }
      break;
    }
    if (expo(x) >= 16383 + 63) { e->c[2] = 1; break; }
    e->write0 = 1; e->push = push;
    const int zero = iszero(x);
    const float128_t v = Q(x);
    float128_t sine = v, cosine = v, tangent = v;
    if (!zero) trig(v, &sine, &cosine, fn == 0xf2 ? &tangent : 0);
    if (fn == 0xfe) e->st0 = pack(W(sine), fcw, &f, zero);
    else if (fn == 0xff) e->st0 = zero ? one : pack(W(cosine), fcw, &f, 0);
    else if (fn == 0xf2) { e->st0 = pack(W(tangent), fcw, &f, zero); e->pushed = one; }
    else { e->st0 = pack(W(sine), fcw, &f, zero); e->pushed = zero ? one : pack(W(cosine), fcw, &f, 0); }
    break;
  }
  case 0xf0:
    e->write0 = 1;
    if (!e->valid0) { f = IE | SF; e->st0 = INDEF; break; }
    if (unsupported(x)) { f = IE; e->st0 = INDEF; break; }
    if (isnan80(x)) { e->st0 = nan_of(x, x, &f); break; }
    if (iszero(x)) break;
    if (isinf80(x)) { if (x.s >> 15) e->st0 = (reg){1ull << 63, 0xbfff}; break; }
    if (denormal(x)) f |= DE;
    if (expo(x) == 16383 && x.m == 1ull << 63) { e->st0 = (reg){1ull << 63, x.s >> 15 ? 0xbffe : 0x3fff}; break; }
    if (expo(x) < 16383 - 40) {
      const float128_t t = mul(Q(x), LN2);
      const float128_t more = add(qi(1), add(divq(t, qi(2)), divq(mul(t, t), qi(6))));
      e->st0 = pack(mulw(mulw(W(Q(x)), W(LN2)), W(more)), fcw, &f, 0);
    } else e->st0 = pack(W(add(cephes_f128_exp2l(Q(x)), qi(-1))), fcw, &f, 0);
    break;
  case 0xf1: case 0xf9: case 0xf3: {
    e->pop = e->write1 = 1;
    if (!e->valid0 || !e->valid1) { f = IE | SF; e->st1 = INDEF; break; }
    if (unsupported(x) || unsupported(y)) { f = IE; e->st1 = INDEF; break; }
    if (isnan80(x) || isnan80(y)) { e->st1 = nan_of(y, x, &f); break; }
    if (denormal(x) || denormal(y)) f |= DE;
    const unsigned ys = y.s & 0x8000, xs = x.s & 0x8000;
    if (fn == 0xf3) {
      wide w;
      float128_t v = qi(0);
      int exact = 0;
      const float128_t quarter = divq(PI, qi(4));
      if (iszero(y) || (isinf80(x) && !isinf80(y))) { v = xs ? PI : qi(0); exact = !xs; }
      else if (isinf80(x)) v = mul(quarter, qi(xs ? 3 : 1));
      else if (isinf80(y) || iszero(x)) v = mul(quarter, qi(2));
      else {
        reg ay = y;
        ay.s &= 0x7fff;
        w = divw(W(Q(ay)), W(Q(x)));
        if (w.e < -40 && !xs) {
          if (w.e > -200) { const float128_t t = divq(Q(ay), Q(x)); w = mulw(w, W(add(qi(1), divq(mul(t, t), qi(-3))))); }
          goto angle;
        }
        v = cephes_f128_atan2l(Q(ay), Q(x));
      }
      w = W(v);
    angle:
      w.v.v[1] |= (u64)ys << 48;
      e->st1 = pack(w, fcw, &f, exact);
      break;
    }
    // the logarithm l; exact for a power of two
    wide l;
    int exact = 0, minus_infinity = 0;
    if (fn == 0xf1) {
      if (iszero(x)) minus_infinity = 1;
      else if (xs) { f = IE; e->st1 = INDEF; break; }
      else if (isinf80(x)) { if (iszero(y)) { f = IE; e->st1 = INDEF; } else e->st1 = (reg){1ull << 63, ys | 0x7fff}; break; }
      else if (!(x.m & x.m - 1)) { reg p = x; l = W(qi(normalize(&p) - 16383)); exact = 1; }
      else l = W(cephes_f128_log2l(Q(x)));
    } else {
      if (iszero(x)) { if (isinf80(y)) { f = IE; e->st1 = INDEF; } else e->st1 = (reg){0, xs ^ ys}; break; }
      if (xs && expo(x) == 16383 && x.m == 1ull << 63) minus_infinity = 1;
      else if (xs && expo(x) >= 16383) { f = IE; e->st1 = INDEF; break; }
      else if (isinf80(x)) { if (iszero(y)) { f = IE; e->st1 = INDEF; } else e->st1 = (reg){1ull << 63, ys | 0x7fff}; break; }
      else if (expo(x) < 16383 - 40) {
        const float128_t v = Q(x);
        l = mulw(mulw(W(v), W(LOG2E)), W(add(qi(1), add(divq(v, qi(-2)), divq(mul(v, v), qi(3))))));
      } else l = W(cephes_f128_log2l(add(Q(x), qi(1))));
    }
    if (minus_infinity) {
      if (iszero(y)) { f = IE; e->st1 = INDEF; break; }
      if (!isinf80(y)) f = ZE;                          // (and no DE beside it: SDM Vol.1 4.9.2)
      e->st1 = (reg){1ull << 63, (ys ^ 0x8000) | 0x7fff};
      break;
    }
    const int lzero = !((l.v.v[1] << 1) | l.v.v[0]);
    const unsigned ls = l.v.v[1] >> 63 << 15;
    if (isinf80(y)) { if (lzero) { f = IE; e->st1 = INDEF; } else e->st1 = (reg){1ull << 63, (ys ^ ls) | 0x7fff}; break; }
    if (iszero(y) || lzero) { e->st1 = (reg){0, ys ^ ls}; break; }
    e->st1 = pack(mulw(W(Q(y)), l), fcw, &f, exact);
    break;
  }
  case 0xfd: case 0xf8: case 0xf5: {
    e->write0 = 1;
    if (fn != 0xfd) for (int i = 0; i < 4; ++i) e->c[i] = 0;
    if (!e->valid0 || !e->valid1) { f = IE | SF; e->st0 = INDEF; break; }
    if (unsupported(x) || unsupported(y)) { f = IE; e->st0 = INDEF; break; }
    if (isnan80(x) || isnan80(y)) { e->st0 = nan_of(x, y, &f); break; }
    if (denormal(x) || denormal(y)) f |= DE;
    if (fn != 0xfd) {
      if (isinf80(x) || iszero(y)) { f = IE; e->st0 = INDEF; }
      else if (!isinf80(y) && !iszero(x)) remainder(e, fn == 0xf5, fcw, &f);
      break;
    }
    if (isinf80(y)) {
      const int down = y.s >> 15;
      if (down ? isinf80(x) : iszero(x)) { f = IE; e->st0 = INDEF; }
      else if (down) e->st0 = (reg){0, x.s & 0x8000};
      else e->st0 = (reg){1ull << 63, (x.s & 0x8000) | 0x7fff};
      break;
    }
    if (iszero(x) || isinf80(x)) break;
    const int k = expo(y) - 16383;
    int64_t n = k < 0 ? 0 : k > 20 ? 1 << 20 : (int64_t)(y.m >> (63 - k));
    e->st0 = scale2(x, y.s >> 15 ? -n : n, fcw, &f);
    break;
  }
  default: return 0;
  }
  e->flags = f;
  return 1;
}
