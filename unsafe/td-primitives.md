# `td-primitives` — instructions a runtime check found

One surface record of `UNSAFE.md`, which holds the rule and the
roster; read it first.

This surface is no syscall. The crate reaches the kernel only through std,
to read `/dev/random`. It denies unsafe code, with seven function-scoped
allowances in `src/accel.rs`. Each holds one call to a `#[target_feature]`
function from code compiled without that feature, which is sound only on a CPU
that has it:

| Proof | Calls | Features asked and enabled |
|---|---|---|
| `AesClmul` | `aes_ni::new_key`, `encrypt_block`, `ctr`, `ghash` | `aes`, `pclmulqdq`, `ssse3`, `sse4.1` |
| `Avx2` | `chacha_avx2::crypt` | `avx2` |
| `ShaNi` | `sha_ni::compress1`, `compress256` | `sha`, `ssse3`, `sse4.1` |

Each method takes a proof value. A proof's field is private, and its only
constructor, `detect`, asks std's `is_x86_feature_detected!` for exactly the
features its module enables, so holding one means the question was asked in
this process. std's check includes the kernel's support for the AVX state.
The three modules hold no `unsafe`: since target-feature 1.1, functions with
matching features call each other safely, as they do the intrinsics that
touch no pointer, and these are the only intrinsics they use. Values
enter registers from integers through `set` and `insert`, and leave
through `extract` and `cvtsi128`, so there is no load, store, gather,
raw pointer, `transmute`, `asm!`, FFI or mapping, and every memory
access is an ordinary bounds-checked Rust one. A CPUID that lies, as a
hypervisor could, faults the process on an illegal instruction.

All of this is compiled only for x86-64; elsewhere the crate is safe
Rust. Without the features, its software paths run. A wrong answer from
a backend is not a memory matter and `td-primitives/DESIGN.md` owns it,
with what is claimed about side channels and the registers and stack
these calls leave uncleared.

`td-primitives/tests/confinement.rs` holds the whole of `accel.rs` and `lib.rs`,
comments aside, against expected text, so each `detect`, each call and
its proof, the absence of any other constructor, and the modules'
privacy are pinned at once. It also pins that `accel.rs` alone holds
`unsafe` and the three modules alone hold `target_feature`; that each
called function is defined in its module under exactly the features its
`detect` asks, with no `cfg` there; the banned forms above; the absence
of macro definitions, `include!` and module paths anywhere in `src/`, of
a leading `#!` on any file, and of another crate root in the manifest. A
unit test compares each `detect` with `/proc/cpuinfo`. This stops
mistakes and makes a way round it visible in review; it is not proof
against a hostile author, who could edit the test. Any additional
instruction family, call or allowance amends this section and
`td-primitives/DESIGN.md` in the same landing.
