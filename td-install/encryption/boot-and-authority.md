# Boot and authority boundaries

One part of `td-install/ENCRYPTION.md`, which holds the scope, the
authentication and recovery policy and the index of parts; read it
first. A quoted section name in these parts names the part or section
that index lists.

In the protected tier, firmware measures the selector EFI image into PCR
4, and the EFI stub its initramfs and any load options into PCR 9,
before selector-stage release, which requires those exact values and PCR
12 at zero ("Protected release"). Firmware-enforced authentication of
that entry, UEFI Secure Boot under the machine's own keys with the
selector's initramfs inside the signed image, is the optional "Firmware
authentication" increment; it does not gate activation. Without it the
tier authenticates no pre-selector code, as the device-bound tier does
not: a boot chain changed by someone holding the machine is refused by
release, not by firmware, and a counterfeit selector can still record
the PIN ("Protected release", "Threat and limits"). The trusted selector
verifies the selected deployment after opening the volume; it
cannot require a measurement of unreadable deployment bytes to unlock
that volume. It then measures the verified deployment and its boot
arguments into PCR 11 before the handoff, its prepared selector carrying
the measurement policy ("Selector update"), and hands the volume key
off: there is no second-stage release, so no policy binds PCR 11, and
deployment updates and rollbacks never change release values. `current`
and the approved `previous` fallback are therefore both preserved by
construction. Its update policy is td's own selector update, which the
installed selector predicts and seals ahead before its cap, and its
recovery policy for any other change is an enrolled FIDO2 token with its
PIN, or the recovery key, and a confirmed selector-stage reseal
("Changed boot chains and updates"), so its exact-PCR enrollment ships
with both. The device-bound tier releases on exact PolicyPCR without
PolicyAuthorize too. Its update and recovery policy is the recovery key
with a confirmed selector-stage reseal. It releases only at the selector
stage, so deployment updates never change its release values.

