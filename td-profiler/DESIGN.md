# td-profiler — continuous system profiling

This file is the normative specification for `td-profiler`. Where the code,
recipes, image, and this document disagree, one of them is a bug.

## 1. Product contract

A running td deployment continuously produces bounded, local files that show
where every observed user-mode process spends CPU time. The files are useful
without a hosted service or an interactive profiler UI: an authorized human
or AI agent can read process summaries, function hot spots, folded stacks,
and the provenance of the executable and symbols used to resolve each
address. Shipped debug companions carry symbols and no line program, so the
reports state source-line attribution unavailable rather than guessing it.

Sampling is statistical. A short-lived task may execute between samples, and
the absence of samples does not prove that a task used no CPU. `td-profiler`
therefore reports tasks observed through perf task records separately from
tasks which received samples. It never turns an unresolved or truncated stack
into an apparent complete stack.

The first implementation measures on-CPU user time. Scheduler records bound
off-CPU intervals and say whether a switch-out was preemptive, but without
wakeup events they cannot divide an interval into sleeping and runnable time
or identify a wait cause. Wall time, blocked time, allocation profiling, and
traced arguments are different measurements and are not inferred from CPU
samples.

## 2. Build-time observation contract

Frame pointers are a property of the shipped target platform, not an opt-in
debug profile. Every source-built user-mode object which can execute in the
shipped system uses them, including:

- source-built libraries and the userland closure;
- target-built td control-plane programs and Rust userland;
- registry dependency crates, build-script C/C++ objects, and direct `rustc`
  recipes.

The policy covers the whole compiled closure because one omitted frame pointer
can truncate every caller above it. Optimization, link-time optimization, and
panic strategy remain independent choices. The Debian build root's tools,
build-only intermediates which cannot execute in the shipped system, the
kernel and firmware are separate contracts. Marked foreign application payloads cannot
acquire frame pointers after the fact; §7 defines their explicit fallback.

The Rust toolchain td fetches on demand is upstream's prebuilt release (AGENTS.md "Rust
toolchain"), not a source build. Its rustc, Cargo, Clippy, rust-lld and LLVM
carry no debug companions. The toolchain is absent from the image; its
account-owned cache is outside the deployment's object index, so samples in them keep their raw addresses and report as unresolved
(`symbol-coverage-unavailable`) without td attribution.
Its prebuilt standard library, which every Rust output links, keeps frame
pointers in only part of its code: each Rust output's assembly-exception
marker names it (`rust-toolchain`) as a coverage boundary beside the
compiler-runtime assembly. td's own crates and their dependencies keep the
policy below.
Debian's imported glibc and libgcc are also prebuilt coverage boundaries.
Their shared objects and timezone tools carry no td debug companions; the
image explicitly excludes their two store outputs from its object index,
so samples there remain unresolved (`symbol-coverage-unavailable`). Every
source-built output that can contain their static code carries the
`glibc-x86-64` and, where applicable, `gcc-runtime` exception entries naming
Debian's prebuilt runtime. The existing `assembly-boundary=1` wire token is
conservative: it covers prebuilt code as well as hand-written assembly.
No frame-pointer or complete-symbol guarantee is made for those bytes.

Implementation increment 1 makes this a checked current claim.

The compiler policy applies to compiler-generated code. Hand-written assembly
which changes the frame chain must either preserve the architecture's frame
pointer convention or appear in a reviewed exception roster. An exception is
a named coverage boundary, not permission to certify the containing object as
fully unwindable. Every split output records the conservative transitive union
of applicable roster entries at `lib/debug/.td-assembly-exception`; this
includes glibc startup and libgcc in downstream static executables, plus the
Rust runtime where applicable. Every Rust
output a recipe builds is linked by td-link (`td-link/DESIGN.md`) from
gcc-runtime's start files and static libgcc, so its marker names
gcc-runtime's libgcc assembly.
Offline analysis therefore does not need the recipe checkout to discover a
boundary.

Rust compilation emits line-table debug information and ordinary symbols;
the split below keeps only the symbols. The line tables still reach the
linked image and so its build ID, which keeps each runtime's bytes
independent of what its companion retains. Every varying build path is
remapped before it reaches the compiled objects. The canonical roots are
`/td-build` for package source, `/td-build-root` for other build scratch,
and `/td-cargo` for Cargo's working state; vendor source is mapped below
`/td-cargo/vendor`. The Cargo runner hands build scripts' C, which no recipe
has today, the Rust
objects' policy above as CFLAGS: `-O2 -g1 -fno-omit-frame-pointer` and the
same three remaps. `-g1` is what records the DWARF producer the runner
checks. A crate's own flags follow CFLAGS, so a crate may raise `-g`,
which the split prunes, or drop frame pointers; after the build the
runner reads every C object's DWARF producer and refuses one that lacks
`-fno-omit-frame-pointer` or names a later `-fomit-frame-pointer`. An
object with no C producer must come from a preprocessed `.S` source:
hand-written assembly, a coverage boundary as below. A plain `.s` leaves
no dependency list, so its object is refused. Timestamps,
archive ordering, and other build identity inputs remain pinned by the normal
recipe reproducibility contract.

A recipe links each user-mode ELF with a deterministic GNU build ID, using the
linker's SHA-1 build-id form. This is a pair check over linked bytes, not object
provenance or a statement of cryptographic trust. Every ELF gets a debug
companion: the recipe installs the runtime normally and places the companion
at the same relative path below `lib/debug` in that output. For example:

```text
/td/store/<output>/bin/td-svc
/td/store/<output>/lib/debug/bin/td-svc.debug
```

Shared objects use the same rule (`lib/X` and `lib/debug/lib/X.debug`). A
runtime ELF is stripped only after the companion has been created. The recipe
requires the same `.note.gnu.build-id` bytes in both files and refuses a
missing or duplicate note. Both files live in one content-addressed output, so
garbage collection, deployment selection, and rollback cannot separate code
from its symbols. Debug files are not separate downloads and require no
td-operated server.

