# td-math

td-math provides scalar arithmetic over core. It has no dependencies or heap allocation.
On x86_64 targets with SSE2, two function-scoped allowances call scalar
register intrinsics for square root (UNSAFE.md §31). Other targets use
the portable integer square root. Both assume the standard Rust floating-
point environment.

The binary32 and binary64 square roots round to nearest, ties to even.
Both preserve signed zero and positive infinity. Negative nonzero inputs
and NaNs give a NaN with unspecified sign and payload. Results do not
depend on the availability of a platform math library.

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
