# Synchronous binding transfer

The engine host may use this optional value codec for a call through
`Argument::Binding`. The local API and the callback lifecycle follow
[The host](DESIGN.md#the-host). Both ends run the same version.

1. The engine host first handles operations that need the local heap.
   In particular, call `collect_weak_keys` only on the private rooted
   WeakMap and Set. It fails on a remote binding. Inspect `data_kind`
   locally when only a class name is needed. This also avoids sending
   the contents of a buffer just to test its brand. Check
   `Binding::in_jobs` locally too. A relayed call always reports
   false because the checkpoint state belongs to the local engine.
2. `Binding::encode_request` replaces a caller-supplied byte vector
   with the arguments. The aggregate is checked before flattening any
   ropes. Only the visible bytes of an ArrayBuffer or view are copied.
   No lookup invokes page code. The engine retains all roots during
   the synchronous call.
3. `serve_binding` validates the whole request before dispatching
   `Host::binding` once. It takes a budget for the decoded arguments
   and for `byte_storage` and `text_storage`. A remote binding has no
   heap to collect. A returned byte vector must belong to this budget.
   The host's reply or error replaces a caller-supplied byte vector.
4. The engine host returns `Binding::decode_reply` directly. UTF-8
   borrows the reply and UTF-16 borrows the caller's unit scratch.
   A buffer is copied into a fresh vector charged to the engine,
   retrying after collection. The binding charges the encoded byte
   counts and the host's saturating work counter. Normal conversion
   of the reply to a script value also charges its usual cost.

The embedding owns transport, cancellation, request ordering and
the selection of the receiving host. Bind each call to the right
session, task and authority before servicing it. All argument values,
including class tags and numeric identifiers, are untrusted. Check
all operation-specific arguments, state transitions and quotas in
the receiving host. A class tag cannot prove identity or ownership.
Only pass arguments intended for that host. An operation needing a
script handle stays local.

Each message is bounded by `BINDING_BYTES` (16 MiB including headers).
Use budgeted buffers and enforce that limit before receiving a body.
The host checks cancellation during long operations. The codec checks
the host's cancellation flag around request decoding. The embedding
checks cancellation around transfers and while waiting. Oversized
local requests and oversized remote storage requests give RangeError.
The codec validates frame structure before allocating argument or
reply data. A failed encode leaves an empty output buffer. Malformed
input, allocation failure or a failure to encode the host's result
ends the exchange. Never replay
a request after a failure, since the host may already have acted.

## Version 1

All tags and counts of arguments are single bytes. Integers and
binary64 numbers are little endian. Each variable field starts with
a u32 byte count, followed by exactly that many bytes. UTF-16 fields
have even byte lengths and preserve unpaired surrogates. Trailing
bytes, unknown tags and invalid UTF-8 are errors.

A request begins with ASCII B, version 1 and the number of arguments
(0 through 64), followed by the values in order.

| Tag | Argument |
| --- | --- |
| 0 | No accessible value or data class |
| 1 | Binary64 |
| 2, 3 | Latin-1 or UTF-16 string |
| 4 through 8 | Record, array, date, map or set class |
| 9 through 12 | Byte sequence with no class, buffer, DataView or typed array class |
| 13 through 15 | Resizable buffer, DataView or typed array, no payload |

A detached source carries zero bytes. A resizable source raises a
TypeError only when the host asks for its bytes. Values with the same
observable binding accessors need no further distinction.

A reply begins with ASCII R, version 1 and a u32 host work count,
followed by a single tagged result.

| Tag | Result |
| --- | --- |
| 0 through 3 | Undefined, null, false, true |
| 4 | Binary64 |
| 5 through 7 | UTF-8 string, UTF-16 string or ArrayBuffer bytes |
| 8, 9 | TypeError or RangeError with a generic static message |
| 10 | One termination byte |

Termination codes 0 through 2 represent out of memory, cancellation
and deadline. Codes 3 through 10 represent the faults StaleHandle,
ForeignHandle, NotAtom, ScopeOrder, Bound, CounterOverflow, Bytecode
and Corrupt in that order.