The standalone host-built musl td-mta artifact uses this same SHA-1 identity,
symbols-only pruning and pair validator, retaining `td-mta` and `td-mta.debug`
together. Its operator layout places those files at `bin/td-mta` and
`lib/debug/bin/td-mta.debug`. That separate portable build is documented in
`td-crypto/PORTABLE.md`; its pinned upstream prebuilt std/libc and provider
assembly remain profiling boundaries. It does not establish this target
artifact graph's provenance or whole-closure frame-pointer coverage.
This mirrors the companion naming rule, not index discovery: td-profiler
currently accepts runtime paths only under canonical `/td/store` children,
so it does not discover this standalone `/opt` installation. An installed
service bundle (`SERVICES.md`) carries its companions the same way under
`/var/opt`, outside the image's object index, so samples in its programs
also stay unresolved.

A package that copies a source-built runtime out of the output that built it,
as the `mail`, `news` and `web` application packages copy `td-mail`,
`td-news` and `td-web` into `files/bin`,
carries the companion at the copied runtime's own path below its `lib/debug`
and the producing output's `.td-assembly-exception` marker at that tree's root:
the producing output is not in the image's closure, so nothing else would put
them where the object index looks. A package that copies runtimes from several
producing outputs, as `mail` copies td-mail and td-secret, carries
one marker at that root, so its exception set must be the union of the
producing outputs' sets; for std-only Rust outputs of one toolchain that is
one set, and the package's recipe test pins the equality.

Stripping removes the full ordinary symbol table and non-allocated debug
payload from the runtime after both have been copied to the companion. Dynamic
symbols and allocated sections remain available to the loader. An allocated
section is part of the runtime mapping even when its name begins `.debug_`;
rustc's `.debug_gdb_scripts` registration section is the known example and
remains in both files. Pair validation distinguishes it by `SHF_ALLOC` rather
than by a name allowlist.

Companions carry ordinary symbols and no DWARF: `.symtab`, `.strtab`, the
build-ID note, and the section headers `objcopy --only-keep-debug` leaves
over its NOBITS allocated sections. The producer removes `.debug_info`,
`.debug_abbrev`, `.debug_aranges`, `.debug_types`, `.debug_ranges`,
`.debug_rnglists`, `.debug_frame`, `.debug_loc`, `.debug_loclists`,
`.debug_str_offsets`, `.debug_addr`, `.debug_macro`, `.debug_macinfo`,
`.debug_pubnames`, `.debug_pubtypes`, `.debug_gnu_pubnames`,
`.debug_gnu_pubtypes`, `.debug_names`, `.debug_sup`, `.debug_cu_index`,
`.debug_tu_index`, `.gdb_index`, and the line program with its string
tables, `.debug_line`, `.debug_line_str` and `.debug_str`, from every
companion. Pair validation requires exactly one well-formed `.symtab` and
refuses any non-allocated `.debug_*`, `.zdebug_*` or `.gdb_index` section
left in a companion, compressed or not, so a section the roster misses
fails the build rather than shipping. Source-line attribution is
therefore unavailable for every td-built object: in the October 2026
image the line programs were 77 MiB of the companions' 100 MiB of
sections, and symbols alone keep function attribution.
The image recipe records the companions' total bytes and enforces a literal
compiled ceiling kept outside the measuring code.
The shipped deployment's ceiling is 128 MiB for the complete standard image.
Changing it is reviewed with the corresponding size report. The last image
built under the line-table policy reported 116,523,630 companion bytes and
the first built under this one 34,388,814. This keeps the always-available
data useful for function attribution without turning every deployment into
a full debugger SDK.

The deployment bundle records `deployment/debug-size` beside `root.erofs`.
It remains a derived build report rather than a boot payload: the exact
three-payload `td-deployment-v1` manifest stays readable by selectors already
installed before profiling, while the manifest's `root.erofs` digest binds the
debug companions whose size the report measures. The report is a stable
`key=value` file and enforces its scope's compiled ceiling before the
deployment can be committed.

Debug information is expected to change output hashes. Reproducibility means
that the same declared inputs produce the same runtime and debug bytes; it
does not mean that enabling observability preserves an older store path. The
stable control-plane builder identity therefore does not stand in for producer
semantics: every debug-splitting derivation carries the compiled
`symbols-v2` policy token, including the imported Debian runtime boundaries.
A global splitter transform requires changing that version token;
`symbols-v1` replaced `line-tables-v2` when companions dropped their line
programs. The double-build check remains the oracle. Increment 1 copies
the same `td-boot`
source below two different source and build roots, canonicalizes each with the
shared direct-rustc policy, and performs two independent links and companion
transforms. It compares both the installed runtime and companion byte for byte;
the normal closure checks remain the wider reproducibility backstop.
Git's shipped companions no longer contain DWARF against which to check
source-path remapping. Its recipe still supplies the canonical compiler
remaps, but its package check does not prove the pre-strip line program's
paths. Static-archive `DW_AT_comp_dir` checks for zlib remain, as does the td-boot double-build oracle above; neither
is a Git-specific pre-strip DWARF proof.

## 3. Collection boundary

One system service opens Linux perf events system-wide, once per online CPU,
from the deployment's outer PID namespace. It requests software CPU-clock
samples and `PERF_RECORD_FORK`, `EXIT`, `COMM`, and `MMAP2` records. The raw
schema can preserve context-switch records for forward compatibility, but the
first version does not request their high-volume stream until it models
off-CPU attribution. `sample_id_all`, `use_clockid`, and `CLOCK_MONOTONIC` are
pinned so
every non-sample record carries PID, TID, time, and CPU on the same clock as
startup fences and capture manifests. Samples exclude kernel and hypervisor
execution and include those fields, instruction pointer, and a user call
chain.

