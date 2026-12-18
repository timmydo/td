# td-dmabuf-copy

td-compositor's copy helper: the process that reads a client's linear
dmabuf into a private snapshot, so that the compositor never maps client
memory. `applications/hardware-rendering.md`, "CPU composition of GPU
buffers", is the plan this crate implements; this document is its
contract. Its `unsafe` is recorded in `unsafe/td-dmabuf-copy.md`.

## Why a separate process

A mapping of a client dmabuf can fault with `SIGBUS`, and
`DMA_BUF_IOCTL_SYNC` waits without a bound for the client's GPU work,
including work the client submits after committing the buffer. Either
would stop the compositor, which is DRM master and hosts the trusted
path. In this process either ends or stalls one client's helper, which
the compositor bounds, kills and respawns.

## How it runs

The compositor spawns one helper per client with dmabuf surfaces, as the
compositor's own account, with a cleared environment, standard input a
Unix socket to the compositor, standard output `/dev/null` and standard
error the compositor's. With a render path argument it first opens
a private [Snapshotter](../td-gpu-linux/DESIGN.md#copy-helper). If
setup fails, install the CPU filter and refuse GPU requests.
The helper confines itself before receiving any request. It applies
no new privileges, then a seccomp allow-list (`filter.rs`) that
kills the process on any call outside it. Sharing the compositor's
account, that filter is its isolation: it has no network and no
filesystem call, and reaches only inherited, pre-opened or received files.

The allow-list is the loop's calls and the runtime's beneath them:
`write` (the reply), `close`, `lseek`, `pwrite64`, `munmap`,
`recvmsg`, `exit_group`; `brk`, `mremap` and `madvise` for glibc's
allocator; `rt_sigaction`, `rt_sigprocmask`, `rt_sigreturn` and
`sigaltstack` for std's `SIGBUS` handler, its alternate stack and glibc's
abort path.
The CPU helper admits `ioctl` only with `DMA_BUF_IOCTL_SYNC`, `fcntl` only with
`F_GETFD` (std's debug build asks it of each descriptor it closes), and
`mmap` only without `PROT_EXEC`; both words of a checked argument are
compared. The x86-64 architecture is required and the x32 numbering
refused. The filter does not confine `mmap` to reading: that the
dmabuf mapping is read-only is the source's, pinned by the confinement
test.

GPU helpers also allow clock reads and sleeps for fence polling and
the eight [render requests](../unsafe/td-dmabuf-copy.md) on the
pre-opened descriptor only. They exit after losing that file, before
another receive can install a different file at its number.

## The request

`wire.rs` is the one definition, mounted by path in td-compositor. A
request is a fixed 280-byte record — `MAGIC`, `GPU_MAGIC` or
`DIRECT_MAGIC` selecting CPU, packed GPU or direct GPU, width, height, offset,
stride, a count, and sixteen rectangles — sent with exactly two
descriptors, the dmabuf and the compositor's destination. The usual
destination is packed `width * 4` bytes a row, `width * height * 4` in
all, in a memfd sealed against shrinking and growing by the compositor.
The direct path instead receives a private PRIME export of exactly the
same packed size rounded up to whole 4096-byte pages. The
compositor sends the record in two halves, the dmabuf with the first and
the destination with the second; the helper fills one record across reads
and takes descriptors in the order they arrive. The reply is one byte:
zero for CPU success, six for GPU success, or a `Refusal` code.

For each request the helper measures both descriptors with `lseek`,
checks the request against them (`Request::check`: a non-zero size, a
stride no narrower than a row, every row inside the dmabuf, the
destination exactly packed, each rectangle non-empty and inside the
image). The CPU path maps the whole dmabuf `PROT_READ`/`MAP_SHARED`, issues
`DMA_BUF_IOCTL_SYNC` start for reading, copies each rectangle's rows into
the destination at their packed positions, and issues sync end. A
descriptor that is not a dma-buf maps but refuses the sync, so it is
refused as `Sync` before anything is copied. A record that does not
decode is refused as `Request`; one that carries more than two
descriptors, or whose control data was truncated, ends the helper, as a
peer that is not the compositor would. The compositor closing its end
ends the helper.

The GPU accepts one rectangle of at least 960,000 pixels in a frame
of 5 through 32 MiB packed size. Require word-aligned offset and stride,
axes up to 8192 pixels and a plane of at most 32 MiB in whole 4096-byte
pages. The lower limits keep small copies on the CPU based on T14s
measurements. The worker reads via PRIME on its own render file, starting
at the rectangle's origin with the original stride. It preserves all
four bytes per pixel. For a private repair the compositor first sends
a direct request with the completed front as read-only GPU input and
the spare as output. Both layouts use the packed frame pitch. The
subsequent client request overwrites any overlap in the spare.
For direct copies the GPU writes just the rectangle
at frame positions into the idle export and retires both imports before
replying. Otherwise write the packed rectangle starting at byte zero
of the full-sized memfd. A CPU retry always writes at frame
positions. A GPU failure ends the helper after a best-effort refusal.
Seven permits a CPU retry. Eight means the GPU
may still be reading and the client must disconnect without release.

What the helper cannot check is the compositor's obligation: that the
destination is sealed against resizing (its filter admits no `F_GET_SEALS`
to read them), and that the compositor reads it only by position, since
measuring with `lseek` moves both descriptors' shared file offsets. The
compositor meets both (`td-compositor/DESIGN.md`, "Private dmabuf
snapshots"), and bounds each request, killing and respawning a helper that
does not answer.

## Reading write-combined memory

A linear dmabuf is typically write-combined, so ordinary loads are
uncached and slow. The helper reads through raw pointers with SSE4.1
`movntdqa` streaming loads for each row's 16-byte-aligned middle and
byte loads for its ends, into a 16 KiB stack buffer, which it writes to
the destination with `pwrite`. It never forms a slice over the mapping,
because the client can still write that memory while it is read. A CPU
without SSE4.1 reads by byte.

## Testing

Host tests cover the request codec and checks, the filter (interpreted
over its own instructions: the roster admitted, other calls, other
`ioctl` requests, executable mappings, another architecture and the x32
numbering killed), the copy over a mapping of an ordinary file, streamed
and not, from an offset and padded stride, and the confinement contract.
The built helper is run as the compositor runs it: confined, it refuses a
record carrying no descriptors and ends cleanly when its socket closes.
Sending descriptors from a host test needs a `sendmsg` this crate does
not carry, so the descriptor path — the control-message parser, the
adoption, and every call after it under the filter — and the copy of a
real dma-buf, its sync and its bound run in the dmabuf boot check,
`native-boot-dmabuf`, whose client stalls a sync on an unsignalled vgem
fence to reach the bound (`applications/hardware-rendering.md`,
"Testing").

The CPU copy is one `pwrite` per row per 16 KiB and one mapping per
request: correctness first, measured with the rest of the path
(`applications/hardware-rendering.md`, "Measurement").
