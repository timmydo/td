# Selector release

One part of `td-install/ENCRYPTION.md`, which holds the scope, the
authentication and recovery policy and the index of parts; read it
first. A quoted section name in these parts names the part or section
that index lists.

In the installed selector, td-boot runs the release order through
td-protector's release orchestration
([td-protector](../../td-protector/DESIGN.md) "Release orchestration"),
opens the volume and hands its key to td-kexec's `--fds-key` mode, and
the live selector caps (MEDIA.md "Live boot"). The deployment
initramfs's unlock ("Boot and authority boundaries") takes that key and
opens the volume again; both initramfs carry td-luks (DESIGN.md D6).
The recovery flow with its confirmed reseal (below) runs through
td-init's secret-line applet, which the selector initramfs alone links
(`unsafe/td-init.md`). On the running system, `install`, `update`, `rollback`
and `success`, so boot acknowledgement, updates and rollback, bind the
`td-system` mapping the deployment initramfs opened by its held
descriptor, as they bind an unencrypted volume's partition, and refuse
a volume without it (DESIGN.md "Full-system volume consumers"): the
running system never opens or unlocks the volume, runs no td-luks and
reaches no TPM for it.

The installed selector acts on what discovery finds under its configured
UUID (DESIGN.md "Full-system volume consumers"): a Btrfs volume boots
with no TPM contact, and a td LUKS2 volume runs the release order on its
pinned partition. A mapping of the volume already active before the
release refuses boot and halts. Release and the cap,
with any recovery prompt, run before any mount or deployment selection,
so one volume key serves `current` and `previous` alike and selection,
fallback and boot attempts are unchanged. The PCR 11 measurement still
follows selection, over a command line the handoff leaves unchanged; the
handoff's archive lies outside its event. The released secret opens the
mapping `td-selector` through td-protector's runner, by standard input
and the partition's held descriptor; td-boot admits it by discovery's
mapping rule, requiring its device-mapper name to be `td-selector`,
holds it and the partition, and mounts and selects through it. Nothing
in the selector closes the mapping: it stays open until
`kexec_file_load` returns, since the kernel reads the deployment's
payloads through it. It does not survive `kexec`; the deployment
initramfs opens its own, `td-system` (td-boot's `VOLUME_MAPPING_NAME`),
and discovery
admits either by its `dm/uuid` and `slaves/`, whatever it is named.

After release and the cap, the selector obtains the volume key through
`td-luks volume-key PARTITION FILE`, with the released secret on standard
input. FILE is created exclusively at mode 0400 in the fresh mode-0700
`/run/td-boot-volume-key` directory in the RAM-backed initramfs root.
The command authenticates a bound keyslot and writes exactly 64 bytes;
it never prints the key and a wrong passphrase creates no file.
The selector reads those bytes into clearing storage, unlinks FILE and
removes the directory on success or failure, then drops the protector
secret. An existing name, including a symlink or descriptor path, refuses
export. The direct td-luks header tests verify both protector slots and
existing-file refusal. Unlinking retires the filesystem name only;
freed pages remain a memory-extraction boundary like the memfd's.

A release that ends in recovery prints its reason and runs the recovery
flow ("Device-bound default"), still before any mount. Each entry is one
run of `/bin/secret-line` with td-boot's prompt as its operand; td-boot
reads the line from the applet's standard output, a std pipe, into a
buffer zeroed on drop, and never prints a prompt itself. td-protector's
recovery-key codec parses the line, admitting the 48 digits with spaces
or hyphens between groups. An entry the codec refuses (a wrong digit
count, a group above 65535 or with a wrong check digit, any other byte)
prompts again, naming the group or byte and never the digits, without
reaching td-luks, as does a record the applet refuses as over-long or
holding a newline (its status 4). An admitted key is tried with `test 0 PARTITION`, its 48 digits on standard input; a
wrong one prompts again, without a limit. Only td-luks's
wrong-passphrase status is a wrong key: 2. Any other
failure of that test (a missing keyslot 0 or bad arguments, exit 1; a
wrong device or I/O failure; a td-luks that cannot start or a signal) fails the
boot as a failed open does (below), since prompting again could never
succeed. End of input (status 3: `^D`, or a hang-up, which fails with
status 1 instead where the hung-up line then refuses its restore) and
any other failure of the applet refuse boot and halt as a failed cap
does: a console that answers end of input at once would make a repeating
prompt spin, and the selector never boots without a key that opened
keyslot 0, nor exits init. A platform reset returns to the same
recovery.

Once keyslot 0 opened, the reseal is offered where it can run: this
boot's own cap closed PCR 12, td read the header, the release did not
find PCR 4 or PCR 9 unmeasured, and td-protector's planner admits a
reseal over the header (keyslot 0 present and named by no td token, no
keyslot shared, a free keyslot and token number). The console first
says that confirming binds release to this boot chain and retires every
other td protector, then asks through a second run of secret-line,
whose flush discards anything typed before the question:
exactly `reseal` confirms, and every other answer, an empty one, end of
input and a failed run included, declines. Confirmed, td-protector's
`release::reseal` seals a fresh `/dev/random` secret to the observed PCR
4 and PCR 9 values and a literal-zero PCR 12 and runs the planner's
reseal plan once td-luks's metadata confirms the header, the recovery
key authorizing the add and any orphan's kill, printing each commit as
the release does. The seal is not verified by an unseal, which the
closed cap refuses: the plan's test of the new keyslot with its secret
is this boot's evidence, and the TPM release is first proven on the
next boot. An unmeasured PCR, a failed seal or a plan that does not run
leaves the header unchanged. A failed step stops the plan; keyslot 0 is
never touched, the boot goes on with the recovery key, and the next
boot either releases the new protector, whose plan removes what is left
over, or reaches recovery again. Whatever the reseal did, and when it is
declined or not offered, the mapping then opens on keyslot 0 alone
(`open --key-slot 0`) and the volume key is taken as above, both with
the recovery key; volume-key export tries bound candidate keyslots
without restricting the search to the tested slot. A failed
open or volume-key dump after keyslot 0 opened fails the boot as on the
released path: td-boot exits, init's exit panics the kernel, `panic=-1`
reboots, and the next boot prompts again. A completed reseal persists
across that reboot, since it ran before the open, so the next boot may
release its protector instead. The recovery key, its passphrase text,
each entry and the new protector's secret are zeroed when dropped, on
every path.

An unencrypted volume's boot makes no TPM contact and takes no step for
encryption beyond `mount-root`'s removal of a key member and an
`initrd.image` that are not there.