The metadata and sampling event for one CPU redirect into one ring with
`PERF_EVENT_IOC_SET_OUTPUT`, so kernel ring order breaks same-CPU timestamp
ties. Atomic acquire/release accesses to the kernel-shared head and tail
publish complete records without a Rust data race. Rings merge by monotonic
time, then CPU number and per-ring sequence. `PERF_RECORD_FORK` and
`PERF_RECORD_EXIT` carry a fixed body timestamp in addition to the optional
sample-ID trailer timestamp. The kernel obtains them with independent clock
reads, so td-profiler orders task events by the fixed body field and does not
invent an equality requirement between the two. Both reads use the event's
monotonic clock and the trailer is populated first, so a body timestamp which
precedes its trailer remains a corrupt record.
Equal-time records on different CPUs which would impose conflicting state on
one task mark that task interval ambiguous; CPU-number order is serialization,
not invented causality. This includes one state mutation concurrent with a
sample on another CPU, not only two competing mutations.
Loss or corruption at a fence timestamp invalidates every sample at that
timestamp before CPU-number ordering and remains in force afterward until an
unambiguous later exec.

Collection from outside application jails is deliberate. It requires no jail
API or relaxation: an application neither opens the events nor reads another
process's profile through td-profiler. The collector uses `perf_event_open`,
read-only startup `/proc` metadata, and memory-mapped perf ring buffers. It
does not use ptrace, BPF, a kernel module, shell, or an external library.
One receive-only netlink socket observes kernel CPU notifications; it has
no request, control, descriptor-transfer or profile-export operation.

Both perf events pin the same non-sample trailer fields:
`PERF_SAMPLE_IDENTIFIER`, `TID`, `TIME`, and `CPU`. The sample event additionally
requests `IP` and `CALLCHAIN`, which affect only `PERF_RECORD_SAMPLE`. The
identifier and fixed trailer subset make records from the shared ring
unambiguous without guessing which event emitted them.

After the first drain the collector waits in `poll(2)` for the topology
socket or any shared ring's metadata descriptor. Both events request
byte-based wakeups at 16 KiB in the 256 KiB ring, including redirected
samples. The low-volume timeout is at most 250 ms, shortened to the
remaining capture time rounded up to milliseconds. When rotation has
to wait for a prior report after the deadline or raw limit, the timeout
is 10 ms. Readiness, timeout and interruption all lead back through the
topology check before draining. A failed wait or exceptional descriptor
invalidates coverage and ends observation like a topology failure.

The standard kernel enables upstream SMP and CPU hotplug, with 256 possible
CPUs matching td-vm's allocation ceiling. CPU topology is not immutable.
The collector subscribes to kernel `NETLINK_KOBJECT_UEVENT` group 1 before
reading the CPU mask or constructing the startup baseline. It keeps that
descriptor after dropping credentials. Only multicast datagrams with the
kernel's port ID zero are parsed. Datagram truncation, receive errors including
`ENOBUFS`, malformed identities, sequence discontinuities, or exhausting the
bounded drain all invalidate the observation. Unrelated kernel events advance
the sequence; every CPU-subsystem event invalidates it. Global sequence gaps
can reflect unrelated namespace-filtered events as well as loss, so this is
deliberately conservative. The receiver never enables `NETLINK_NO_ENOBUFS`.
Each drain consumes at most 256 datagrams with one reusable 4096-byte buffer.
Startup drains bracket the online-mask/perf/baseline setup; a CPU event in
that interval retries the entire setup, even if the final mask is unchanged.

The daemon recovers or
reclaims old capture directories before collection, then starts the privileged
observation sequence. A persistent owner file and its kernel-held exclusive
lock serialize collectors for the entire daemon lifetime; partial-directory
names are recovery evidence, not the singleton mechanism. It builds the
immutable object inventory in §4, reads the
online CPU mask, and opens disabled metadata and CPU-clock events for exactly
that set. It redirects each sample event into its CPU's metadata ring, enables
metadata, then synthesizes the already-running task and mapping state from
`/proc`.

Each synthetic task snapshot has a before-read monotonic fence and the task's
kernel start time. Real metadata at or after that fence is applied over the
snapshot in the merge order above. Repeated mapping records are idempotent; an
exec record clears the generation and its following mapping records rebuild it.
Synthetic task and mapping records form a baseline layer before any real
record with the exact same timestamp; real records still merge by time, CPU,
and ring sequence. This explicit layer keeps the at-or-after-fence rule true
on a nanosecond timestamp tie.
Before enabling sampling, the daemon drains every perf ring through an end
fence and rereads the online mask. A topology disagreement or any startup ring
loss invalidates the entire baseline, closes every event, and retries the whole
sequence without publishing a sample. Three failed attempts exit nonzero so
`td-svc` applies its ordinary failure backoff. A vanished task, changed start
time, inconsistent map read, or exec ambiguity invalidates only that task's
baseline and is recorded rather than guessed.

Later mapping records are attributed by MMAP2 device and inode against the
startup inventory; no untrusted path or build ID selects an object. Because
post-startup attribution does not need cross-uid `/proc/PID/maps`, the daemon
permanently drops supplementary groups, gid, and uid to the dedicated
`profiler` account before enabling and consuming samples. After the drop it
reads indexed runtime/debug store objects and writes only beneath its capture
root. The process proves `/proc/self/task` contains exactly its leader
immediately before the raw credential syscalls, because those syscalls are
thread-local. Event file descriptors are never accepted from clients, and there is no
control socket in the first version. The `UNSAFE.md` roster and confinement
tests pin every syscall and path class used for event setup, rings, files, and
the credential drop.

A failed CPU event, malformed ring record, lost-record counter, permission
failure, or symbol mismatch is durable output, not a reason to invent data or
silently omit a CPU. Well-formed perf metadata kinds which do not mutate the
modeled process state, including throttle/unthrottle and future kinds, remain
known raw evidence and increment a separate ignored-record count; they do not
poison task baselines.

