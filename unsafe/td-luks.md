# `td-luks` — device-mapper activation and reencryption

One surface record of `UNSAFE.md`, which holds the rule and the
roster; read it first.

The library keeps `forbid(unsafe_code)`. Only the x86-64 Linux program
uses `deny` with one function-scoped allowance in `bin/dm_sys.rs`:
`syscall3` emits one syscall instruction. Its sole caller borrows the
opened `/dev/mapper/control` File and a live, eight-byte-aligned owned
64 KiB packet. Open uses O_NOFOLLOW and checks a character device with
major/minor 10:236. The module mounts td-fs's safe `device.rs` for that
split, also used by the lock names and guest fixtures. The confinement
test pins both source files in full.
There is no descriptor adoption, mapping, FFI,
pre-exec hook or owned pointer dereference.

The only syscall is ioctl(16). Its private request enum selects exactly
DM_VERSION(0xc138fd00), DM_DEV_CREATE(0xc138fd03),
DM_DEV_REMOVE(0xc138fd04), DM_DEV_SUSPEND(0xc138fd06),
DM_DEV_STATUS(0xc138fd07), DM_TABLE_LOAD(0xc138fd09),
DM_TABLE_CLEAR(0xc138fd0a), DM_TABLE_DEPS(0xc138fd0b), or
DM_TABLE_STATUS(0xc138fd0c). No caller supplies a raw request, descriptor
or address. The assembly accounts for rcx/r11 and memory effects. Calls
are not blindly retried on EINTR: a secure request can have cleared its
input, and a mutating request can have changed kernel state.

Packets carry ABI major 4 and need minor 20 or newer, when secure-data
was added. All requests set DM_SECURE_DATA_FLAG (0x8000), including
key-bearing table queries. User buffers are zeroed on drop; key hex is
written directly into that buffer, never a String. A fixed 312-byte
header includes seven padding bytes; successful fixed-header replies
may report only 305 bytes. Every output is bounded by the allocation,
variable payload offsets and lengths are checked, and BUFFER_FULL is a
refusal. Dependency lists admit at most 256 devices. Table queries must
return one to three crypt or linear targets. Input target `next` offsets
are relative to each target; kernel reply offsets are relative to the
payload base. Only the final reply may point into up to seven alignment
padding bytes beyond data_size; the parser never reads those bytes.
Encoded extents are contiguous from zero, positive and aligned to eight
512-byte units, with checked offset and IV ends. Table comparisons check
every target and parameter, and creation verifies backing dependencies.
No kernel-held pointer outlives the call.

Activation loads aes-xts-plain64, a 64-byte key, IV offset zero, data
sector 32768 and sector_size:4096, then resumes and checks its UUID,
name, table and backing device. Read-only activation sets
DM_READONLY_FLAG (0x1) on TABLE_LOAD and verifies that DEV_STATUS
reports it after resume, before publishing the mapping. Ordinary
activation verifies the flag is clear. Load/resume failure clears the inactive
table and removes the created device. Reencryption additionally permits
crypt targets at validated segment offsets/IVs and linear targets over
owned helper mappings or the raw data region. Keys enter only the
wiped packet. Suspend requests fix NOFLUSH and SKIP_LOCKFS. Temporary
crypt mappings may use DM_DEV_REMOVE with DM_DEFERRED_REMOVE (0x20000),
requiring ABI minor 27 or newer; a held safe std File keeps the mapping
alive until its final close, including process exit. Safe std publishes
`/dev/mapper/NAME` as a symlink to the verified devtmpfs node; names
cannot contain path separators, and an unrelated regular file or live
mapping is never replaced. Safe std's lock-file protocol serializes
td-luks open/close by mapping name; kernel CREATE must succeed before a
stale entry is unlinked, including when competing with stock cryptsetup.
Reencryption's UUID lock precedes header and mapping-name locks. Initial
UUID discovery uses a nonblocking shared header lock, so
open/start/resume refuse an active exclusive owner without waiting for
its full operation. Close takes the UUID lock, refuses an active
reencryption, and traverses bounded dependencies to remove at most the
expected overlay and hotzone helpers, checking exact names, volume-bound
UUIDs and device identities. Unreferenced helpers at those two names are
admitted bottom-up only with matching UUIDs and dependencies on the same
backing device or an already verified helper. Authenticated restart
cleanup also removes orphan td-luks temporary maps with the matching
volume UUID and raw-device dependency. Busy retained stacks require
close or reboot; no force-remove or error target is exposed.

The safe runtime uses std's O_DIRECT file opens for raw and temporary
crypt devices, verifying block-device identities against the held device
and created mapping. A 4096-aligned zeroed-on-drop buffer carries one
plaintext sector. Header/resilience I/O stays on the locked buffered
File. Recovery and resume sync authenticated metadata before modifying
data or reusing resilience; clean/final commits follow the data sync.
`td-luks/DESIGN.md` records the stack and crash ordering.

`tests/confinement.rs` pins the complete syscall module, allowance and
program module inventory; packet tests exercise exact encoding and
malformed replies. `fixtures/activation.rs` compiles the same module
into a disposable td-vmm oracle to inspect both programs' tables, exercise
suspend/resume and failed-load cleanup, and verify cross-program
activation, plaintext and removal. That helper runs control ioctls only
as guest PID 1.
`fixtures/reencryption.rs` also uses this pinned module only in its guest,
covering both resilience modes, stock interruption prefixes, live process
kills, concurrent data I/O, UUID exclusion and helper cleanup. Its host
owns a bounded td-vmm child and temporary image; it does not issue ioctls.
`fixtures/metadata.rs` uses it the same way, only in its guest, to create
and remove the temporary dm-crypt mappings that encrypt its plaintext
into the old and new ciphertext. The confinement test pins all three
helpers to `#![deny(unsafe_code)]` and this one module. They are built only
by the host-diagnostic `vm-fixture-runners` recipe, which no image or
other recipe consumes, so they add no shipped target input or host
syscall surface.
