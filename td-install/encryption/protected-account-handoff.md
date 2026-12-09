# Verified account handoff

One part of `td-install/ENCRYPTION.md`, which holds the scope, the
authentication and recovery policy and the index of parts; read it
first. A quoted section name in these parts names the part or section
that index lists.

One primary authentication unlocks storage and admits its account to one
fresh session. Every protected boot's selector writes an admission
record after its release, once its PCR 11 measurement of the selected
deployment has succeeded. The record is 46 bytes: `TDADMIT1` (8 bytes),
version 1 (1), the big-endian u32 UID the released token names (4), the
method (1: 0 for no admission, after a fido2-recovery or recovery-key
release and in every upgrade boot that runs the upgrade's plans from a
state before U5; 1 tpm-pin; 2 fido2-primary), and the selected
deployment's 32-byte manifest ID (32). td-kexec carries it beside the
key, on a second pipe, as a second archive member `td-admit-v1`, a
regular file of mode 0400 owned by root with exactly those bytes, under
the rules the key member has (`--fds-key-admit DIGEST KEY RECORD
CMDLINE`, the record written and its write end closed before td-kexec
starts). A protected boot whose selector carries no measurement policy,
and so makes no PCR 11 measurement, writes the record with method 0: it
admits nothing, though, as any valid record does, it marks the machine
protected. So does a protected boot whose measurement fails, a missing
or failing TPM or a readback after the extension that leaves PCR 11
uncertain: the selector says so on the consoles in a fixed line and
boots, since refusing would leave a FIDO2-primary machine without a
working TPM unbootable, and method 0 admits nothing. An unencrypted boot
still stops on a measurement failure. A device-bound boot whose selector
carries the policy, which only phase 1 writes (a cancelled or
interrupted upgrade, or U0's device-bound flow), treats a failure as a
protected boot does: the fixed line, then the boot, since its TPM may be
why the person chose the FIDO2 shape; it writes no record, as no
device-bound release does, so nothing is admitted. A device-bound
release writes none: a no-mains or cancelled upgrade boot is one.

The deployment initramfs never carries it to disk. `mount-root` handles
the key and leaves the record; the verb `td-boot admit /sysroot/run`,
which the deployment init runs right after it mounts the system's
`/run` tmpfs and before it unmounts sysfs (the console mirror reads
`/sys/class/tty/console/active`, so its lines reach the VT), inspects
the member as `mount-root` inspects the key, writes it to a fresh
root:root mode-0700 `/sysroot/run/td-admit` as `v1`, a single-link
root:root mode-0600 file created exclusively, and removes the member,
whether or not it passed, before it writes. A
failure writes no record and is no refusal: a lost record costs a login,
not a boot, so the init line is `/bin/td-boot admit /sysroot/run || :`;
the verb reports the failure on the consoles and exits nonzero, and,
since a member was there, leaves `td-admit` itself, empty, where it can.
Without a member it writes nothing and says nothing. A deployment
from before the verb leaves the member in its initramfs root, which
`switch_root` frees.

td-authd reads it at a paired generation's Prepare, before the
compositor's first `1a`. It opens `/run/td-admit/v1` without following
links, requires the file's ownership, mode, single link and exact size
on a `/run` that is tmpfs, reads it and unlinks it, then creates
`/run/td-admit/consumed` exclusively (`O_CREAT|O_EXCL`, mode 0600)
before judging it; an existing marker discards the record, so a boot
admits at most once, and a record copied back after consumption admits
nothing. Only a protected release leaves `/run/td-admit`, so its
existence, whatever it holds, marks the boot protected: while it exists
the login predicate enforces, and every Prepare that finds it makes
the persistent marker `/var/lib/td/login/protected` if absent, a refused
record's included, retrying one that failed. With either present, an
unenrolled login state locks as an enrolled one does
(td-authd/DESIGN.md, amendment 9); a record admits only once the
persistent marker exists.
A record with method 1 or 2 admits the generation only when its UID
is the primary account's, its manifest ID is the running deployment's
(`/run/td-deployment`), and the deployment kernel's `CLOCK_BOOTTIME`,
which starts at the `kexec` just after the selector wrote the record and
so measures the record's age, reads at most 300 seconds. The first `1a`
answer then says so, and the compositor's first paint is the session
rather than the lock surface (td-compositor/DESIGN.md, "The lock
surface"). Every later generation, `Super+l`, a lid close and a resume
lock as TOKEN-LOGIN.md specifies, and unlock needs a login key.

**Login keys.** Admission unlocks one first frame; it authorizes no
login-key operation. Replacing lost login keys on a protected machine
takes a fresh proof at that moment, the recovery key or a disk security
key, under the rule TOKEN-LOGIN.md "Enrollment, addition and removal"
states. Its keyslot test runs only through `td-install
storage-operation`, the running system's one keyslot-test surface
(DESIGN.md "Storage operation worker"). td-authd/DESIGN.md amendment
10 fixes its consent steps, `1b` selection, PIN-field profile and
compositor screen, which the storage-operation wire decodes and offers
only in test builds; until item 9's activation lifts td-authd's
`storage::OPERATIONS` and the compositor's `DISK_PROOFS` together, a
production build's protected machine refuses every login-key operation
only a disk proof can authorize. Upgrade's first phase requires an
enrolled login state, and the last login key cannot be removed on a
protected machine, so a recovery boot never finds an unlocked session.

**Threat and limits.** The record is the non-replayable authentication
result: it exists only in RAM, crosses only the sealed memfd and a
root-only tmpfs, admits once per boot, and binds the account, the
measured deployment and the boot's first minutes. A recovery release
admits nothing, so recovery never logs in. Root on the running system is
trusted and could forge a record or remove the markers; a compromised
deployment is outside Scope. The recovery key's holder can repair the
login state from an external recovery environment, as on a device-bound
volume (TOKEN-LOGIN.md, "Recovery"); it is a storage credential with
full authority, which is why it is never typed at a login prompt.