Startup inventory and later analysis have aggregate bounds, not merely
per-record limits. The first version accepts at most 65,536 tasks and 262,144
current mappings, reads at most eight MiB from one `/proc/PID/maps` file, and
caps compact carry-forward at 16 MiB. A raw stream is capped at 64 MiB and
524,288 decoded events. The collector reserves the last 64 KiB and two decoded
event slots for a disable-loss fence and bounded terminal diagnostic, and
reserves the complete
16-MiB/327,680-record carry ceiling until the prior worker returns its actual
state. One capture's decoded roster
holds at most 128 MiB without retaining a second raw-file copy; the continuous
pipeline has at most one active roster and one processing roster, for a
256-MiB aggregate roster ceiling. Time-indexed analysis of the processing
capture may add at most 128 MiB, including event-order and cross-CPU ambiguity
indexes and each distinct retained stack once rather than every matching
sample. Report/symbol materialization has a separate 128 MiB peak expansion
budget for retained ordering/aggregate state, the frame dictionary, one
transient resolved stack, and bounded serialization of one frame. The
dictionary retains each distinct complete frame encoding once and releases
its reservation before hotspot, line, and manifest publication.
The object
inventory and the LRU set of parsed symbol and line tables each have independent
128-MiB heap ceilings. Loading one cold companion has its own 128-MiB transient
ceiling before the retained LRU is evicted back below its ceiling, so the
combined cold-load peak is 256 MiB and the cache remains effective. The object
inventory also caps the aggregate program-segment roster at one million entries.
Deployment identity metadata is JSON-expanded
and bounded before collection, and the supported CPU roster is capped at
4,096 so the pending manifest fits its reservation. Crossing a bound fails the
startup attempt or capture explicitly. A carry-forward overflow preserves the
current report, records the omitted baseline, and makes following samples
explicitly unresolved. Reaching the normal raw budget instead writes one loss
record from reserved space. If the prior processing worker is still live, the
collector keeps draining and discarding full rings until it finishes; the loss
record makes that interval explicit. The collector then disables sampling and
rotates.
At rotation sampling is re-enabled for the next capture before raw
serialization or state analysis begins. One bounded processing worker writes,
analyzes, reports, fsyncs, and publishes the prior capture behind the next live
capture. Analysis drops its in-memory raw-event roster before report
materialization. The collector keeps draining the active capture until the
prior worker finishes, so processing latency cannot create an unsampled
interval or an unbounded worker backlog.

The image pins `kernel.perf_event_paranoid` to at least 1, so the unprivileged
process cannot open another system-wide event. Each capture iteration drains
the notification stream before perf rings, including while a processing worker
is active. Rotation drains it again and rechecks the online mask before
enabling another capture. A CPU event, uncertain notification stream, or mask
disagreement closes the active capture with a global loss fence at its start,
no claimed coverage rows, and a terminal diagnostic. This invalidates all its
task baselines and does not fabricate an exact transition timestamp. Sampling
stays disabled while the affected report is published, then the process exits
nonzero. The existing `restart=on-failure` service starts a fresh privileged
opener and rebuilds the complete baseline for the current online set. No
collector regains credentials, retains a privileged worker, or silently drops
a failed CPU. Repeated topology churn uses the supervisor's failure backoff.

Kernel notifications are asynchronous and contain no transition timestamp.
Capture coverage measures the enabled interval of its configured perf events;
it is not a certificate that the system-wide CPU mask was constant at every
instant. A late notification invalidates the active capture conservatively;
it cannot revise an already published capture or assign exact online/offline
intervals to it. Reports preserve the configured CPU roster and notification
loss explicitly. Exact hotplug timing is outside this measurement contract.
Sampling defaults to 99 Hz per online CPU. On the AMD ThinkPad T14s
Gen 4 type 21F9 it defaults to 19 Hz to reduce per-CPU timer interrupts.
The collector reads the vendor, product version and machine type from
sysfs at startup. Missing or unrecognized identities keep 99 Hz.
Both rates avoid exact multiples of common periodic work. The laptop
trades detail in short bursts for longer idle intervals. An explicit
`--rate-hz` overrides either default. The rate stays fixed for the
observation and every capture manifest records it and the CPU mask.

## 4. Address ownership and symbols

Every sample address is first normalized to an object-relative address using
the mapping records captured from perf. Mapping state is time-indexed by task
start time and exec generation: a later `exec`, replacement mapping, PID reuse,
or library relocation must not rewrite the meaning of an earlier sample.
Mapping replacement splits and preserves any unaffected prefix and suffix,
including their adjusted file offsets. A leader fork inherits the parent's
current mapping generation before child-specific records change it. Loss or a
corrupt event invalidates every live baseline, and an equal-time cross-CPU
state conflict invalidates samples at that timestamp and all later samples
until an unambiguous exec establishes a new image boundary.

The image contains a deterministic deployment object index listing exact
runtime and debug store paths plus the expected GNU build ID and provenance.
Its wire format begins with `td-profiler-objects-v1`, followed by strictly
byte-sorted tab-separated rows containing runtime path, debug path, the
40-character lowercase SHA-1 build ID, and nonempty provenance. Paths must be
normal absolute descendants of `/td/store`; rows containing parent traversal,
symlink leaves, duplicate order keys, or conflicting hard-link identities are
refused. Hard-linked aliases with identical identity metadata select the first
sorted path as their canonical report spelling.
The image build writes the index with `td-profiler index` over the whole
deployment root, after every source-built closure and application table
exists, and that walk is the deployment's companion coverage check. The
selector and deployment initramfs cpios are not walked. Their ELFs are
copies of store runtimes the root carries, except the selector-only
td-kexec, which no walk checks, and the device firmware's, run by a device. The walk excludes only the `glibc-x86-64`
and `gcc-runtime` store items (§2), the `device-firmware` store item, whose
ELFs run on a device's own processor, and the package and runtime roots the
application registry's catalog policy marks foreign and none marks
source. Symlinks are not followed, and a `lib/debug` tree holds
companions: only a file named `*.debug` there is read, as a companion.
Every other ELF executable or shared object (ET_EXEC or ET_DYN) is a
runtime. Its companion is the `.debug` file at the mirrored path below its
store item's `lib/debug`, or failing that the first companion, in path
order, with the same build ID; a companion from another store
item is recorded as `debug-store-item`. Among other refusals, an ELF that
is not little-endian ELF64 x86-64, a runtime outside `/td/store`, one
without a build ID or a build-ID-matched companion, or one whose
companion's build ID disagrees fails the index, and with it the image
build.
During privileged startup the daemon stats those exact paths through the outer
mount and builds a same-boot device/inode inventory. MMAP2 records request
device, inode, and inode generation rather than their build-ID union. Only a
device/inode match against this inventory can attribute a store object. The
index generation is zero because `stat(2)` cannot supply one; a sampled
nonzero generation therefore uses the same-device/inode zero-generation key as
an explicit fallback. The immutable EROFS
deployment does not reuse an inode during that boot. The image and daemon both
assert that the indexed store is on the deployment's read-only EROFS mount;
collection refuses store attribution if that check fails. The path string
reported by a task is display-only: it is never resolved against the outer
root, because `/app/X` or `/usr/X` can name different bytes inside an
application mount namespace.
The selected `/td/store` mount is the last visible mount at that exact stacked
mount point, and any nested mount below it disables attribution; a hidden or
writable subtree cannot inherit the EROFS claim.

