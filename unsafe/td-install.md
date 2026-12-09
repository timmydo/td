# `td-install` — publishing through a loop over the claim

One surface record of `UNSAFE.md`, which holds the rule and the
roster; read it first.

`loop_sys.rs` carries exactly one x86-64 Linux syscall instruction, in a
private `syscall3` under the crate's one function-scoped allowance: `ioctl`
(16), with exactly two value-pinned requests. `LOOP_CTL_GET_FREE` (0x4c82)
on `/dev/loop-control` returns the index of an unbound loop device, adding
one if none is free. `LOOP_CONFIGURE` (0x4c0a) on that device binds a
backing file at an offset and size limit in one call. The two wrappers
borrow live `File`s and take typed values: `configure` accepts the loop
device, the backing file, an offset, a length and a block size, never
bytes, a raw descriptor, a request or a flags word. `loop_device.rs` is
their only caller.

The installer needs them because publication must reach a volume it has
just written while it still holds the whole-disk claim (`td-install/DESIGN.md`
"Publishing through a loop over the claim"). That claim is an `O_EXCL`
block-device open, which refuses a mount of any partition of the disk, and
the kernel's partition table may still describe the disk as it was. A loop
over the volume's byte range, backed by the claim's own open file, is a
device a mount can take without releasing the claim or naming the disk by
path. The loop holds its own reference to that file, so the claim lasts until
the loop clears.

`LOOP_CONFIGURE` rather than `LOOP_SET_FD`, which td-init's read-only
`losetup` uses: an offset needs `struct loop_info64` either way, and
`LOOP_SET_FD` followed by `LOOP_SET_STATUS64` would expose the whole disk
at offset zero, writable, between the two calls. So this surface lays out a
304-byte `struct loop_config`, the risk td-init declined. `loop_sys.rs`
alone knows the layout. It writes five fields — the backing descriptor
taken from the borrowed file, the block size, `lo_offset`, `lo_sizelimit`
and `lo_flags` fixed to `LO_FLAGS_AUTOCLEAR` — and leaves every other byte
zero, so the loop is neither read-only nor partition-scanned nor direct-I/O.
A unit test compares the bytes with the layout `linux/loop.h` gives, written
out independently; that test, not the read-back below, is the evidence for
the layout, since a misplaced block size can be masked by the kernel
defaulting to the backing device's.

After binding, `loop_device.rs` reads the kernel's own account back by the
device number of the opened node: major 7, then `loop/offset`,
`loop/sizelimit`, `loop/autoclear`, `loop/partscan`, `loop/dio`, `ro`,
`size` and `queue/logical_block_size` under `/sys/dev/block/7:MINOR`, and
the file `loop/backing_file` names, which must be the backing file by
device number (or inode, for a regular file). It refuses any mismatch. The
node is opened read-write for `LOOP_CONFIGURE`, since a loop configured
through a read-only open is read-only, then held through a read-only
descriptor of the same device number opened before the writer closes: the
pinned kernel lacks `CONFIG_BLK_DEV_WRITE_MOUNTED`, so a mount of a
device another descriptor holds open for writing fails with EBUSY. After
publication the formatter closes that descriptor and requires
`/sys/dev/block/7:MINOR/loop` gone within a second before it syncs and
reports, so no loop outlives a reported success.

`LOOP_CLR_FD` is deliberately absent: the loop clears itself when its last
opener closes. `LOOP_CTL_REMOVE`, `LOOP_SET_STATUS64`, `LOOP_CHANGE_FD`
and every other request are absent. A free index is a hint rather than a
reservation: another process binding or mounting it first makes the
read-write open or `LOOP_CONFIGURE` fail with EBUSY, and binding is tried
at most four times, each with a fresh index.

The crate root denies unsafe code and the library root forbids it. The
binary also links td-protector, td-luks, td-tpm and td-json for the
device-bound service's TPM probe and formatting; each forbids unsafe
code and adds no syscall, the TPM being td-tpm's safe file I/O on
`/dev/tpmrm0` and the recovery key and protector secret td-protector's
read of `/dev/random`.
Device-bound formatting hands key material to td-luks through
td-protector's runner, whose std pipes and child processes add no
syscall surface either. The
`asm!` block leaves out `options(nomem)` because the kernel reads the
configuration through the pointer. Confinement tests in `main.rs`, over
every file the binary compiles, pin: the keyword only in the one block and
the lint only in the crate deny and the one allowance; the allowance on the
private entry point; that entry point whole, from its attributes to its
last token, registers included; the syscall number, both request values,
the configuration length, every field offset and the flag, each declared
once and named only where counted; both wrappers whole, so the
configuration is built once from the wrapper's own arguments and nothing
alters it before the call; each wrapper
named, as a whole identifier, only at its definition, its one call in
`loop_device.rs` and its test; and `loop_device.rs` as the only module
naming the layer, through one plain import. Kernel tests issue both
requests on a regular file and require ENOTTY. Binding a real loop needs
privilege. The booted installation fixture validates this path and requires
the loop to clear after publication, including a reinstall after interruption.
On td-vmm it uses virtio optical and read-only raw media with 512-byte and
4Kn virtio targets, and SATA optical, read-only raw and USB media with
512-byte and 4Kn NVMe targets and 512-byte AHCI targets. On QEMU it uses
SATA optical and USB media with the same NVMe and AHCI targets. The
full-system diagnostic, whose guest
already holds a read-only root loop, runs the same fixture route.

Residuals. The claim's: a non-exclusive raw writer, or a privileged process
opening or detaching the loop device while it is bound, is not excluded.
A process that rebinds the same minor while the release is polled makes
it report the loop still bound, failing closed. A kernel booted with
`loop.max_part` forces partition scanning, which the read-back refuses;
td sets no such parameter. If
the kernel ever took the configuration without autoclear, a refusal would
leave the loop bound, holding the claim's file, until a privileged process
detached it; the read-back reports that case rather than hiding it. Any
further syscall, request, configured field or flag, caller, or allowance
amends this section and `td-install/DESIGN.md`.
