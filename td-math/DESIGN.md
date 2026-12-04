# td-math

td-math provides scalar arithmetic over core. Its production code has
no dependencies, heap allocation or unsafe code.

The binary32 and binary64 square roots round to nearest, ties to even.
Both preserve signed zero and positive infinity. Negative nonzero inputs
and NaNs give a NaN with unspecified sign and payload. Results do not
depend on the availability of a platform math library.

Binary64 floor, ceil and round preserve the sign of a zero result. Round
takes a half-integer away from zero. The fractional part is the input
minus its truncation toward zero, including for integral and infinite inputs.
