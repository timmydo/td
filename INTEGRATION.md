# Post-landing integration tier

The system-level KVM oracles run after a change lands,
not in any branch's `ready` (`DEVELOPMENT.md`, "Ready"). This document
says what the tier proves, what a host needs to run it, and how main's
integration runner drives it. Read it before changing the boot path or
the oracles, or to run the tier by hand.

# The integration tier

For a standalone system boot use
`td-recipe-eval native-boot-system /absolute/path/to/td-vmm`.
Set `TD_VM_BOOT_TIMEOUT_SECS` to a positive integer to override the
system boot deadline. Zero, absent and malformed values keep the
default. The installer fixtures also read this variable for their own
boot deadlines. A larger timeout still has to fit the WAV capture
budget on boots that record audio.

The system-level KVM oracles are the post-landing tier, `td-builder check
integration`, which `check` alone does not include. It runs on the host,
never in the gate sandbox. The
`vm-workspace` step runs the VM workspace and Git enrollment assertions
with verified raw templates and disk locking. `vm-lifecycle` builds td-vmm
and boots two small x86 guests on KVM. Each reports execution on its serial
port. The case kills one supervisor, verifies the guest retains both locks
and stops the two instances independently. A third boot uses the desktop
device set and checks repeated opens, failed viewer attachment and live
deletion refusal without a host display. The `native-boot-server`
step boots a freshly composed published server disk from its EFI system
partition and the published live ISO from a read-only virtio-scsi CD-ROM
using pinned OVMF. That disk is composed as `--from-release` composes one:
the recipe-built td-net fetches the deployment from a file repository
signed with the run's own keys, and must refuse a second repository that
offers the release before it. `native-boot-forge` composes its disk the
same way. The live selector must find `/dev/sr0` and boot the
composed deployment on its fresh RAM volume. For each image a second KVM
guest checks the baked SSH account and key against the console fingerprint.
It exercises service status and log access, refusal of service control,
an account-owned SSH key, a PTY and a 2 MiB transfer across a rekey.
A fresh copy of the published disk also boots with a read-only NoCloud
seed. A private peer uses the recipe-built OpenSSH client for the same
session checks and must authenticate with both the seed and baked keys.
The step also boots the server selector directly and checks a
synced write across two cold boots of a private Btrfs disk. A first boot
with a read-only NoCloud disk verifies the hostname and the exact installed
Ed25519 key. It also checks the DHCP lease and DNS lookup over an isolated
virtio NIC, reaches steady health and leaves the seed unchanged. A diskless KVM
client logs in over the paired Ethernet link with the metadata key, checks the
server fingerprint and verifies that sshd refuses a different key. The Azure, EC2 and GCE boots reuse one provisioned disk.
A private peer verifies the metadata requests, including Azure’s ready report
and EC2’s token, and offers GCE keys the server must refuse. SSH checks both the baked and metadata keys. On a fresh disk
it installs a signed release fixture. On a private copy a guest replays the
Btrfs log and unmounts without selecting a deployment. With that copy attached
read-only, the selector must report unavailable bookkeeping and select the
previous deployment, preserving the complete disk digest. A healthy
candidate stays current across a cold boot with its attempt counter cleared.
On the original power-cut disk, three guest-requested reboots lead to unattended rollback
to a healthy previous deployment with the same machine identity.
Three standalone kernel probes use the same runner. Run
`td-recipe-eval native-boot-kernel /absolute/path/to/td-vmm` to boot
the kernel on `kernel-probe-initramfs`. Substitute `native-boot-erofs`
to read the sentinel from a td-built read-only filesystem or
`native-boot-kexec` to boot the two-kernel handoff fixture.
`native-boot-kernel` boots the
initramfs a second time with direct-boot ACPI and td's TPM, and Linux
must bind `tpm_tis` to it then and only then. In both Linux must find
KVM, and it must set up the I/O APIC in the second only. A third boot
suspends to RAM: its `/init` enters S3 (deep), the host waits 5 seconds
after the guest announces it and sends `wake`, and the guest must resume
through its waking vector with one successful suspend and its boot clock
advanced across the hold. `native-boot-erofs` reads its sentinel a
second time the same way, so the virtio disk's interrupts arrive through
the ACPI routing table. `native-boot-kexec` runs its handoff with both,
and each of its two kernels must find the TPM through ACPI.