The [selector measurement prerequisite](../DESIGN.md#selector-deployment-measurement-prerequisite)
records the verified deployment and exact handoff arguments in PCR 11
when configured in the selector itself. The full-system td-vmm oracle verifies
that PCR after kexec. Its direct-kernel entry remains host-trusted; it does
not establish authenticated firmware entry, authorize updates, or enable any
disk/application protector. PCR 11 alone cannot satisfy this boot contract.

The selector must unlock before reading a deployment. Its dm-crypt mapping
does not survive `kexec`: the deployment initramfs must create it again.
The key handoff to the verified deployment must preserve a single user
interaction, verify the original deployment bytes, and retire
intermediate secrets. A plaintext key on the command line or in a stored
initramfs is forbidden.

The device-bound tier uses a bounded volatile handoff, which the protected
tier adopts, adding the admission record beside the key ("Verified
account handoff"). After verifying the selected deployment and
making its configured PCR 11 measurement, the selector copies the
verified deployment initramfs into an unlinked memfd, verifies that copy
against the manifest, appends one 4-byte-aligned cpio archive holding
only the volume key (and, on a protected volume, the admission record),
seals the
memfd and passes it to `kexec_file_load`. The appended archive is outside
the manifest and the measured event. Its single member's name and
the 64-byte key length are td-boot protocol constants and a permanent v1
contract: an installed selector may never be updated (td's selector
update is a consented operation, not an automatic one), so it
hands every later deployment the same format, and a later selector keeps
it. A deployment whose initramfs has no key reader fails closed on an
encrypted volume. Its initramfs finds no Btrfs volume under the
handed-off UUID, or refuses the LUKS2 one as not yet supported, so its
init fails and `panic=-1` reboots. Such a deployment can be selected
only as a pending update, whose attempt record the selector consumes on
each boot it selects it; once the record is exhausted the selector
selects `previous`, which carries no record. A deployment without one
was acknowledged after booting on this volume, so it read the key, or
was installed together with the selector from its own image, so it is as
new as that selector. An acknowledged deployment's own refusals repeat
on every boot (below).

The member is `td-volume-key-v1` at the root of the rootfs, a regular
file of mode 0400 owned by root holding exactly the 64 key bytes; a later
format takes a new name beside it. td-kexec builds the memfd as
`td-kexec --fds-key DIGEST /proc/PID/fd/N CMDLINE`: the kernel and the
verified initramfs on descriptors 0 and 1, as `--fds`, `DIGEST` the
initramfs digest td-boot verified from the manifest, and the key on a
pipe the caller holds, named as td-install names one to td-luks. The
caller writes all 64 bytes and closes every write end of that pipe
before it starts td-kexec; td-boot does so after its PCR 11 measurement
with td-protector's `KeyFile`, the runner's key-file pipe, and holds the
read end until td-kexec returns. td-kexec opens the name anew without blocking,
refuses anything but a pipe, and requires exactly 64 bytes and end of
file: a read that would wait, because a write end is still open, refuses
rather than hang the selector. td-kexec refuses a `CMDLINE` naming
`retain_initrd` or `keepinitrd` (quotes removed, `-` and `_` alike, as
the kernel parses them), which would keep the initramfs and so the key
readable at `/sys/firmware/initrd`. It creates the memfd with
`MFD_NOEXEC_SEAL`, so the copy can never be executed, and copies the
initramfs into it with positioned reads, hashing what it writes; it
reads the key only after the copy's digest equals `DIGEST`, so a
mismatch refuses with no key read. It then writes NUL padding to a
4-byte boundary and the archive, the key straight from its one buffer
between the archive's header and trailer, zeroes that buffer, and adds
the four seals before `kexec_file_load` takes the memfd and the
unchanged command line. It writes the memfd through a second open of it,
closed before the seals, because `kexec_file_load` refuses an initramfs
open for writing (Linux 7.3.11 `kernel_read_file`'s `deny_write_access`),
which memfd_create's own descriptor does not count as; a test-only read
lease, which the kernel refuses on the same write count, shows no writer
left. The initramfs, and the copy with the archive, are bounded by
`kexec_file_load`'s 4 GiB.

Once the key is in the memfd, any later failure (writing the archive's
trailer, the length check, the seals, `kexec_file_load`, or `reboot`
returning) leaves it there until td-kexec exits, and the memfd's pages
are then freed without being zeroed. A `kexec_file_load` that fails with
ENOMEM is retried once after td-kexec drops the clean page cache, which
leaves the memfd alone; the failed attempt's buffers are freed without
being zeroed. A loaded kexec image whose `reboot` fails keeps its copy
of the key in the staged segments. Each is a copy in memory of the kind
described below, within the memory-extraction residue that Scope
excludes. The retry reads the kernel again from the device after
td-boot's hash, and the initramfs too except under `--fds-key`, whose
memfd is not dropped: the payload-reread residual `MEDIA.md` "Live
boot" states.

The deployment initramfs reads the key from its RAM-backed root, opens
the volume by descriptor and removes the key file before starting the
system. When its kernel could not unpack an initramfs, the
`CONFIG_BLK_DEV_RAM` fallback writes the whole initrd, archive and key
included, to `/initrd.image` in that root, so the key reader must remove
that file too before starting the system; DESIGN.md "Full-system volume
consumers" owns how it finds the partition and the active mapping.
`td-boot on-volume mount-root` takes the key first, before it reads the
command line or looks for the volume: it inspects the member without
following a link and opens nothing but a regular file, then requires,
on the open descriptor, the file it inspected, mode 0400, uid 0 and
exactly 64 bytes, read into a buffer zeroed on drop with end of file
after them. It then removes the member and `/initrd.image`, each if
present, whether or not the member was there or passed, so every later
path, refusal included, finds neither; a member that fails a check, or
a removal that fails, refuses. No other operation reads or removes
them. It refuses a key on an unencrypted volume and an encrypted volume
without a key, and an encrypted volume whose mapping is already active,
since the selector's does not survive `kexec`. Each refusal is an
ordinary `on-volume` error: td-boot exits non-zero, the deployment
`/init` exits under `set -e`, the kernel panics on init's exit and
`panic=-1` reboots at once; nothing starts the system. As for an
unencrypted volume that fails to mount, the reboot spends a pending
deployment's boot attempts, so the selector falls back to `previous`
once they are gone. An acknowledged deployment has no countdown, so a
refusal that repeats on every boot, such as a key handed for an
unencrypted volume, a malformed member or a key td-luks rejects
against the header's digest, reboots without end, each cycle running
the selector's release again, until the volume or the selector is
repaired from outside td
(`applications/privilege-separation.md#elevation`, Recovery: td ships no
privileged recovery environment).

Then, as defence in depth and before td-luks runs, it attempts to
unseal each td token the selector would try (td-protector's release
candidates: none naming keyslot 0, at most four), since the selector's
cap must already be closed. It reads the header after the selector's
step-5 transitions, so its tokens are the header's tokens now. Without
a TPM device (`/dev/tpmrm0` absent, with no wait) it attempts nothing,
so a TPM that appears later goes unchecked ("Device-bound default"). A
header td's reader refuses gives the check no tokens, so it attempts
nothing either and the volume opens. A policy
refusal and a load refusal (td-protector "Unseal outcomes") release
nothing: the closed cap causes the first, and a cleared or different
TPM, or an owner hierarchy given a password or disabled since
installation, the second for tokens a recovery boot kept. Nor does a
TPM without a SHA-256 PCR bank (`NoSha256Bank`), whose selector reached
recovery for the same reason: no SHA-256 PolicyPCR can be met, so a
device-bound token's policy read sends nothing to unseal. Any release,
or any
other outcome, a transport error, a device that will not open or a
command the TPM did not answer included, zeroes what it released and
the key and halts on the console, as the selector's failed cap does; it
never exits init, and tries no later token. That attempt is the
installed path's evidence of an unseal after the cap. Only then does
td-protector's runner run `/bin/td-luks open-volume-key
/proc/<pid>/fd/N td-system /proc/<pid>/fd/K`: the key on a `KeyFile`
pipe, nothing on standard input, and the partition named by its held
descriptor. td-luks reads the 64-byte volume key and activates it only
when it matches the bound digest of the data segment. The key is zeroed once it is in the pipe, before
td-luks runs; a mapping left open by a later refusal ends with the
reboot. Neither stage writes the key to any block device. Removing the
file retires the key from the filesystem only: copies remain in the
selector's memfd pages, the freed pages of its volume-key file and of
its `KeyFile` pipe's buffer, the `kexec` segments, the second kernel's
freed initrd region and the deployment initramfs's key pipe's freed
pages, which memory
extraction, outside Scope, could read. td-kexec's memfd and sealing
syscalls are recorded in `unsafe/td-kexec.md`.

The authenticated user gets an ordinary session. Later elevation uses the
existing operation-to-principal policy and secure-attention path: one
request, one explicit approval, one broker-performed operation. Applications
receive no general root process or reusable authority. Protected consent is
the normal interaction; changing unlock credentials or recovery policy
requires fresh hardware-backed PIN verification bound to that operation.
No client surface, synthetic input, remote-control interface, or untrusted
same-uid process may impersonate the trusted UI or approve a request.
