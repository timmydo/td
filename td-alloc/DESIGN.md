# td-alloc

td-alloc owns fallible growth and budgeted storage. Its library root,
`src/owned.rs`, is `no_std`. It uses `core` and takes heap collection
types from td-std. Only `src/raw.rs` calls the global allocation
functions in Rust's `alloc` crate under `unsafe/td-alloc.md`. The normal
Cargo test pass compiles `examples/no_std.rs` with its own panic handler.
Linking std through the library would supply a second handler and fail.

Cargo and direct-rustc consumers of the full library compile the owned
root. Consumers needing only reservation helpers mount `src/lib.rs`,
which forbids unsafe code and uses `td_std::collections::VecDeque`,
`td_std::string::String` and `td_std::vec::Vec`. The control plane
provides these names through its `alloc as td_std` alias. The same
`no_std` example compiles the mount with just these three types. Both
surfaces take the caller's reservation context through the same operations.

## Allocation contract

`reserve_vec` and `reserve_vec_exact` take additional elements relative to
the vector's length. Both check existing capacity before reserving.
`push_in`, `extend_from_slice_in`, `resize_in`, `filled_vec`, `copy_vec`
and `with_capacity_in` take the caller's reservation policy and reserve
before growing storage. Zero capacity and zero-sized elements cost no
attempt. Refusal preserves the vector's existing elements. `push_in`
consumes the supplied element on refusal. Its construction and destruction
remain the caller's responsibility. Copy and repeated-fill operations
require `Copy`.

The std-only sibling `td-alloc-std` supplies `hash_map::reserve` and
`hash_map::insert` for standard hash maps. Each takes the caller's
`Reservations` policy. Spare capacity is free. Insertion reserves for
one key even on replacement, and refusal preserves the previous entry.
Hashing, equality and element destruction remain caller-owned code.
Direct-rustc programs mount the same adapter beside the safe helpers mounted as a
module named `allocation`. The deque helper `push_back` takes the caller's
reservation policy. Reusing a slot after a pop costs no admission.

`string_in`, `push_str_in`, and `reserve_string_in` similarly preserve valid UTF-8
and existing contents on refusal. `format_in(admission, format_args!(...))` writes into
fallibly grown storage and distinguishes a storage failure from a Display
failure. `write_fmt_in` appends into a caller's String under its reservation
allowance. A storage failure, Display failure or unwind restores the original text and
retains the available capacity. A Display implementation is arbitrary code: its own allocations
are outside the guarantee. Use primitives and allocation-free error types
when formatting on an error path. `format_into` writes to a caller-supplied
byte slice and returns the complete borrowed UTF-8 text. If it runs out of
space or formatting fails, it returns an error and the scratch slice may
contain a prefix. Formatting a result with ordinary
`format!` or `to_string` outside this API reintroduces an allocation.

`Error` has no heap storage. Capacity overflow and allocator refusal are
one allocation error; input size, CPU and retained-memory limits belong to
the consumer and retain its domain-specific errors. Errors must be
propagated, or handled with a pre-existing/static fallback. Retrying the
same request without releasing resources or changing admission is not a
recovery policy.

The helpers accept and return the same collection types that std re-exports. Returning a
Vec is not an assurance about later calls on it: unchecked growth, cloning,
collecting, formatting, boxing or conversion to reference-counted storage
must still be reviewed and guarded. There is no global allocator override,
catch-unwind recovery from OOM, or claim to prevent a kernel/cgroup OOM kill.
Allocator success need not mean physical pages have been committed.

## Caller-supplied storage

Storage belongs to the caller, who knows the operation's lifetime and
memory limit. A new production API, or one whose signature changes, takes
it as a parameter rather than allocating on its own account. In order of
preference:

1. A caller buffer, `&mut [T]` or `&mut [u8]`, returning the length used
   or a typed error when it is too small. The callee allocates nothing.
2. Growable caller storage: `&mut BudgetVec<T>`, `&mut BudgetString`, or
   a `&mut Vec<T>` the callee grows only through this crate's helpers.
   The caller can reuse it across calls; the callee appends and leaves
   earlier contents alone on failure.
3. A `&Budget` (or a child the caller made for the operation) from which
   the callee builds and returns owned storage, charged to it.

