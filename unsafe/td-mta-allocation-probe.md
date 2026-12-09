# td-mta — test-only Rust allocation observation

One surface record of `UNSAFE.md`, which holds the rule and the
roster; read it first.

The human-approved test instrumentation exception is confined to
`td-mta/tests/support/allocation_shim.rs`, included only by the separate
`tests/rust_alloc_probe.rs` integration executable. Cargo marks this target
`harness = false`: one main runs each observation sequentially without libtest
workers. The root is `cfg(test)` and denies unsafe code. The production
library forbids the keyword; the binary has only the boundary
`unsafe/td-mta.md` records.
No runtime feature enables a probe.

One impl-scoped allowance covers `unsafe impl GlobalAlloc` and exactly four
methods (`alloc`, `alloc_zeroed`, `dealloc`, `realloc`). Each has exactly one
block forwarding to the matching `std::alloc::System` method. Nine occurrences
of the keyword and one scoped allowance are the complete inventory. There
are no pointer dereferences, FFI declarations, allocator substitutions,
changed layouts or manually owned allocations. The caller's GlobalAlloc
contract supplies nonzero valid layouts, live pointers with matching layouts,
and valid nonzero replacement sizes. Forward those values unchanged; return
System's pointer including null unchanged. A failed realloc retains the old
allocation and counter charge. Successful realloc charges only the change in
requested bytes; it cannot observe System's transient copy/allocator overhead.

Bookkeeping uses fixed atomics, checked arithmetic and a sticky invalid bit;
it never allocates, formats, locks, unwinds, or changes allocator success.
There is no counter reset or sampling enable switch. Underflow or overflow
invalidates evidence. Requested live bytes and the lifetime high-water mark
are observations at the wrapper's atomic accounting points, not native heap
usage. Concurrent calls remain memory-safe, but individual snapshot fields
are not coherent during activity; qualification reads at quiescent boundaries.
No simultaneous-worker or thread-specific attribution is claimed here.

The safe model fixture covers success/failure, grow/shrink, underflow and
counter overflow. Safe Vec/Box operations exercise real forwarding, zeroed
memory, over-alignment, failed growth preserving data, and released charges.
These observations are not memory-safety assumptions: optimizing Rust may
eliminate allocation calls. The pinned artifact must produce positive control
observations before the probe accepts zero-call hot-path evidence.

`tests/allocation_confinement.rs` pins the complete shim and accounting source,
checks the exact keyword/allowance inventory, the test root/manifest, and
refuses additional owned code surfaces or production imports. The portable
builder admits one additional qualification artifact, validates its static
ELF, and uses its declared binutils nm to require the counter symbol only in
that executable and refuse probe symbols in all other retained executables.
No linker flags or production allocator change. The admitted closure
compiles no C, so every allocation td-mta's own code and its crates make
goes through the global allocator this probe wraps; libc's internal allocations,
which do not, stay outside the count, and Rust counts must not certify the
complete service ledger.