After identity selects an exact runtime object, its build ID is checked against
the index and companion before symbols are used. A build ID never selects or
authenticates an object. Function names come from the full symbol table; source
file and line come from a remapped line program only when the indexed
companion carries one. Shipped companions do not (§2): each frame states
`line_resolved` false, and the first lookup in an object per report records
the bounded symbolization diagnostic `read indexed debug lines <companion>:
debug companion has no .debug_line section`. The report
retains the runtime store path, object-relative address, device/inode identity,
and build ID even when a friendly name was found, so resolution can be audited
and improved without collecting the workload again. The provenance token
`assembly-boundary=1` carries the split output's conservative exception marker.
A mapped callchain is reported complete only when every frame resolves and no
resolved object carries the assembly token; missing symbol coverage is
unresolved and that token makes the stack explicitly truncated. Line
resolution never decides completeness or discards a function-resolved frame.
An address in a symbol-table hole remains unresolved rather than receiving a
hexadecimal pseudo-function. A zero-sized symbol covers its exact address only.
Hotspots aggregate resolved instructions by process image, object, and
function start address; unresolved rows set `resolved` false, leave the
function bytes empty, and retain their instruction address. Instruction
addresses remain in the structured stack evidence and do not split one
resolved function into many hotspots. Recursive equal frames remain distinct
after the one kernel-repeated leaf IP is removed.

When an indexed companion carries a line program, as one from an image
built before §2 dropped them can under offline regeneration, line lookup
parses bounded DWARF version 2 through 5 line programs from the
exact indexed companion. It reports remapped source-path bytes, line, column,
and discriminator over the line program's half-open address ranges. A malformed
or unsupported line table is a bounded symbolization diagnostic, but it does
not discard an independently verified function symbol. Every structured frame
therefore states `line_resolved`; missing line coverage has null numeric fields
and empty source-path bytes rather than a guessed neighboring row.
Indexed runtime objects are little-endian ELF64 x86-64, so version 2 through 4
line programs use eight-byte addresses; version 5 also carries and validates
its explicit address and segment sizes.
`lines.jsonl` mirrors the leaf-instruction semantics of `hotspots.jsonl`. It
aggregates by process image, object, function start, and source location when a
line resolves. An unresolved line retains the exact object address so distinct
unknown instructions are not silently merged. Its resolved and unresolved
sample totals in the manifest count sampled leaf frames, not every caller in a
callchain.

One ordinary object accepts at most 32 MiB of `.debug_line`, 32 MiB for either
external line-string section, one million retained line ranges, and 4,096 bytes
in one reported source path. A line program over a ceiling fails line
attribution explicitly while function symbols remain available. One unit may
declare at most 200,000 combined transient file/directory entries. The
section byte ceiling bounds the reader's aggregate work across units. The
section-name roster, symbol state, raw line-parser inputs, and all transient
and retained line-parser heap state share the 128-MiB object-load ceiling. Unit rosters are released between
units, and duplicate temporary source paths are released after interning, so
this is a peak rather than a lifetime-allocation counter. Cached parsed objects
share the independently stated 128-MiB LRU ceiling. Crossing either fails line
attribution explicitly rather than allocating beyond it.

The symbolizer never opens a path through a sampled process's mutable root as
trusted metadata. Store paths are immutable. The first version never copies a
non-store mapping into a capture; it labels the captured display path and
identity and leaves the object unresolved. Anonymous and JIT mappings are
identified as such rather than assigned a neighboring symbol.

## 5. Capture files

Captures live under `/var/lib/td-profiler/captures`. At rotation the collector
hands its bounded in-memory roster to the processing worker and immediately
returns to draining. The worker writes a new directory with a `.partial`
suffix and fsyncs that parent-directory entry. No reader treats `.partial` or
`.quarantine` as a completed report. The trusted evidence wait inventories the
newest well-formed current-boot partial solely for a qualified timeout
diagnostic; a malformed partial remains a structural diagnostic and takes
priority over that unpublished-candidate context.
Publication writes and fsyncs every file including the manifest, fsyncs the
partial directory, atomically renames it, and then fsyncs the parent `captures`
directory. A completed capture contains:

```text
manifest.json       schema, deployment, interval, rate, CPUs, loss, errors
overview.jsonl      bounded first-look process, stack, function, line, quality rows
processes.jsonl     one process/image generation and its accounted samples
hotspots.jsonl      sorted process/object/function aggregates
lines.jsonl         sorted process/object/function/source-line aggregates
stacks.jsonl        sorted stack aggregates with state, reason, and count
frames.jsonl        numbered distinct frame records referenced by stacks
stacks.folded       deterministic folded stacks with integer sample counts
samples.bin         versioned raw records needed for re-symbolization
```

