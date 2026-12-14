# Reencryption runtime oracle

`reencryption.rs` is a standalone host/PID-1 fixture, not a shipped tool.
It boots the td kernel and td-init with td-luks and the pinned cryptsetup
2.8.8 KERNEL_CAPI binary. Every mapping ioctl runs in the disposable guest;
the host creates an initramfs, an owned disk and a bounded td-vmm child
that boots the guest directly with `--acpi`, one vCPU, 512 MiB and the
disk as `--disk-rw` (td-vmm/DESIGN.md, "Direct boot").
There is no host block-device access or ambient cryptsetup substitution.

The guest's td-luks is the target recipe's static `bin/td-luks`, and the
oracle is `luks-reencryption` from the `vm-fixture-runners` recipe, built
static with td's target toolchain against the same td-luks source:

```text
target/release/td-recipe-eval build-run td-luks
target/release/td-recipe-eval build-run vm-fixture-runners
TMPDIR=WORKTREE/.td-build-cache/agent-scratch RUNNERS/bin/luks-reencryption MODE /absolute/path/to/td-vmm KERNEL TD_INIT CRYPTSETUP TD_LUKS/bin/td-luks NEW_OUTPUT_DIRECTORY
```

`TD_LUKS` and `RUNNERS` are those two outputs; no image or other recipe
consumes the runners. Paths must be absolute for td-vmm, kernel, td-init,
cryptsetup and td-luks. The oracle checks cryptsetup's exact banner.
Run once for each mode below, with a distinct nonexistent output directory.
A successful run retains `guest.log` and `volume.img`; the owned temporary
initramfs and working disk are removed. Each guest has a 600-second deadline.

| Mode | Evidence |
| --- | --- |
| `cutover` | Uses td-luks format, test, open and close with no guest cryptsetup invocation; both resilience modes preserve 32 MiB through complete rewriting, concurrent sector writes, and interruption/resume. Run with the realized AF_ALG-disabled kernel and target-built td-luks. |
| `smoke` | Partial stack setup and final teardown close without leaked helpers, while a foreign helper UUID survives. Both resilience modes reclaim an owned orphan temporary map, reencrypt 32 MiB, remove helper maps and preserve plaintext through both tools' open/close. |
| `prefixes` | td-luks opens and recovers all 92 supported stock write prefixes, completes each through its real resume command, and stock reopens the same 2 MiB plaintext. The 14 unsafe all-new profiles are excluded as in the offline tests. |
| `concurrent` | A separate writer writes, syncs and reads back distributed 4096-byte sectors during 32 MiB online reencryption. Both tools verify the final mixed plaintext pattern. |
| `interrupt` | The owner kills its td-luks child after observing a dirty hotzone and suspended helper, checks deferred temporary-map removal, closes the retained stack, then finishes with each tool. Both modes restore every byte of the 32 MiB plaintext. |
| `locks` | Simultaneous UUID and exclusive header ownership promptly refuses td-luks start/resume/open. The UUID lock alone excludes td-luks start (status 1) and stock resume (status 5), both promptly. Stock init-only takes the metadata lock instead and succeeds under the UUID lock alone; td-luks then resumes that stock initialization after release. |

The kernel profile, metadata profile, keys and cipher parameters are those
in DESIGN.md. `replay.rs` reconstructs the committed stock prefixes, whose
capture procedure and persistence boundary are recorded in
`reencrypt/README.md`. `metadata.rs` separately checks every constructed
start/hotzone/end metadata state with stock repair/resume.

The live interruption test is a process kill followed by explicit close,
not a power cut or proof that arbitrary blocked application I/O can be
released without rebooting. An interrupted retained stack may require
unmount/close or reboot before recovery. No mounted filesystem is involved.
Checksum recovery assumes atomic 4096-byte data writes, as the selector's
resilience choice requires. Journal recovery does not make that assumption.
The separate library fault-injection tests cover final-header persistence,
free-journal cleanup and restart ordering; the guest does not inject every
physical write, torn sector, device write-cache failure or ioctl failure.

The stock KERNEL_CAPI oracle modes retain the pre-cutover kernel because
that pinned cryptsetup requires AF_ALG. They establish interoperability;
`cutover` separately proves the replacement works on the new kernel.