The `native-boot-uefi` step cold-boots the EFI partition produced by
`td-install layout` and verifies boot from a second disk when the first
has an empty EFI partition. The boot with its own firmware entry also
attaches td's TPM: firmware must leave its measurement log for Linux,
and Linux must bind `tpm_tis` to the ACPI device. The other boots must
show no TPM. Run it directly with
`td-recipe-eval native-boot-uefi /absolute/path/to/td-vmm`.

The `native-boot-media` step cold-boots the same hybrid ISO as a CD-ROM
and as a raw virtio disk on td-vmm with pinned OVMF. It also boots each
with the other discovery path disabled. All four boots must reach the
diagnostic initramfs. Run it directly with
`td-recipe-eval native-boot-media /absolute/path/to/td-vmm`.

The `native-install` step boots the hybrid installer as an optical or read-only
raw disk on td-vmm,
installs to private virtio and NVMe disks with 512-byte and 4096-byte sectors
and to AHCI disks with 512-byte sectors, the NVMe and AHCI ones from a
SATA optical drive instead of the virtio-scsi CD-ROM and also from read-only USB
storage,
checks duplicate-UUID refusal and boots each installed deployment twice
with the installation media detached.
The second boot must find the same state after the disk moves to
`/dev/vdb`, `/dev/nvme1n1` or `/dev/sdb`; Linux probes NVMe and SATA
disks asynchronously, so those names are an accepted ordering risk. On another
disk, the installer, booted from optical and from USB media, interrupts
publication while the staged kernel is
incomplete. After a power cut the detached disk must
refuse to select a deployment. Reinstalling from the original ISO must
create a new volume identity and boot the expected deployment. From both
media it must also refuse an undersized or read-only destination, exhausted
scratch space, and a root payload that fails manifest verification. Each
refusal must preserve the length and SHA-256 of the entire destination.
A writable source disk must also stay excluded while mounted. After the
guest releases its mounts, it must be able to claim the source exclusively.
The host checks that both disks retain every byte. Run this case with
`td-recipe-eval native-install /absolute/path/to/td-vmm`. These native
steps run before desktop image warming. To
run just the native server oracle from a checkout, invoke
`td-recipe-eval native-boot-server /absolute/path/to/td-vmm`.
Run the forge variant with `td-recipe-eval native-boot-forge
/absolute/path/to/td-vmm`. It boots a persistent disk and a private SSH
peer. The peer transfers a disposable client to the primary account.
That client imports main and clones with stock Git. It submits eight
successive changes. Two outbound workers of different priority wait, and
the higher one must check each change and verify its bundle with stock Git.
Each round requires refusal before approval, explicit approval and landing.
The enrolled review gateway must answer no request through those
landings.
Check refusal of delegated and mismatched certificate approvals,
activate the synthetic review origin over operator SSH, verify the
listeners and require the same approval after cold recovery.
Before recovery the probe renames the origin over operator SSH: both
units must return under new leaders with HTTPS deferred for the new
name, and renaming back must need the original digest again.
This isolated network has no reachable issuer.

The fixture generates a disposable host key for the server and pins
it for an SSH backup receiver on loopback. Only this test disk carries
the private key at composition. A forced command runs Git receive-pack
as the primary account. For the first attempt it uses a full object
store on the VM's volatile `/tmp`, capped at 1 GiB of test writes.
The local primary mirror must advance independently. Require a Git
storage error, an unchanged backup ref and a retry. Release the space,
wait for catch-up and check each backup with `git fsck --strict`.

On the last landing the receiver holds completion after Git commits
the ref, leaving the forge in `sending`. The host cuts power, copies
the cold disk to a backup, removes the original, restores a fresh disk
and boots it with pristine firmware variables. Check the host key,
main, receiver tip and interrupted attempt. Authorize the exact retry,
require `uncertain` followed by `observed`, and compare both delivery
histories with the landing log. Both boots also
check the review HTTP-01 responder and unissued TLS gateway on
ports 80 and 443 with `listen` set to `direct`. Require the gateway
to run as td-review-https without effective capabilities, the four
high ports closed, separate runtime permissions and operator
revocation.
After recovery the same disk receives a new deployment through
`td-boot install` in a private maintenance guest. The fixture pads the
forge initramfs and builds a new manifest, leaving the root filesystem
unchanged. Require the expected deployment ID, one attempt consumed
and another healthy cold boot with the counter cleared. The diskless
peer then requests `td-admin rollback --no-reboot` over SSH and checks
the job receipt against both IDs. Boot the original deployment again.
Every server boot must keep the volume UUID and SSH host fingerprint.
After recovery each boot repeats the Git clone, strict fsck, agent
policy, landing history, mirror readback and web checks without
retrying the interrupted publication again.