The processing worker serializes and fsyncs the raw stream, fsyncs the partial
directory so the raw filename is durable, writes and similarly publishes the
pending manifest, and only then performs analysis, derived writes, and the
atomic rename while the next capture is live. An analyzed pending update is
written and fsynced under a sibling name before atomic replacement, so failure
cannot truncate the raw-only recovery metadata. A failed replacement removes
that sibling before failure publication; if cleanup itself fails, the capture
remains partial rather than exceeding the metadata allowance. If analysis or
derived generation fails, it still publishes `samples.bin` with a bounded
`report-error.txt` marker. The pending manifest and failure marker share a
one-MiB metadata allowance, while all other original derived output shares the
remaining 127 MiB. Such a capture intentionally need not contain all derived
summary files or a complete derived manifest: its canonical incomplete
manifest preserves the metadata needed by `td-profiler report`. Raw evidence
is preferable to deleting the only record of the failure, and the report can
be regenerated offline.

`stacks.jsonl` is the structured source for per-stack state. Its `frame_ids`
array retains leaf-to-root order and recursive duplicates. Each ID refers to
the one-based line in `frames.jsonl`, whose row contains `schema`, `id`, and
the complete `frame` object. IDs are assigned on first encounter in the
canonically sorted stack traversal, so the dictionary is deterministic. Only
byte-identical complete frame encodings share an ID: addresses, mapping
identity, raw path bytes, symbol attribution and source location all remain
part of that identity. Stacks therefore share repeated caller metadata without
discarding samples, shortening callchains, or weakening either output budget.
The folded form prepends one reserved synthetic frame such as
`[td:truncated:foreign-no-frame-pointer]`; escaping rules prevent a program
symbol from entering the `[td:*]` namespace. Lost records which produced no
stack appear in manifest counters rather than as fabricated folded samples.

JSON uses UTF-8, integer nanoseconds and counts, fixed field order, and one
object per line where applicable. Summaries sort by descending sample count,
then stable identity fields. In the complete JSONL reports, a path or name has
a human-readable string field only when its bytes are valid UTF-8 and always
has a lowercase hexadecimal `*_bytes` field; consumers use the latter as
identity. Invalid bytes are never placed in a JSON string or replaced. The
binary stream has an explicit magic, endian marker, schema version, record
lengths, and reserved fields that must be zero. Unknown raw-schema record
kinds are skipped by length and reported; well-formed unmodeled kernel perf
kinds use the known ignored-event record. Report schema 2 replaces schema 1's
inline stack `frames` array with `frame_ids` and `frames.jsonl`. Other reports
retain their fields with the new schema number. The raw schema is unchanged;
offline regeneration accepts canonical schema 1 or 2 manifests and publishes
schema 2 reports in the separate regenerated directory. New collection and
boot evidence require the new dictionary; there is no inline-writer fallback.

`overview.jsonl` is the bounded entry point for an authorized human or agent
which should not have to ingest a report near the complete derived-output
ceiling merely to decide where to look. It contains at most the first 32 rows
from each already sorted process, call-stack, function-hotspot, and source-line
report, with a one-based rank and integer millionths of all captured samples.
Rows are grouped in that order. A call-stack row includes its process/image and
thread identity, attribution state and nonempty reason when incomplete, sampled
user-frame count, and the exact `stacks.folded` stack encoding without its
sample-count suffix. The synthetic incomplete-state marker is not included in
the user-frame count. Its reason must exactly match the escaped reason in that
marker. The encoding is retained only through its root-side first 1,024 bytes
and carries its full encoded length and a truncation flag. The stack rank is
also the one-based line number in the canonically sorted `stacks.jsonl` and
`stacks.folded` files, so a reader which needs the omitted leaf-side bytes can
open that one complete row without an ambiguous identity join. The separately
ranked hotspot and source-line rows provide the first-look leaf attribution;
the complete stack files remain the sources of truth.

Each overview name `N` has a lowercase hexadecimal `N_bytes_prefix` of at most
1,024 bytes, its exact `N_bytes_length`, and an `N_truncated` boolean. An
untruncated valid UTF-8 value also has the JSON-escaped `N` field; the complete
report's corresponding `N_bytes`, where present, remains the exact identity.
The entire overview is independently capped at two MiB as well as charged to
the complete report allowance. A regression renders the maximum current row
roster with the maximum-expansion field contents, so adding fields cannot
silently turn this convenience-file limit into complete report failure. A
final capture row records the complete row counts, the per-kind display limit,
loss, corruption and omitted-diagnostic counts, and sample-weighted complete,
truncated, unresolved, line-resolved, and line-unresolved totals. Evidence
requires displayed stack-state sums to equal those totals when all stacks fit,
or not exceed them when only the top 32 are present. Thus a reader can judge
prominence, caller context, and attribution quality before opening the complete
JSONL files. The overview is derived from the same in-memory aggregates while
their canonical ordering is being written; it is not a second analysis or an
independent source of truth. Its fixed 129-row ceiling remains part of report
schema 2, and offline regeneration produces it under the same publication
boundary.

The version-one task body records a `u32` identity tag (`0` unknown, `1`
`/proc` start ticks, `2` perf fork time), a zero `u32`, its `u64` value, the
`u64` exec generation, and the bounded byte name. Unknown identity requires a
zero value. This same form represents startup tasks and compact carry-forward,
so PID reuse and exec generations survive rotation without replaying history.

`manifest.json` records at least:

- schema version and profiler build store path;
- deployment identity and boot ID;
- monotonic start/end and wall-clock display time;
- configured and effective sample rates, aggregate coverage duration, and the
  CPUs covered;
- sample, task, mapping, context-switch, lost, corrupt, ignored-perf,
  omitted-diagnostic, unresolved-stack, line-resolved-sample, and
  line-unresolved-sample counts;
- sample-weighted complete-stack, truncated-stack, and unresolved-stack
  counts, whose sum is the captured sample count;