A callee that returns a `Vec`, `String` or `Box` it made itself without a
caller-supplied context is the pattern this replaces. Scratch a callee
needs only during the call comes from the caller's storage too, or from a
fixed-size stack buffer. One converted API does not oblige its crate's
others to convert, and an edit inside a function that keeps its
signature does not oblige it either. Wider conversion follows the
operation boundaries under "Adoption and enforcement", each operation
cut over completely with its callers (AGENTS.md principle 4); the
allocation guard's ratchet still records what remains.

## Reservation admission and failure tests

An operation may pass an `Alloc` by reference through its whole call
stack. Its atomic allowance is shared by every borrower, including on
other threads. `Alloc::new(n)` admits n attempts; `Alloc::UNLIMITED`
uses the reserved value `usize::MAX` and makes no atomic update. A
reservation that fits existing capacity costs nothing. An admitted
allocator request spends one attempt even if the allocator refuses it.
The safe-only mounted helpers and the owned crate share this API.

A budget created by `Budget::with_reservation_limit(bytes, attempts)`
carries its own allowance. Its metadata is allocated before the policy
takes effect. Creating a child costs its parent one allocation attempt;
`child_with_reservation_limit` starts the child's allowance after that.
A normal child inherits its parent's policy with no tighter local limit.
Every actual allocation spends one attempt on each finite ancestor and
on the allocating budget if finite. An ancestor refusal restores any
partial decrements; an allocator refusal consumes the admitted attempt.
Sharing a budget across threads shares these counters. When all ancestors
and the allocating budget have unlimited attempts, growth skips counter updates.
`Budget::is_spent` tells, without spending an attempt, whether the budget or an
ancestor has none left, so a caller that goes on after a want of bytes can tell
it from the end of its allowance.

Every byte budget owns its allowance. `Budget::new` admits unlimited
attempts. `Budget::root_in` takes the caller's separate reservation
policy for the root's metadata and starts the new root's allowance
after construction. All descendants share their ancestors' policy. The
`filled_vec` and `copy_vec` helpers take the caller's reservation policy
before allocating their single exact-capacity backing store.
`string_with_capacity_in` takes the same path for an empty string.
It refuses a capacity different from the requested byte count.

The vector reserve helpers, `resize_in`, `push_in`, `extend_from_slice_in`,
`string_in`, `reserve_string_in`, `push_str_in`, `format_in` and `write_fmt_in`
consult the caller's policy when capacity must grow. A formatter that returns
an error after a refused write keeps the allocation error.

Existing capacity and zero-sized elements spend no attempts. Workers borrow
or share the allowance of the operation that owns their result.
Tests step the allowance from zero until a representative operation
succeeds, require each earlier refusal to return the domain's resource
error, and verify that a later unrestricted operation still succeeds.
Actual capacity overflow is tested separately through the collections' fallible API.
These tests complement source review; they cannot find an allocation that
bypasses these helpers.

## Adoption and enforcement

