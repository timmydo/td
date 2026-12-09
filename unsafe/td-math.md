# `td-math` — scalar square roots

One surface record of `UNSAFE.md`, which holds the rule and the
roster; read it first.

The library denies unsafe code. Two function-scoped allowances in
`td-math/src/sse2.rs` load a scalar into a register, take its square
root and extract its low lane. The module is compiled only under
`all(target_arch = "x86_64", target_feature = "sse2")`. This guarantees
both SSE and SSE2 for the binary32 and binary64 intrinsics. Every input
bit pattern is valid. The functions take and return values and have no
pointer, memory operand, assembly, foreign call or runtime dispatch.
Other targets compile the safe integer-based implementation.

The crate denies unsafe code in its manifest. The portable modules also
forbid it. The confinement test pins the source roster, build predicate
and two intrinsic wrappers. The root tests compare portable and selected
results against the host square root across all exponent classes.