- every collection error with its CPU and monotonic time range, and every
  symbolization error with explicit null CPU/time fields;
- runtime/debug build identities and store paths used by the report.

The object list contains only identities actually resolved in that report.
Contextual and symbol diagnostics have fixed row ceilings; omitted rows are
reported by count instead of making raw analysis fail or letting a long-lived
daemon accumulate errors from every earlier capture.

The configured rate is the per-CPU frequency target passed to the kernel. The
effective rate is reported as integer millihertz: captured sample count times
`10^12`, divided by the sum of monotonic coverage nanoseconds over enabled
CPUs. Zero coverage is `null`, never a fabricated configured value.
Offline regeneration preserves the recorded coverage duration but recomputes
the effective rate from the raw stream's regenerated sample count.

The raw records are the durable evidence. Summary generation is deterministic
for an identical raw stream and symbol closure, but captures of a live system
are observations and are not reproducible recipe outputs. No profile is ever
an undeclared build input. An optimization based on a capture is reviewed as a
source or recipe change; profile-guided optimization would need a separately
declared, pinned input policy before it could enter the artifact graph.

`td-profiler report ABSOLUTE-CAPTURE` never rewrites a published report in place. It
builds all derived files and a manifest against the requested object index in
`CAPTURE/regenerated.partial`, fsyncs them, and renames that directory to
`CAPTURE/regenerated` as the single publication boundary. A persistent regular
lock file records the boot, PID, and kernel process start time for diagnosis;
the kernel-held exclusive lock, rather than that text, serializes writers and
is released on process death. The next holder removes an abandoned partial.
Every ordinary error removes its own partial and releases the lock before
returning. The original report and raw evidence remain unchanged; a second
regenerated report is refused. The new manifest preserves capture metadata,
identifies `../samples.bin` as its evidence, and replaces every derived count,
object, provenance, and diagnostic field consistently.
The command is a maintenance write and therefore runs as the `profiler`
identity (or root); read-only `profiler-read` analysts consume the already
published JSON, folded stacks, and raw file without invoking regeneration.

## 6. Retention and confidentiality

Capture contents expose workload shape, executable names, and code addresses.
The capture root and each capture directory are owned by
`profiler:profiler-read`, mode `02750`; files are `0640`. Setgid inheritance
keeps every file in `profiler-read` even after the daemon drops all
supplementary groups. No interactive account joins that group by default. A
local human or AI analysis process receives read-only membership through the
system's explicit account configuration, not through this daemon. The boot path
provisions the capture root; the collector validates its exact type, owner,
group, and mode before opening perf and never creates a root-owned substitute.
Captures are not placed in service logs or sent over the network; td-profiler
does not upload, serve, or redact them.

The daemon rotates fixed-duration captures and enforces both a byte ceiling
and a count ceiling across completed, partial, and quarantine directories.
Before starting a capture it reserves that capture's compiled maximum size,
pruning the oldest reclaimable entry by descriptor-verified modification time
but never the sole completed capture. Every retained completed capture without
a published regenerated report is charged its actual bytes plus the unused
part of the independently bounded regeneration slice. An in-progress capture
is charged the greater of its actual bytes and the complete capture maximum.
Pruning and offline report startup serialize on one persistent capture-root
retention lock. The report command takes it before reading the capture,
installing its kernel-held per-capture lock, or rechecking the aggregate
reservation, then releases the root lock before expensive analysis. Pruning
probes the per-capture lock and charges an active regeneration as one complete
capture maximum without traversing its changing files. After publishing one
capture, the processing worker protects that just-published name while it
prunes and reserves the complete maximum for the active in-memory capture. The
collector drains that active capture while waiting. After the reservation is
confirmed, its next processing worker creates the partial directory without
blocking the ring-drain thread. Thus the allowance remains
real while the daemon and offline analysis run concurrently, rather than
becoming an eventual ceiling enforced only at the next rotation. The complete
capture reservation includes the raw stream, the original 128-MiB report slice,
and one regenerated report slice, for 320 MiB. With the two-GiB aggregate
ceiling and that active-capture reservation, the 128-MiB regeneration floor
limits otherwise-empty completed captures to 13; when entries consume their
complete maximum, only five additional partial/quarantine entries fit beside
the required completed-report reservation. The 24-entry count ceiling is
therefore a secondary guard rather than a promised history depth. Boot UUID
lexical order cannot stand in for chronology, and malformed partials which
became quarantines are eventually reclaimed under the same count and byte
policy. Rotation first
disables each CPU's sample event, then records its monotonic coverage end,
snapshots every ring head after disable, and drains through those heads before
publishing. It then records the next capture's per-CPU coverage start
immediately before re-enable, before analyzing or writing the capture that just
closed. The collector drains intervening events while bounded analysis derives
the compact mapping state carried into that next capture. The only ordinary
rotation gap is therefore the explicit disable/re-enable ioctl boundary, not
report generation or retention. If disable fails, the error is durable and
that CPU's endpoint is the pre-disable-attempt fence; its final ring snapshot is
discarded and a global loss record at its prior consumed-head fence invalidates
subsequent attribution. The configured CPU roster remains distinct from the
coverage rows.

Carry-forward is a compact state snapshot, never accumulated history. For each
live process it contains one synthetic task record with the exact start-identity
kind and value, exec generation, name, and baseline-valid bit, followed by only
the process's current non-overlapping mappings. Exited leaders and superseded
mappings disappear. Replaying and compacting a snapshot is byte-for-byte stable,
so capture count cannot multiply retained task and mapping records.

The raw stream has its own byte budget below the reservation, and report files
have separately reserved worst-case budgets derived from bounded record counts
and field lengths. Reaching the raw budget rotates immediately instead of
waiting for the duration; no write may exceed its reserved portion. If a
single record cannot fit, the daemon records an oversize/lost count, closes the
capture, and starts a new one rather than overrunning `/var`.