Picture decoding, raw DEFLATE decoding, picture fitting and td-charset's
whole-input `decode` use the shared reservation path. Their codecs retain
input/output/work bounds. The raw inflater's legacy String-returning
wrappers and image encoders are outside the allocation-free error
guarantee. The HTML document parser and mutable document, DOM traversal
index, CSS syntax/cascade/interner and layout storage own their
allocations through shared budgets. Their
production sources reject recognized unchecked allocations and standard
heap collection names. Layout outputs retain their own charges while
overlapping replacements are constructed. CSS tokens may outlive their
stylesheet through computed-style references; that lifetime retains the
original budget charge. td-web's displayed and incoming pages, decoded
pictures, fitted copies and held save bodies retain shared admissions
through their owners (td-web/DESIGN.md §3 and §10, "Memory"); its
picture-decoding allowance remains a conservative external model, and
its profile is td-kv's std-heap tables, outside these budgets and held
by its own entry, byte and file bounds (td-web/DESIGN.md §6, "The
profile"); its td-kv inserts are recorded debt, and td-kv's removes,
which the guard does not name, allocate as well. Prose
measurement caches own actual capacity: the render thread's, which make
and lay out a page, under that page's budget; the window's, which hit
test and paint, under td-web's page root. Cache admission failure falls
back to uncached measurement. td-ui's
prose pages of other sizes are a fixed array of at most `prose::PAGES`
faces sharing one coverage scratch; each place's 1 MiB atlas page is
admitted through `filled_vec` together with its fixed shelf array
and reused by every face made
in that place after, so a page is allocated at most `PAGES` times a
scale, whatever is drawn. Their dedicated modules have
strict source guards. Each browser find takes a fresh 2 MiB child of the
page budget for its scratch and its matches; the scratch is dropped when
the search ends, and the old matches keep their own child until new ones
replace them, so at most two such children live. Search and reveal must
both succeed before new matches replace the old state. Browser selection copies and the UI clipboard's owned
text payload retain byte and shared-control-block charges through delivery
(short text fits inline in its containing value, without a heap allocation),
including sends that outlive their source page. Construction refuses above
1 MiB and preserves the old clipboard on allocation failure; its dedicated
payload module has a strict source guard. URL formatting, Wayland request
metadata and incoming pastes remain outside this adoption. Its render-worker mailbox and typed request/result slots use
one fallible shared owner on the page root, with eight (`QUEUED`) reusable request/result
slots admitted at startup and a content-type copy held inline or in a
BudgetString. Tickets keep the mailbox's charge through their lifetimes. Thread startup still uses std/OS machinery.
General UI, fetch/window IPC, URL metadata and other existing subsystem
allocations remain migration debt.

JMAP request byte and token backing uses owned child budgets under one
HTTPS worker-pool budget. Parsing, validation, response emission and recovered
buffers retain admission until their final owners drop. JMAP dispatch-owned
call/reference/ID plans, creation overlays, mutation plans and response
buffers, Email/get header selections and MIME projection scratch share that
same child and its explicit method allowance. Search/draft composition,
transport/library internals and response files
retain separate limits; this is not a whole-request allocation guarantee. The request storage module and
the allocation-free HTTP date formatter have additional source guards that
reject recognized allocation operations and standard heap collection names.
Migrated leaf JMAP method modules forbid standard heap owners and recognized
allocating constructors/conversions. Their fixed-buffer growth methods and
budgeted reservations retain operation counts in the debt inventory.
Mixed adapter modules remain covered by the debt ratchet alone.

The repository allocation guard is a source-level ratchet over production
Rust. It excludes recognized test-only code and literals/comments, scans
new files too, and compares each file's recognized allocation operations
with the committed debt inventory, one list per crate under
`builder/allocation-debt/`. Direct std reservation calls also count,
so new code uses the shared admission path. New operation categories or
increases require migrating to td-alloc or a specifically reviewed debt amendment.
Removed debt must be removed from the inventory. Inspect it with
`td-builder gate-crates allocations`; produce a candidate inventory with
`td-builder gate-crates allocation-inventory`, and write the lists of named
crates with `--write CRATE...`. Review changes before committing
them; generation is not approval. The allocator
implementation's reserved growth operations are recorded explicitly too;
it has no directory-wide exemption. The host guard itself retains the
control plane's allocating source scanner, filesystem reads, ordered maps
and String diagnostics, recorded in that same inventory. It is an explicit
bootstrap debt admission, not an allocation-safe runtime boundary; migrating
it requires migrating that whole scanner operation and its error paths.

A budget-only crate (`BUDGET_ONLY_CRATES` in the guard) names neither
`std` nor `alloc` in production, so no std heap type, `vec!`, `format!`,
`ToOwned` or `ToString` is in scope there. td-calendar and td-nocloud use core alone.
td-ecma-regex, td-js, td-math, td-nfc and td-unicode can still load alloc through
td-alloc, so alloc's inherent `[T]`, `str` and
`CStr` methods (`to_vec`, `repeat`, `join`, `replace`, `concat`, `sort`,
`to_string_lossy` and their kin, with their boxes' `into_vec`,
`into_string` and `into_c_string`) stay reachable through any slice,
`str` or `CStr`, td-alloc's owners included: the guard counts each there
when it is called as a method with the arity alloc's method takes, or
with arguments it cannot count (a macro fragment, a closure, a `<` no
`::` opens), a call of another arity being some other method; when it
is reached by any path but `core::mem::replace`, since an alias, import,
projection or `Self` can name `str` or a slice by any word; and whenever
it is named inside a macro body or invocation, where a fragment can make
it a method and a matcher can drop the `.` or `fn` written before it. A
`r#` spelling is the same name (a macro's included), and a field of that
name is no call. Core's methods of those names and arities
(`char::to_lowercase`, `u8::to_ascii_uppercase`) are counted too,
conservatively, by method or path; such code uses `make_ascii_*`
instead. Every other allocating
method (`push`, `clone`, `collect`, `try_reserve`, `with_capacity` and the
rest) needs a std receiver, which such code gets only through a call
counted there or a td-alloc helper it may not name, so on td-alloc's
owners those names are admitted growth and the guard does not count
them there; the allocation macros and raw allocator calls still count.
It holds the premise instead of trusting it: one library root declaring
`no_std` among its leading attributes, no build script, binary or other
production target, no production `std`, `alloc`, `extern` or `include` name, no
path attribute, no module declared inside a macro body or invocation
(whose fragments could assemble a path attribute the scan cannot see),
`core` only as a whole import or, outside any macro, as the root of a
path before a named segment (so `core::mem::replace` is core's: a
generic parameter `core: ::Tr` or a matcher splitting `core::x` into a
name it imports as could shadow the crate), no production module in a
directory the scan skips as test code (an out-of-line test module
elsewhere is scanned as production), no word naming one of td-alloc's
helpers over std collections (by word, not path, since a glob import
reaches them unqualified; so a budget-only crate gives no item of its
own such a name, `push_back` included, rather than the guard following
imports), and dependencies only on td-alloc and budget-only crates,
each declared as `{ path = "../NAME" }` in a manifest of bare keys under
known tables with no multi-line string, which its line reading could
misplace, and a test profile that sets only `opt-level`. A crate failing
it fails the guard, never falls back to counting. Such a crate names its
methods as the language it implements does, never to steer around the
scanner.

To come, open from the guard's last review:

- `production_code` blanks a line-leading `#[cfg(test)] mod … { … }`
  before the budget-only premises and the counting run, inside a macro
  invocation too, where the macro may emit the body into production
  code; such a block inside a macro is to be refused before blanking.
- The pin of td-alloc's public std-collection surface stops an `impl`,
  `pub struct` or `pub type` where clause at its first comma, exempts a
  whole `pub trait` whose first method has a helper's name, and its
  list of alloc types leaves out `CString`, `Weak`, `ToOwned`,
  `ToString` and the `alloc`, `ffi`, `boxed`, `rc`, `sync` and `borrow`
  paths.

The newc writer in `engine/src/cpio.rs` is also mounted by standalone
target programs and fixtures. Its original `build` entry point has one
direct fallible reservation for the complete validated archive. Callers
that own storage supply the exact backing through `build_prefixed`,
including the base image and its alignment bytes in that reservation.

The guard is deliberately not a type-system proof: aliases, custom methods,
macro expansion, callbacks, trait implementations and dependency internals
can hide allocations. Counts per file and category also cannot distinguish
one removed site from one added site of the same category. Its inventory
can contain false positives such as nonallocating custom `push` methods. Reviewing the call graph and testing
failures remain required. A baseline is a record of debt, not permission
to add unchecked allocation to existing code.

The compositor's CPU temperature and system battery samplers admit
the standard library's owned directory entry path when enumerating
the kernel's hwmon and power_supply classes.
Stable Rust exposes both the entry name and path as owned values. The
sampler holds one such path at a time, drops it before the next device,
and uses fixed buffers for attribute paths and values. The remaining
infallible allocation in `DirEntry::path` is specific to those two enumerations.
The network sampler likewise receives an owned name from `DirEntry::file_name`
for each interface. It keeps the selected name and transfers a valid UTF-8 name
directly from the directory entry. Conversion of an invalid name uses the
sampler’s allowance.

Migration proceeds at operation boundaries: parsers and decoded buffers,
then rendering, networking and storage. Replace an operation's diagnostics
and fallback paths along with its main allocations. Shared ownership that
requires a newly allocated Arc/Box cannot be made fallible by a Vec helper;
use `BudgetShared` for immutable shared ownership, transfer ownership or
reserve reusable storage. Other owning surfaces need their own audit under
UNSAFE.md. The stable global allocator API does not
currently provide a safe fallible replacement for every collection.

The mail service and standalone HTTPS gateway share the existing
resolver and TLS adapter in `td-transport`, HTTP framing and client in
`td-http` and certificate orders in `td-acme`. The inventory follows
the moved sources. The identity fixture shared across test crates
lives under `td-transport/tests` outside production accounting.

The standalone HTTPS gateway records four fixed shared ownership
sites in `td-https/src/tls.rs`. The existing TLS adapter
requires `Arc` for the runtime clock, TLS clock handle, server identity
and server configuration. The first two are created once at startup
and the others once per admitted certificate generation. Workers
retain a reference only for their current connection. A request cannot
create a generation. Migrate these sites with the transport and
td-crypto shared ownership APIs.


The host recipe definition for `td-desktop-test` uses four fixed
`vec!` literals for its build steps, executable and result paths, and
check descriptor. Their lengths are set in source. The recipe registry
constructs these descriptors infallibly. The viewer, SSH relay and server
do not consume this allowance.

## Owned byte budgets

`Budget` is an explicitly passed, movable shared identity. Creating it and
its children is fallible; `try_clone` shares the identity without allocating
and refuses reference-count overflow. There is no implicit thread-local
budget, reset operation or unlimited constructor. A chain has at most 16
nodes, including the root, bounding admission, rollback and destruction.
`ptr_eq` compares live budget identity without allocating; clones share an
identity, while a child or an independently created budget has its own.
Each budget charges its own control block; a child also charges that block
to every ancestor. Its limit includes this metadata. The control block
stays charged while any handle, descendant or storage owner remains alive.

`charge` admits bytes against every ancestor before storage is allocated.
Concurrent partial admission can conservatively refuse another operation;
it cannot permit oversubscription. A failed ancestor admission rolls back
all descendant counters. `used` includes reservations currently in progress.
The non-cloneable `Charge` returns its bytes on drop; consumers of external
resources must release those resources before dropping their charge. Forgetting
an owner leaks its admission too and cannot replenish a budget.

`Charge::shrink_to` returns only the excess reservation to every ancestor,
without releasing or reacquiring the retained bytes. It never allocates.
Equal sizes and zero are allowed; a larger requested size returns `Limit`
without changing the charge. Release the corresponding resources before
shrinking: changing accounting does not resize or free storage. A zero-byte
charge still retains its budget identity and metadata until dropped.

`Resident<T>` holds an externally allocated value with its charge. The
caller supplies the retained byte count, including spare capacity.
Construction shrinks the charge to that size. Both a refused shrink and
normal destruction drop the value before releasing its bytes.

The limit bounds the requested layouts of participating heap allocations,
including spare capacity and budget metadata. It excludes allocator-internal
metadata, fragmentation, stack storage, OS page commitment, mappings and
allocations outside the API. It is not an RSS or cgroup guarantee. Shared
library internals and user-supplied constructors/destructors remain outside
this contract. A container of owned strings charges its element array;
each string's storage needs its own budgeted owner. Service policy retains
separate input, work, concurrency, descriptor and disk limits.

## Owned storage and arenas

`Scratch` supplies fresh buffers to operations such as URL parsing.
Its supplier takes the operation's budget and the exact size in bytes.
It holds all the capacity charges together until the operation ends,
including space for the charges themselves. A caller that keeps a result
accounts for its retained capacity separately. Each buffer is filled
within its reserved capacity.

`BudgetVec` admits an exact requested layout before allocating and retains
its charge alongside the vector. A grow admits the whole replacement while
the old capacity remains charged, then requests fallible reallocation.
The allocator may extend in place; admission still conservatively covers
both layouts until success consumes the old allocation. Replacement
borrows the existing budget identity instead of cloning its reference count;
a scoped pending reservation rolls back on failure or unwinding. Refusal preserves
the original storage. Failed admission/allocation
preserves the old values and capacity. Amortized growth clips spare capacity
to currently available headroom
across every ancestor and the layout limit. A stable tight cap therefore
does not force repeated one-element reallocations and quadratic copying.
Headroom is only a sizing hint: concurrent admission can change it, and
the complete replacement charge remains authoritative. If that admission
fails, growth may fall back to the exact requested size once. It does not
retry an allocator refusal. Clear/truncate retain storage and therefore
its charge.
Zero-sized element storage costs no bytes or allocator attempt.

Borrowed slices and consuming BudgetIntoIter iteration preserve admission.
The consuming iterator holds the original backing charge until it drops,
even after yielding its last element; unconsumed elements are destroyed
before that charge returns. There is no mutable std collection access,
infallible Clone, raw ownership extraction, or implicit budget transfer.
`Buffer` freezes length/capacity for queued parser backing; moving or
recovering its `BudgetVec` retains admission. `BudgetString` preserves UTF-8
and offers fallible append and constant-time string borrowing. Copy/fill
operations do not invoke a custom Clone implementation. Borrowed iteration,
Debug and equality preserve storage ownership. Checked removal cannot grow.
`push_within_capacity` never allocates: it returns an unstored value when
full, allowing fixed-size producers to use previously admitted capacity.
SmallText<N> keeps at most min(N, 255) UTF-8 bytes in fixed storage. Copy
and append reject overflow without changing existing text, ASCII folding
preserves validity, and constant-time str views expose no mutable bytes.
It never allocates; an enclosing budgeted owner accounts for its storage.
Its one private unchecked UTF-8 conversion is recorded in `unsafe/td-alloc.md`.

BudgetString's `push_str_within_capacity` appends without reserving or growing,
refusing before mutation when the bytes do not fit. Its `truncate` cuts back
to the char boundary at or below the length, never panicking, unlike
`String::truncate`, and keeps its capacity and charge. BudgetString has fallible copy/clone and scalar append; immutable str
borrowing exposes no unchecked mutation. ASCII lowercasing preserves size
and UTF-8. Ordering, hashing and Borrow<str> expose existing values without
allocating; user-defined comparison/hash implementations remain caller code.

`BudgetBox<T>` owns one mutable value and its charge. It admits a
one-element BudgetVec and converts it to a boxed array at exact
capacity. The [conversion is in place](https://doc.rust-lang.org/std/vec/struct.Vec.html#impl-TryFrom%3CVec%3CT,+A%3E%3E-for-Box%3C%5BT;+N%5D,+A%3E).
A zero-sized value needs no allocation. Only references to the value
escape. The allocation is freed before the charge is returned.

`BudgetShared<T>` provides immutable strong ownership with fallible
construction and checked, allocation-free `try_clone`. Its control block
and inline value are charged before allocation; nested storage must retain
its own admission. For externally allocated storage inside the value,
`with_retained_bytes` includes its capacity in that same charge so the
charge follows the last handle. Count only storage the value owns and
which has no other retained charge. Final destruction frees the control block before dropping
the value and returning its charge. There is no weak pointer, mutable access,
infallible Clone, or raw ownership conversion. Send/Sync require T: Send + Sync.
ptr_eq compares retained shared values without exposing ownership.
`is_sole_owner` reports a snapshot of the strong count. A table can
retire an entry when its handle is the sole owner and the table lock
excludes concurrent borrowing of that handle. This test grants no
mutable access and cannot exclude a clone through an existing borrow.

BudgetMap stores ordered key/value pairs in one BudgetVec. Lookup is binary;
insertion shifts a suffix, so bulk untrusted indexes should append and sort
instead. New insertion reserves before mutation; refusal preserves entries.
Replacing an existing value needs no allocation and retains its old key.
Nested keys and values own their own admission. Consuming iteration retains
the backing charge like BudgetVec, and removal cannot allocate.

`Arena<T>` owns typed values with stable, bounds-checked indices. It grows
fallibly from the same budget and destroys values on drop. References borrow
the arena and exclude simultaneous growth; addresses are not stable across
growth. Indices are offsets local to one arena, not globally branded handles.
No raw heterogeneous bump allocator or unrun-destructor policy is implied.

Budget exhaustion, size/reference-count overflow and allocator refusal are
separate allocation-free errors. Callers use existing/static refusal paths
and reserve completion capacity before durable effects. Raw allocations and reallocations use the owning budget's reservation
policy after byte admission and before the allocator request.

Every migrated application scenario needs before/after performance evidence
under the same build profile and workload, covering representative latency,
throughput and retained/peak memory. Primitive microbenchmarks supplement the
scenario measurement; they do not establish whole-service performance.
