# `td-alloc` — fallible heap ownership

One surface record of `UNSAFE.md`, which holds the rule and the
roster; read it first.

The `no_std` library root `src/owned.rs` denies unsafe code. `src/raw.rs` has
nine narrowly scoped allowances: seven functions (`vector`, `grow_vector`,
`grow_string`, `Shared::new`, `Shared::inner`, `Shared::drop`,
`SmallText::as_str`) and the Send/Sync implementations for
`Shared<T: Send + Sync>`. No other module has an allowance. The source-mounted
`src/lib.rs` retains forbid and never imports this boundary, so the engine
and direct-rustc helper consumers retain their safe-only contract.

`vector` validates Layout::array, skips zero-sized layouts, admits the owning
budget's allocation attempt, calls the global `alloc::alloc::alloc`, refuses
null and transfers the exact pointer/layout once to Vec::from_raw_parts
with zero initialized elements. Layout comes from `core::alloc`. The raw
module also uses the matching `alloc::alloc::{realloc, dealloc}`.
Safe Vec operations and destruction then own initialization, moves and free.
Budgeted growth never exposes the inner Vec and reserves before an operation
could grow it. Both old and new layouts stay charged during replacement.
`grow_vector` validates the new array layout before calling global realloc
with the old Vec's exact nonzero layout and unchanged alignment. It keeps
the original Vec intact on null. Success consumes that allocation and
preserves every initialized element; an immediate pointer write replaces
the Vec descriptor without dropping the consumed descriptor. No callback
or fallible step occurs between realloc success and descriptor replacement.
An empty Vec uses vector; zero-sized elements never need growth.
`grow_string` lends its private byte Vec only to grow_vector, which leaves
length and initialized bytes unchanged on success and failure, preserving
UTF-8. The allocator may extend in place; accounting still admits the full
replacement beside the old layout before calling it.

The private Shared block contains an atomic strong count and initialized T.
Creation admits the metadata allocation through its caller's policy,
allocates the nonzero exact layout, refuses null, and writes both fields
before publishing. A live handle lends only shared references. Clone
uses checked atomic increment capped at isize::MAX; there is no weak
count, mutable access, or public raw conversion. Release decrements with
release ordering; the last owner acquires a fence, moves the initialized
block into a local, deallocates its exact original layout, then drops
the local. No Pin or address guarantee escapes Shared. State returns its
parent metadata charge only after the block is freed; a panicking T
destructor cannot leak that block or expose freed memory. Shared is Send
and Sync only when T is both. Production T is the private budget State
or a private SharedValue<T> containing a value followed by its Charge.
State's parent-chain depth is bounded at construction. The public safe
BudgetShared wrapper admits the complete SharedValue control-block
layout before construction; after the last reference frees that block,
field order drops the nested value before returning this admission. Any
nested allocation requires its own budgeted owner. No Pin guarantee
escapes.

SmallText<N> has private fixed bytes and a u8 length, limiting its content
to min(N, 255) bytes. Empty construction and Copy preserve validity;
copy/append accept only complete str values, check the length and slice
before copying, then update length. Refusal leaves the value unchanged.
ASCII lowercasing preserves UTF-8. The sole additional conversion,
SmallText::as_str, lends from_utf8_unchecked over that initialized prefix.
No mutable byte view or raw constructor escapes, and the returned borrow
excludes mutation. The fixed storage itself allocates nothing and belongs
to its enclosing owner's accounting; it is not independently charged.

Tests cover alignment, zero-sized values, layout overflow, null-equivalent
injected refusal, rollback, replacement overlap, concurrent admission,
worker handoff, owner lifetime, typed destruction and unwind. The source
confinement test pins the allowances and keeps unsafe out of other modules.
No allocator override, syscall or external dependency is introduced.