The atomic partial-directory name encodes validated boot ID, PID, kernel start
time, and sequence before any contents are created. At startup the daemon
quarantines a partial when those fields prove that the recorded boot differs,
or that PID/start-time no longer names a live process, preserving any raw file
written before a crash. The lifetime kernel lock makes a second daemon refuse
to start even before either creates a capture. A malformed name is also renamed
with a `.quarantine` suffix; readers ignore both suffixes. Partial and quarantine
directories count toward the byte ceiling. A quarantined tree is reclaimed by
descriptor-relative traversal which refuses mount crossings and unlinks
symlinks rather than following them, then fsyncs the capture root. Failure to
validate or reclaim it stops new collection before the filesystem is filled
and emits its exact path in a console/service diagnostic. Exact defaults belong
beside the implementation and are pinned by tests. `/var` is persistent, so
completed captures survive reboot and deployment rollback; their manifests
identify the deployment that produced them.

## 7. Coverage boundaries

Frame-pointer call chains are the fast, always-on path for source-built td
user mode. Coverage degrades explicitly:

- a marked foreign payload may lack frame pointers or debug information;
- a Flathub application or runtime td-app fetches when the owner installs it
  (`applications/updates.md#flathub-applications`) lives in its
  account's cache or the runtime store, not the image, so the object
  index has no row for it and the registry's root policy names its
  runtime ref without an image root;
- reviewed hand-written assembly may not preserve a frame chain;
- td-built companions carry no line program, so source lines are unavailable
  while function symbols resolve;
- Debian glibc and libgcc have no td companions and no frame-pointer guarantee;
- the upstream Rust toolchain's objects have no companions, and the prebuilt
  standard library Rust outputs link has incomplete frame pointers;
- an anonymous/JIT mapping may have no stable object;
- a deleted or replaced non-store mapping may be unavailable at report time;
- kernel permission or ring loss may remove records.

The leaf instruction pointer is still attributed when possible. Each stack
records whether it is complete, truncated, unresolved, or lost, with a reason.
DWARF stack unwinding is not performed in the sampling path. Adding it later
must remain bounded, run outside the sampled process, and preserve the raw
addresses so a bad unwind cannot destroy evidence.

The phrase "every process" therefore means every user task observable by the
outer system-wide perf boundary, with coverage and loss stated. It does not
mean every instruction is traced or that foreign bytes acquire metadata td
did not build.

## 8. Landing sequence and acceptance

The implementation lands in three independently green increments after this
design:

1. Apply the target-wide frame-pointer and deterministic debug-companion policy
   to every shipped source-built user-mode build path. Tests pin flags, path
   remaps, GNU build IDs, companion layout and pair verification, assembly
   exceptions, and double-build identity. A literal debug-size ceiling is
   reviewed outside the measuring code, and the shipped image reports
   against it.
2. Add the dependency-free `td-profiler` collector and offline report command.
   Amend `UNSAFE.md`, confine the syscall roster, and register the standalone
   lock and affected checks. Unit tests cover CPU-set parsing, perf record
   decoding, startup fences, cross-CPU ordering, mapping generations, loss
   propagation, raw format compatibility, symbol aggregation, and hostile
   lengths without requiring host perf permission.
3. Add the recipe, kernel requirements, dedicated account, service, persistent
   capture directory, rotation policy, deployment object index, and boot/image
   assertions. Account-roster tests pin `profiler`, the members-capable
   `profiler-read` group, setgid directory modes, and the
   `perf_event_paranoid` value. They also pin SMP and CPU-hotplug support,
   exercise one- and two-CPU boots and a real CPU offline/online transition,
   require collector restart and capture loss evidence, prove the indexed store is the read-only EROFS
   deployment mount, and prove indexed companions remain readable after the
   credential drop. Tests distinguish whole-baseline startup loss from a
   per-task snapshot failure and pin the three-attempt nonzero failure path.
   The system test proves the daemon produces a complete manifest and
   AI-readable summaries for a known CPU workload. On the exact VM autotest
   kernel token, the trusted evidence process may spend each bounded wait
   iteration in a no-inline named function, alternating equal work and rest
   slices until the report is published or the token-only 900-second ceiling
   expires. Ordinary evidence retains a 300-second image wait and does not run
   the synthetic workload. The proof reads the persisted `lines.jsonl` and
   emits a distinct host marker only after a row attributes samples to that
   function's symbol and states its source line unresolved (`line_resolved`
   false, a null line): companions carry no line program, so a resolved
   location there would be fabricated. Rejected completed captures are
   immutable and scanned only once. Normal boots do not run the synthetic
   workload and retain the generic complete-capture evidence path. Both
   evidence paths require zero lost and corrupt perf records, zero omitted
   diagnostics, and no analysis diagnostics. Fully recorded, bounded
   symbolization diagnostics, each object's unavailable-line diagnostic
   among them, remain report data rather than invalidating an otherwise
   complete capture; the td-vmm path independently requires the exact named
   function attribution it exists to prove. The host recognizes that result
   as the exact
   `profiler-evidence: TD-PROFILER-ATTRIBUTION-OK` console line emitted through
   td-svc's service-name prefix, a kernel record on its end aside, not as an
   unframed marker substring. A host
   where collection cannot be exercised instead requires a precise
   unsupported-permission diagnostic.

The source-line reporting increment added a dependency-free bounded DWARF
reader, deterministic `lines.jsonl`, and the same source location on
structured frames, without changing the sampling or raw-capture schema.
Companions have since dropped their line programs (§2). The reader and report
schema remain: shipped frames report their lines unresolved, and a capture
regenerated offline against an index whose companions do carry line programs
still gains line attribution.

A release is conforming only when the built kernel exposes the required perf
event ABI, the collector remains outside jails, every shipped source-built
user-mode ELF has a verified companion, capture loss is visible, and the image
contains no profiler control socket, uploader, inherited socket descriptor,
or automatic export path. Its only socket is the internally created,
receive-only kernel notification endpoint described above. An explicitly authorized reader remains
responsible for what it does with the files it can read.