This covers the deployment transaction and SSH rollback on a populated
forge. It does not fetch trusted main, measure the resources for a cold
source build or test an application schema change. The forge profile
supports [source updates](td-update/ADMIN.md#source-and-build-boundary)
with an enrolled admin key. An installed forge follows no signed release
stream unless its console configures one.
The VM has an isolated network and an unreachable test issuer. This
exercise covers listener startup and persistence. Certificate issuance
and valid TLS requests need a separate issuer test. The guest fixture
uses the generic check protocol. See [forge qualification](#forge-qualification)
for td-ready over SSH and recovery of independent Git destinations.

The `native-boot-devbox` step boots the server image on a volume its
builder marked a devbox's (td-forge/DEVBOXES.md, "Provisioning")
directly with td-vmm's `--acpi`, its public network, its inbound SSH
forward and a read-only NoCloud seed written with td-nocloud. The
volume's own provisioned key differs from the seed's. The first boot
must report the seed's key kept and applied, a new host key and both
`TD-DEVBOX-HOST-KEY` and `TD-DEVBOX-PUSH-KEY`. With that host key
pinned, td-ssh must log in as the primary account through the forward
with the seed's key. A second session installs the test-only
`td-txt-dynamic` binary as `~/.local/bin/td-glibc-probe`. Its interpreter is
`/lib64/ld-linux-x86-64.so.2` and its run path names nothing, so only
the devbox's glibc layout loads it (td-forge/DEVBOXES.md, "Foreign glibc
programs"). The probe must match a whole line with `grep -Fx` both by path
and by name from a login shell's `PATH`. `bash` must set
`BASH_REMATCH`, the installers' tools and the trust store must be there
and `/tmp` must take a file. That session also reads `/dev/kvm`'s type,
device number, owner, group and mode with `stat` and opens it for
reading and writing as the account (td-forge/DEVBOXES.md, "KVM"). On a
host without nested virtualization the guest's CPU has neither `vmx` nor
`svm`; the step then requires no node, and says on standard error that
the grant went unproven. Neither the check worker nor the reviewer
(td-forge/DEVBOXES.md, "Check worker and reviewer") is set up yet, and
both units must be idle without a failure. The account then sets both up,
the worker with a script for its transport and the reviewer with a forge
that refuses it, and both must start without a reboot. The script must
find the groups, umask, limits and `/dev/kvm` that a login session has.
No check runs and no CLI is asked. td-vmm's power button must then end the
machine itself, after the guest's `power-button` line and td-svc's
`poweroff: stopping every service`. A second boot without the seed must
report the stable host key and the same two keys, the kept seed key must
still log in, the probe must run again through the link that boot made, and
the KVM node must be granted again. The worker and the reviewer must
have started by themselves, and must end cleanly when the account
switches them off.
Run it with `td-recipe-eval native-boot-devbox /absolute/path/to/td-vmm`.

The `native-boot-mail` step boots the mail server's image
(td-mta/SERVER.md, "The image") directly, with a blank second disk and a
private SSH peer. Nothing answers for its names, so no certificate comes
and no mail is sent; only td-vmm answers for the two time servers. The first
boot must format the disk. The operator's key makes an account and registers
a backup key. That key must get a backup that `td-db-server verify-backup`
accepts, and `status`, and be refused every other command. The services must
say that they wait for the setup, since no smart host was set, and that no
certificate came once the terms are accepted. td-admin then asks for a reboot,
and the machine must end by itself. The account must be there in the next two
boots, the second after a power cut. In that second one nothing answers for
the time, so the store must wait for ten minutes and `status` must say why. A
boot without the disk and one with both superblocks spoiled must reach steady
health and answer over SSH, with the operator's commands refused and ports 25,
80 and 443 closed. With the superblocks put back the account must be there
again. Before all that a guest without a network makes a second disk whose
store has an earlier version of the schema. The last boot has that one: the
store must come to the system's own version by itself, and take an account.
In each boot with a store the service that copies accounts must run under an
account of its own, without a capability or another service's group, and the
store, the machine's key and the other services' sockets must be closed to
that. A copy from a server that does not answer must wait for it, end when it
is stopped, and be said to be interrupted after the reboot and after the
power cut, all with one process of the service in each boot.
Run it with `td-recipe-eval native-boot-mail /absolute/path/to/td-vmm`.

The `native-deploy-rollback` step boots a private two-deployment desktop
disk three times with td-vmm, each beside a second disk whose every read
fails, which the selector must report and pass over. It uses the AT
keyboard, captured display and ttyS0 to check physical approval and
refusal, rollback, hostname backoff and persistence. Run it directly with
`td-recipe-eval native-deploy-rollback /absolute/path/to/td-vmm`.
The `native-raw-media` step boots the same kind of disk once with a USB
stick that td-vmm can pull out and put back (`--usb-stick`). The session's
user reads the stick whole with `td-disks read` and writes it with
`td-disks write`, each time after the physical approval of a prompt that
is read for the disk's name, size, model and contents. The step compares
the bytes that come back, and requires that the system's disk, a partition,
a volume in use, a stick exchanged while the prompt shows it and a declined
write are refused with the stick unchanged, that a stick pulled out during
a write has no table left and is written again, and that the stick is
mounted again whenever nothing was written. While a question waits, the
user tries to approve it by its ID and is refused. It waits out one backoff
of the settings intake. Run it directly with
`td-recipe-eval native-raw-media /absolute/path/to/td-vmm`.
The `native-install-beside-raid` step installs td as a person does on a
machine that is in use: the production medium starts from a USB stick, and
two SATA disks (`--sata-disk-rw`) hold one Btrfs filesystem in RAID1 with
files on it. The wizard's list must name all three disks. The two disks'
digests must be the same after the installation and beside the installed
system until its user asks for the volume. `td-disks add`, approved on a
prompt that is read for the volume's name and UUID, must mount it with the
old files' bytes; a file written there must be back after a restart with
the disks exchanged, without another approval; and with one disk away the
system must start, mount nothing and say so. It does this for a filesystem
on whole disks with xxhash64 checksums and for one in partitions with
crc32c. The first is as an older system made it, without the trees of
block groups and free space: the kernel must mount it with `space_cache`,
write a cache file for a block group and mount it so again. The
filesystem is one of td-btrfs's that the check turns into two
members and seals anew, in every tree block, data checksum and superblock,
since td-btrfs makes no RAID and only crc32c; the guest's kernel accepts or
refuses it. Run it directly with
`td-recipe-eval native-install-beside-raid /absolute/path/to/td-vmm`.
The `native-admin-update` step tests signed updates over guest loopback,
with the real admin daemon, SSH server, physical approval and automatic
rollback. It runs six boots on a private disk. `publish --test` builds
td-vmm from the checkout and runs the same local oracle. The separate
operator command `native-admin-update TD-VMM --public …` uses td-vmm's
user network for a signed HTTPS update and cached retry, then isolates
the installed release and rollback boots
([arguments](td-update/ADMIN.md#installed-machine-oracle)).
The `native-boot-audio` step switches a playing stream between two
virtio outputs and checks the waveform in both captures.
`native-boot-audio-hotplug` adds, removes and reinserts the second output
through a PCIe slot. It checks fallback, device selection and the restored
volume in both the daemon's reports and the captured waveforms.
The `native-boot-live` step drives the graphical installer from the production
optical medium and checks the detached system twice both before and after
a preserving reinstall. Run it directly with
`td-recipe-eval native-boot-live /absolute/path/to/td-vmm`.
The tier then runs `warm system-x86-64 --flathub` to warm the image
inputs and export the declared application and runtime into the host
feed (`applications/updates.md#flathub-applications`). The
`native-install-system` step installs the deployment through the
installation service from optical and raw media. It checks two detached
boots per disk and runs the jailed applications on the raw-installed
disk using a private KVM guest as their feed. Run it after warming with
`td-recipe-eval native-install-system /absolute/path/to/td-vmm`. The
`native-install-encrypted` step installs from the same image under td's
own TPM, which td-vmm presents fresh for each leg: without a TPM, a
display device or a keyboard the installation service must choose an
unencrypted disk, and with all three a device-bound LUKS2 volume whose
recovery key the guest acknowledges; the host checks the header,
ciphertext and table, that no key text appears, and that a power cut
before the acknowledgement leaves the seeded table's ranges zero
(td-install/DESIGN.md). Run it with
`td-recipe-eval native-install-encrypted /absolute/path/to/td-vmm`. The
`native-boot-encrypted` step installs device-bound again under one TPM
state, the recovery key carried out over td-vmm's COM2, then boots the
installed selector through the same firmware and TPM: the default
wizard, the first-boot transition, power cuts on its commits, the live
medium, constructed header states, and changed boot chains and a fresh
TPM that reach recovery, where the host types the key; every disk copy
and console is searched for both keys
(td-install/encryption/acceptance-evidence.md). Run it with
`td-recipe-eval native-boot-encrypted /absolute/path/to/td-vmm`. The
`native-boot-system` step runs the transactional desktop boots on KVM,
including the two physical-input Firefox sessions and the capture of the
first session's audio. Its application feed is a private guest on the
same isolated link. The `native-boot-dmabuf` step boots the persistent
system once in the dmabuf test mode (`td.autotest=1 td.vgem-dmabuf=1`)
with `td-dmabuf-probe` on its volume, and requires every line the probe
prints, in order, and the compositor's log of naming vgem's render node
and of ending the fence and copy runs. The probe also checks the CPU
weights, then proves that frames and an initramfs build make progress
with both vCPUs busy (`applications/hardware-rendering.md`, "Testing").
Run it after warming
with `td-recipe-eval native-boot-dmabuf /absolute/path/to/td-vmm`.

The `native-boot-reviewer` step boots the persistent system once, without
a network, and sets a reviewer up in a td-sandbox as a person does
(`td-forge/OPERATOR.md`, "Serve reviews from a desktop"). The forge is a
script behind the guest's own sshd. The agent's CLI is a copy of
`td-txt-dynamic` with a foreign glibc shape. It runs sed with the prompt
as its script. Its reply must include the contents of a file on the
candidate branch. No account, key or model outside the guest is used.
It requires `check`, one review by hand, and one through `forge-reviewer`
between `enable` and `disable`. Run it with
`td-recipe-eval native-boot-reviewer /absolute/path/to/td-vmm`.

The `native-remote-desktop` step boots a second
guest with the viewer, its headless compositor and the pinned OpenSSH
client. It checks the enrolled machine's physical lock and secure
attention while the viewer edits files and exchanges clipboard contents
across the private link. The `native-login-system` step boots the
TPM-free test-only system once per login phase on one disposable volume
(`td-secret/DESIGN.md`, "Login system guest"). It checks each screen the
guest names through td-vmm's display and answers on ttyS0. On `locked`
it suspends the guest to RAM, waits for td-vmm's report, holds it for 10
seconds and wakes it over the control socket. After the wake it admits
desktop frames only until the lock palette first shows, then only the
lock palette, and it requires the lock surface itself before the guest's
first input; the guest then requires the compositor's `resume-state` to
count the suspend and no client frame submitted before its lock. Run it
directly with
`td-recipe-eval native-login-system /absolute/path/to/td-vmm`. The
`native-secret` step boots the credential authority, login-key worker,
paired login desktop, TPM and HID guests, each in a fresh diskless or
one-disk guest that powers off through ACPI, and the login record's
power-cut sequence on one disposable disk; the TPM guests share td's
TPM through one td-vmm state file, and `tpm-other` has a second
(`td-secret/DESIGN.md`, "TPM through the guest device"). Run it with
`td-recipe-eval native-secret /absolute/path/to/td-vmm`; a trailing
`--case NAME` runs one guest alone. The last step,
`native-secret-system`, boots the full test system under td's TPM in
two sequences, each on a fresh volume and TPM: creation and recovery,
then creation and two boots stopped around a write before a recovery
(`td-secret/DESIGN.md`, "Full deployment lifecycle"). Run it with
`td-recipe-eval native-secret-system /absolute/path/to/td-vmm`.
Each step has a banner saying what it proves,
its outcome and wall time, recorded in the check history as
`integration:STEP` (`td-recipe-eval check-history integration`). On its
own it runs only those steps; beside gate goals (`td-builder check check
integration`), it runs after the gates pass and says so when they do
not. The VM boots require read/write access to `/dev/kvm`. On td use
`td-sandbox device NAME kvm on` and start a new session. The native
guests use private sockets for their network, display, keyboard and
pointer. The evaluator and monitor each hold the same private socket
directory open so a hosted check can verify its identity across a
single-UID namespace. Firmware boots use the recipe-pinned OVMF. A
missing KVM device or permission is a host gap (exit 69). A failed check
exits 1. The tier records a pass only after all required checks run
successfully.

## Forge qualification

To exercise the review HTTPS origin on loopback, use a Linux host with
Git and standard Cargo target directories.

```sh
cargo build --release --locked --offline --manifest-path td-db-server/Cargo.toml
cargo build --release --locked --offline --manifest-path td-forge/Cargo.toml
TD_TEST_FORGE="$PWD/td-forge/target/release/td-forge" \
TD_TEST_DB_SERVER="$PWD/td-db-server/target/release/td-db-server" \
TD_TEST_FORGE_SCHEMA="$PWD/td-forge/forge.tdb" \
TD_TEST_TRUSTED_ROOT=private TD_FORGE_HTTPS_QUALIFY=1 \
    cargo test --locked --offline --manifest-path td-https/Cargo.toml \
    --test acme_protocol -- --ignored qualify_forge_https
```

The test starts a review gateway, its SCGI handler and a database.
It seeds a local certificate checkpoint, stalls connections to check
admission and recovery, pairs a browser by local operator command,
then approves and lands two submissions with fixture evidence in
both hash formats. The paired session survives certificate
replacement and a gateway restart until operator revocation ends it.
It then renames the origin as the appliance does: the old name's
checkpoint must fail for the new name, and both services restart for
the new name, where the old session is refused and a new pairing
opens the same repository. The appliance's rename, deferral, fresh
checkpoint and interrupted renames have unit tests in td-forge, and
the handler's passkey reset on a new host has a fixture test.
The other `acme_protocol` tests cover HTTP-01 issuance and renewal
with a disposable issuer. No live CA or DNS is required.

To drive td-web through the private review site, build the same two
binaries and run its qualification with the same inputs:

```sh
TD_TEST_FORGE="$PWD/td-forge/target/release/td-forge" \
TD_TEST_DB_SERVER="$PWD/td-db-server/target/release/td-db-server" \
TD_TEST_FORGE_SCHEMA="$PWD/td-forge/forge.tdb" \
TD_TEST_TRUSTED_ROOT=private TD_WEB_FORGE_QUALIFY=1 \
    cargo test --locked --offline --manifest-path td-web/Cargo.toml \
    --bin td-web -- --ignored qualify_forge_review_site
```

The test starts a database and `td-forge review-scgi`, assigns a task
and pushes one submission over the forced SSH command, and prepares and
passes it. td-web's window reaches the handler through a fetcher that
maps each request to SCGI as td-https's session profile does, without
TLS. It pairs by local operator command, opens the queue, a PR, a
commit and its file, saves a line comment through the keyboard, opens
the builders, approves and lands, and signs out. Separate submissions
cover landing after CLI approval, deferring, requesting changes,
rejecting and sharing comments. The last checks the task's feedback
over the forced command. The one to reject has 19 files, read one after
the other by the links. An operator CGI fixture
exercises builder edits, validation and a stale save. A local worker
sends log frames for a pending job then disconnects without a verdict.
The browser checks timer updates, pause, resume, stop and stream closure.
The fixture checks the queue, builder and log pages in narrow dark and
wide light windows. A separate local handler enables passkeys. Its own
script and hash policy exercise the browser prompt for registration and
sign-in. A test-only key supplies the public key and signs the
assertion. The
fixture approves registration by local operator command and checks that
the new session opens the queue. This covers the browser and forge
exchange. Physical USB and PIN entry need a device run. The test reads
the page's DOM, text and the forge's CLI. It checks painted glyphs and
pointer targeting of the approval button in narrow and wide windows.
td-web/DESIGN.md, "The forge's review site", lists what this does not
cover.

The command sets `TD_TEST_TRUSTED_ROOT=private` although td-web's gate
runs its suite with `1` (TESTING.md): td-db-server refuses the shared
mode-1777 root, as under `qualify_forge_https`. The gate never runs
this ignored test.

To run the approve-and-land scenario through td-https, use the same
release inputs and build both test binaries. Set `web` to the absolute
path of the td-web unit test executable printed by Cargo and `https`
to that of the `acme_protocol` test printed by the crypto wrapper.
Prefix relative paths from either command with `$PWD/`.

```sh
cargo test --locked --offline --manifest-path td-web/Cargo.toml --bin td-web --no-run
target/release/td-builder gate-crates crypto-cargo test --manifest-path td-https/Cargo.toml
TD_TEST_FORGE="$PWD/td-forge/target/release/td-forge" \
TD_TEST_DB_SERVER="$PWD/td-db-server/target/release/td-db-server" \
TD_TEST_FORGE_SCHEMA="$PWD/td-forge/forge.tdb" \
TD_TEST_TRUSTED_ROOT=private TD_TEST_WEB="$web" \
    target/release/td-builder run-capped "$https" --ignored --exact forge_https::qualify_td_web_https
```

The HTTPS test owns the gateway, local certificate and client. It runs
the browser test in the same private root. A test fetcher sends the
browser's method, target, headers and body over a private Unix socket.
The client supplies the fixed Host and content length, verifies TLS on
loopback and returns the gateway response. The browser handles redirects
and cookies. This exercises neither production DNS nor the system fetch
service, which refuses loopback. The readiness probe before the review
handler starts can log a 502.

### Installed td-web USB passkey checklist

Use a disposable HTTPS review instance with passkeys enabled and an
operator available. Keep SSH recovery available. Record the image
revision, key model and pass or fail for each step. Keep the PIN,
registration code and session data out of test notes.

1. Attach one permitted USB FIDO2 key with a configured PIN and
   discoverable ES256 support before starting the installed browser.
   Visit the private review address with scripts enabled.
2. Choose **Set up a passkey** and **Create passkey**. Check that
   the browser replaces the page with the registration prompt and
   shows the full expected host. Press Escape. Check that setup
   stops without registering a key. Repeat and move focus away to
   check cancellation again.
3. Start setup again. Confirm the host and operation before pressing
   Return. Check that the prompt displays remaining attempts. Enter
   the correct PIN only in the browser prompt and touch the key when
   requested. Check that registration still needs operator approval.
4. Follow td-forge/OPERATOR.md, "Sign in with a passkey", to approve
   the code from this browser within five minutes of starting setup.
   Choose **Use a passkey** and **Sign in with passkey**. Check the
   sign-in prompt and host, verify locally and confirm the queue opens.
5. Sign out. Confirm the queue requires a new sign-in, restart the
   browser with the same key and repeat sign-in. Sign out again.
   Retire the disposable instance and its test credential. The forge
   revocation command affects every key and session on that instance.

### Installed td-web file and download checklist

Use a disposable account on the image with an empty Downloads
directory and no existing `web` grants. Use a local test site serving
a small HTML file, an attachment with a known filename and bytes,
and a form with a file input. Start a fresh installed browser after
each grant change and quit it before changing grants again.

1. Open the chooser from the form. Select a harmless fixture in
   Documents and verify its name and bytes at the test site. Cancel a
   second selection and check that no new file reaches the site.
2. Run `td-ctl grant application web rw Downloads`. Open the page
   and press Ctrl+S, then open the attachment and press Ctrl+S.
   Check both files from the human account for their expected names,
   contents, owner (the human UID) and mode 0600. Check the server
   saw only one request for the attachment. Clear the test files.
3. Run `td-ctl revoke application web Downloads`, then
   `td-ctl grant application web ro Downloads`. Repeat both saves.
   Expect a read-only warning and the writable grant command. Check
   that Downloads stays empty and neither save repeats the request.
4. Run `td-ctl revoke application web Downloads` again. Repeat both
   saves. Expect a missing grant warning with the same command, an
   empty directory and no extra requests.

### SSH and recovery

Run from a committed td checkout with a built release td-builder,
host Git, Linux user namespaces and the td SSH binaries. Set
`TD_FORGE_SSH_BIN` to their absolute directory. This opt-in exercise
needs loopback and enough space for several copies of the td tree.

```sh
TD_TEST_TRUSTED_ROOT=private TD_FORGE_QUALIFY=1 TD_FORGE_SSH_BIN=/bin \
    cargo test --release --offline --locked \
    --manifest-path td-forge/Cargo.toml --test client -- --ignored qualify_td
```

The test imports the tree at HEAD into a disposable history. An agent
clones over SSH and submits a change to `tests/start.sh` with a fixture
record. Two managed workers use separate temporary homes, keys,
main mirrors, scratch directories and reports on the same host. Both
offer a slot before the push. The higher-priority workstation runs the
real bootstrap preflight in the ready sandbox and drains on disable.
The laptop verifies the workstation's report and runs the record check.
Both fetch trusted main with reader keys and remain disabled on restart.
The test compares retained full and record reports, checks refusal
before approval, then approves and lands. One external Git receiver
is unavailable while the other advances. A logical backup and import
restore the reports and require separate mirror reconciliation. Both
receivers must end at the approved tip and pass stock Git's strict fsck.
The roles use distinct keys on one disposable loopback sshd.

To qualify both workers with fresh td guests, prepare the
[trusted guest inputs](td-forge/OPERATOR.md#run-checks-in-disposable-td-guests).
Use the combined private-root and KVM fixture and allow the VM memory
in the per-process test limit. This is an opt-in run on a td builder.
It leaves installed services alone. The disposable submission verifies
the guest OS identity, compiles and runs a native Rust program and
provisions the control plane with `td-builder check list-gates` in
the job sandbox. Each report has a five-minute test deadline.

```sh
TD_TEST_TRUSTED_ROOT=private-kvm TD_RUN_CAPPED_MIB=12288 \
    TD_FORGE_QUALIFY=1 TD_FORGE_SSH_BIN=/bin TD_FORGE_KVM="$kit" \
    cargo test --release --offline --locked \
    --manifest-path td-forge/Cargo.toml --test client -- --ignored qualify_td
```

For a cold build, also prepare a dedicated, idle
[source snapshot](td-forge/OPERATOR.md#run-td-ready-on-connected-builders)
for the tested revision. Use absolute paths for both inputs.
The guests have no network access, and neither has the worker in the
private test root, so what the submission pins is not downloaded: the
source files must already include the pinned Rust, Debian build root and
zlib archives. To show that a guest does get what its commit pins, from a
stand-in for `curl`, run `a_guest_has_the_files_its_commit_pins` in place
of `qualify_td` in the first command above.

```sh
TD_TEST_TRUSTED_ROOT=private-kvm TD_RUN_CAPPED_MIB=12288 \
    TD_FORGE_QUALIFY=build TD_FORGE_SSH_BIN=/bin TD_FORGE_KVM="$kit" \
    TD_FORGE_SOURCES="$sources" cargo test --release --offline --locked \
    --manifest-path td-forge/Cargo.toml --test client -- --ignored qualify_td --nocapture
```

This submission adds Rust tests to the updater, the builder server
recipe and the system profile. They check variant parsing, the builder's
seat assignment tool and its KVM boot grant. The ordinary diff selects
the workspace and updater Cargo preflights, static recipe tests,
evaluator, scoped recipe checks and store gates. Require fresh target
passes for `td-update` and `td-portal-test` in the full report along
with the release evaluator check. Allow the monitor's four hours plus
five minutes for the full check and five minutes for its separate
record check. The submission exercises the system definition. Building
and booting the entire changed system remains a separate exercise.

Run `native-boot-forge` separately for the appliance and whole-disk
recovery path. Neither exercise needs production credentials or
network access to a publisher.

# Main integration runner

On a provisioned host, `td-builder main-integration run`, started from any
checkout of the repository, fetches `origin/main` five minutes after
each pass and runs that head's own `td-builder check recipe-checks
integration` in a detached worktree of its own, under
`~/.local/state/td/main-integration` (or `TD_MAIN_INTEGRATION_DIR`):
every recipe check, unscoped and with the deferral flag scrubbed, then
the oracles once the gates pass. A failed recipe check reds the head
and the oracles do not boot. The runner invokes each head's builder
with the tier arguments and scrubbed environment of the runner's own
build, so a landing that changes those in `main_integration.rs` takes
effect only from a runner built with it: stop the runner; if main's
newest head already has a verdict from it, run `run --once --again`;
then start `run` again. Heads that land during a run are not
queued: the next run takes the newest, so a burst of landings costs one
run. Each head's verdict and log are kept there; a red run prints the
commits since the last green one as suspects. A run killed by a signal
records nothing and runs again; any other failure, the check host's
included, is red, since an exit of 1 cannot say whose. `td-builder
main-integration status` says what the newest fetched main has (pass,
fail, host-gap, running or none yet) and exits 0, 1 or 69 as `run
--once` does, or 3 while it has no verdict. A red one is healed as any
red gate on main is (`ci/revert-suspect.sh`), and `run --once --again`
re-runs the newest head once a red's cause is understood. One runner
holds the state at a time; the system guests take the check host's
memory like any check, so a host of its own keeps it out of the agents'
way. No branch's
`ready` runs it, so the integration boots run after landing: the
selection prints that the tier is deferred to main, and names in its
notes a change to the boot path, which is the crates and files
`BOOT_CRATES` and `BOOT_FILES` name in `builder/src/affected.rs`, a boot
crate's recipe among them. The cost is that a
boot-breaking change is found on main, after it lands. A branch that
expects to touch the boot can run the tier by hand with `td-builder
check integration` before pushing.
