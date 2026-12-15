# td-math

td-math provides scalar arithmetic over core. It has no dependencies or heap allocation.
On x86_64 targets with SSE2, two function-scoped allowances call scalar
register intrinsics for square root (`unsafe/td-math.md`). Other targets use
the portable integer square root. Both assume the standard Rust floating-
point environment.

The binary32 and binary64 square roots round to nearest, ties to even.
Both preserve signed zero and positive infinity. Negative nonzero inputs
and NaNs give a NaN with unspecified sign and payload. Results do not
depend on the availability of a platform math library.

Binary64 hypot scales both magnitudes before taking their square root.
In the largest binade an exact squared comparison classifies overflow.
An infinity dominates a NaN, and a pair of zeros gives positive zero.

Binary64 floor, ceil and round preserve the sign of a zero result. Round
takes a half-integer away from zero. The fractional part is the input
minus its truncation toward zero, including for integral and infinite inputs.

Trigonometric functions take radians. Binary64 sin_cos and tan use
quarter-turn range reduction over the entire finite input range and
preserve the sign of zero for sine and tangent. Infinite angles give
NaNs. Acos accepts [-1, 1] and gives NaN outside its domain. Binary32
sin_cos and tan widen to binary64 and narrow the result. Regression
vectors compare against high-precision values across quadrant boundaries,
tangent poles, the range-reduction cutoff and both ends of the exponent
range. These approximations do not promise correctly rounded results.

Binary64 trunc rounds toward zero and keeps the sign of a zero; NaN and
the infinities pass through.

Binary64 exp, ln, log10 and pow follow the special values of IEEE 754
and C99 Annex F: ln and log10 give NaN below zero and negative infinity
at zero; pow gives one for a zero power or a base of one even beside a
NaN, NaN for a negative base and a non-integral power, keeps a negative
base's sign for an odd integral power, and gives the zero or infinity
the signs make for zero and infinite operands. The logarithm is carried
as two binary64 parts (x = 2^k m, ln m as 2 atanh((m-1)/(m+1)), with
the division error's whole share and the cubic and quintic terms kept
to two parts and folded in exactly), as is the product of a power with
it, and exp reduces by ln 2 split so the multiple's product is exact. A
result the format holds exactly, such as an integral power of ten or
two through the subnormals, comes out exactly; a subnormal result is
rounded twice. Over random and edge inputs, and at bases by sqrt(2) and
sqrt(1/2) raised near overflow and into the subnormals, exp, ln, pow
and atan2 are within one ulp of glibc (whose exp, log and pow are
within about half an ulp), an infinity or a zero's sign admitting no
distance, and log10 within two (glibc's own log10 bound); ln and log10
match correctly rounded values from a 256-bit fixed-point evaluation
at twenty points.

Binary64 atan reduces its input about 1/2, 1, 3/2 or infinity to at
most 7/16 in magnitude as fdlibm does, its four arctangents in two
parts, and sums the series there; beside a negative x, atan2 takes
both parts of the angle from both of pi, and for a quotient y/x in
[2^-60, 2^60] it carries the quotient's rounding error, found exactly
with both operands scaled by one power of two. Atan2 follows C99 Annex
F: a zero y keeps its sign and is pi in magnitude beside a negative x
or negative zero, an infinite pair gives an odd multiple of pi/4, and a
quotient that overflows or underflows gives pi/2, zero or pi.

Binary64 asin, cbrt, expm1, log1p, log2 and the six direct and inverse
hyperbolic functions use the same arithmetic and no platform library.
They preserve signed zero for odd functions, expm1 and log1p. Log2
returns the exact exponent of powers of two, including subnormals.
Asin and atanh return NaN outside [-1, 1], atanh gives signed infinity
at the endpoints, acosh returns NaN below one and log1p gives negative
infinity at -1 and NaN below it. The finite approximations carry no
correct-rounding guarantee.
