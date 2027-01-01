# Devboxes

A devbox is a persistent td virtual machine on one of the forge's
builders, used for interactive development. The operator creates,
starts and stops devboxes from the forge's site and connects to a shell
in them over SSH, from anywhere the forge is reachable. Inside a devbox
the operator runs their own tools, including a coding agent's CLI
installed under its provider's terms, against a headless td with td's
toolchain. The devbox's own forge grant lets it push branches into code
review.

This document is the target contract for devboxes. td-vmm's public
network, inbound forward and power button exist, and so does the guest
image, coding agent CLIs included ("Coding agent CLIs"), with its boot
check (`native-boot-devbox`, [INTEGRATION.md](../INTEGRATION.md));
whether the server also carries td-sandbox is undecided ("The
machine"). The [browser console](#browser-console) works with existing
devboxes that the operator configures explicitly. The page **Devboxes**
(`?devboxes`) lists the machines that report themselves
([DESIGN.md](DESIGN.md#what-a-machine-reports)), each session with a link and
an SSH command, and the console's machines. Builder management,
the registry and proxy are still planned ("Increments").
The rest of the forge, including check scheduling, is specified in
[DESIGN.md](DESIGN.md).

## The site

The forge serves one private origin, `code.tdlinux.org` on the
production forge. After sign-in, by SSH pairing or passkey (DESIGN.md,
"Paired private review"), the page header offers two sections:

- **Code review**: the queue, PRs, checks, approval, landing and
  mirror progress the review handler already serves.
- **Devboxes**: one row per devbox with its name, builder, state,
  vCPUs, memory, disk size and space used, and the time of its last
  console connection. A details view adds the guest's SSH host key
  fingerprint, the forge grant, the commands to connect and the recent
  lifecycle log. Forms create, start, stop, force off, resize and
  delete a devbox.

Both sections use the same session, origin, form rules and content
security policy. Devbox forms are same-origin POSTs like review
decisions. Deleting a devbox requires typing its name. Builders and
reviewers have no access to the Devboxes section.

## Trust

The operator is the only principal who manages or connects to
devboxes. The forge holds intent: which devboxes exist, where, and
whether they should run. The builder holds the disks and the running
machines, and reports their state.

A devbox runs code nobody reviewed, including foreign CLIs the operator
installs and anything they fetch, with outbound internet access. Treat
the guest as untrusted by the builder and the forge. The KVM boundary,
the network policy below and the absence of host shares confine it.
Nothing from inside a devbox becomes a check verdict, a target input or
a builder input. Its pushes reach the forge only through its own
delegated grant, as any contributor's do, and land only after review
and checks.

A builder hosts devboxes only after local opt-in. The forge cannot
enable devboxes on a builder, raise a builder's devbox budget or name a
path on it.

## Builder enrollment and capacity

Local worker enrollment gains an optional devbox budget: a private
storage directory outside every check input and scratch tree, a vCPU
count and a memory size. `worker settings` reports the budget, the
storage directory's free space and each devbox's state. The forge
receives the budget and state, never the path.

A running devbox reserves its vCPUs and memory from the builder.
Each check slot needs its enrollment's guest memory
([Guest size](DESIGN.md#guest-size)). A check guest reserves no vCPUs:
it takes every CPU and the host scheduler shares them with running
devboxes. The builder offers `min(configured slots, ⌊(memory budget −
running devboxes' memory) / slot memory⌋)` check slots and offers no
slot when memory is short. Starting a devbox never
interrupts a check in progress: a start that does not fit beside the
checks already running is refused with the shortfall, and the operator
retries when a check finishes. A stopped devbox reserves nothing.

## The machine

A devbox boots td's existing server image, with no profile of its
own: its primary account, td-sshd and `td-admin`, on a volume marked a
devbox's ("Provisioning"). The development capabilities that
`td-vm/DESIGN.md` ("Add development capabilities to the existing
image") requires, and remains the authority for, go into that image:
td's Rust toolchain launchers and Cargo (`TRUST.md`, "Rust toolchain
and dependencies"), the linker, Git, td-ssh's client and key tool,
td-mux, td-forge ("Check worker and reviewer") and td's glibc at the
paths a foreign program names ("Foreign glibc programs"). td-builder is not shipped: the devbox builds it from
its own checkout with the image's toolchain, as any clean checkout
does. The owner chose this on 2026-12-20. No graphical stack runs. No
foreign agent payload ships in the image: the operator installs the
coding agent CLIs as the primary account ("Coding agent CLIs").

The owner has said a devbox should not need td-sandbox and deferred
whether the server image carries it; the coding agent CLIs run
without it. On the desktop its
workload accounts need the deployment's principals enrolled at first
boot, root's workspace intake (`td-authd workspace-serve`) and the
default sandbox's unit, and the server runs none of them, so
`td-mux new NAME --here` starts a devbox's sessions, as the primary
account. The guest itself is the isolation `--here` asks for
(td-mux/DESIGN.md, "Already isolated Linux hosts"): the KVM boundary,
the public network and no host shares ("Trust").

The builder builds the devbox base image from its trusted checkout at
the forge's current main, with the same recipe graph as any td image,
and keeps it as an immutable template under its devbox storage
directory. A new devbox gets a private sparse copy of the template
(`td-vm create-native`). Only used blocks take space.

Each devbox has its own persistent disk with td's installed layout, so
it keeps `current` and `previous` deployments and boots one. td-vmm
boots it directly with `--acpi`, not through UEFI firmware, because
only a direct boot may have more than one vCPU (`td-vmm/DESIGN.md`)
and only a direct boot with a control socket has the power button
Stop needs. The owner chose this on 2026-12-20. td-vmm loads td's boot
selector kernel and initramfs, which the builder keeps beside the
template. The selector picks `current` or `previous` from the devbox's
disk and kexecs it, so an update inside the guest needs nothing from
the host. It updates itself like any
td machine: `td-admin update-from-source`, signed releases where
configured, rollback and reboot. Home directories, CLI logins,
checkouts, caches and the build store all live on that disk and survive
stop, start and builder restarts.

The disk size is chosen at creation and can grow while the devbox is
stopped. td's builds need far more space than the 64 GiB check disk, so
the default is a provisional 256 GiB. Revise it from the space-used
column once real devboxes report it. The disk is sparse and td-vmm runs
it with `--pause-on-full`: if the builder's filesystem fills, the guest
pauses instead of losing writes, the devbox reports `nospace`, and a
resume retries the write once space is freed (`td-vm/DESIGN.md`,
"Headless KVM instances"). The builder refuses creation when its devbox
storage has less free space than the template plus a fixed reserve.
The sum of nominal sizes may exceed the free space.

The default machine has 4 vCPUs and 8192 MiB. Creation and stopped
resize accept other values within the builder's budget.

### Foreign glibc programs

A provider's prebuilt CLI built for a glibc distribution names
`/lib64/ld-linux-x86-64.so.2` as its interpreter and finds `libc.so.6`
by the loader's default search. td has neither path, and its own
programs name td's glibc by store path. Every server root therefore
carries td-sandbox's `native-glibc` layout (td-sandbox/DESIGN.md,
"Runtime") under `/lib/native-glibc`: a link to each versioned shared
object of td's glibc, the loader among them, and to gcc-runtime's
`libgcc_s.so.1`. `/lib64` and `/lib/x86_64-linux-gnu`, glibc's first
default directory, are links to `/run/native-glibc`. That name exists
only after the `devbox-glibc` unit, which runs only on a volume
carrying the devbox marker ("Provisioning"), links it to
`/lib/native-glibc` on each boot. `devbox-keys` and rootcheck, and so
td-sshd and every service after rootcheck, run after it. On any other
server both links dangle: a foreign program's interpreter does not
resolve, and td's programs, whose interpreter and run path name the
store, search nothing they did not before. The image's shape check
requires each link packed on a server and none of them on the desktop,
and a server's rootcheck fails a boot that has `/run/native-glibc`
without the marker.

This grants an account nothing it lacked. Any account on any td server
may already run a foreign program by naming td's store loader, and the
layout names only files every td glibc program maps: the links are
root's, in the read-only root or root's `/run`. What the links change is
the ordinary path. A foreign program run by name works instead of
failing, and a td program whose run path misses a library would find
glibc's in the default directory instead of failing to start. So the
marker gates them: the base server, the builder and the forge keep
td's image-root property that a foreign interpreter does not resolve
(`TRUST.md`, "Foreign application payloads"), and only the machine
built for running the operator's foreign tools gives up that check.
The desktop keeps `native-glibc` to its sandboxes.

What the layout does not supply is a library td does not build,
`libstdc++` among them, or a `/usr`.

### KVM

A devbox whose host gives its guests a virtualization extension has
`/dev/kvm`, and its primary account may open it, so the operator can run
td's VM checks there. On each boot the `devbox-kvm` unit, which runs
only on a volume carrying the devbox marker ("Provisioning"), runs
`td-firstboot devbox-kvm` as root. That validates the marker itself, as
strictly as the seed's keys do, and makes the node `root:1000`, mode
0660, only if it is character device 10:232. rootcheck, and so td-sshd,
starts after the unit, so a login finds the node granted. Nothing
requires the unit: without a node it succeeds and says so, and a
failure is logged, leaves the node root's alone and does not keep the
operator out. A server without the marker leaves the node root's, except
the builder variant, which grants it on every boot (`td-svc/DESIGN.md`).

The grant covers the whole primary group, the coding agent CLIs and
everything else the account runs. With it the account can create virtual
machines, run guest code on the CPU's virtualization extension, pin
memory for them, and call the devbox kernel's KVM interface, a large
attack surface toward the devbox's root and, through the host's nested
virtualization, the host. It gives no other device, file or network
access, and a guest reaches only what its VMM, running as the account,
reaches. The host decides whether to offer nested virtualization; the
KVM boundary around the devbox ("Trust") is then the host's nested one.

### Coding agent CLIs

The operator installs Claude Code, OpenAI's Codex CLI and Google's
Antigravity CLI (`agy`) as the primary account, each with its
provider's documented Linux installer, from an SSH login shell or a
td-mux session:

```text
curl -fsSL https://claude.ai/install.sh | bash
curl -fsSL https://chatgpt.com/codex/install.sh | sh
curl -fsSL https://antigravity.google/cli/install.sh | bash
```

Each installs its program under the account's home with a link or copy
in `~/.local/bin`, and updates it there: `claude update` (Claude Code
also updates itself), `codex update` and `agy update`. They are the
operator's programs, not td inputs: no recipe names them and td neither
ships nor pins them. Claude Code and agy are glibc programs and run
through the devbox's glibc layout ("Foreign glibc programs"); Codex is
statically linked. A server login's `PATH` (`/etc/profile`) and a
td-mux session's end in `~/.local/bin`, so each runs by name. The
installers' advice to edit `~/.bashrc` does not apply: td-sh does not
read it.

The installers need `bash` (td-sh), `curl` (td-curl), `tar`, `mktemp`,
`uname`, `sha256sum`, the trust store at
`/etc/ssl/certs/ca-certificates.crt` and a writable `/tmp`; none needs
`unzip`, `gzip`, `xz`, `/usr/bin/env` or `ldd`, which the server lacks.
`native-boot-devbox` ([INTEGRATION.md](../INTEGRATION.md)) proves that
contract offline, fetching nothing: it installs a td-built glibc
program reshaped as a foreign one, its interpreter
`/lib64/ld-linux-x86-64.so.2` and its run path naming nothing, in
`~/.local/bin` over SSH, and runs it by path and by name from a login
shell. It checks `bash`'s `BASH_REMATCH`, those tools, the trust store
and `/tmp`, and runs the program again on the next boot, after `/run`
starts empty. It does not prove the providers' current builds: their
libraries and installers change without td.

Verified by hand on 2026-12-21, on a devbox image built from main under
td-vmm with `--net public`: Claude Code 2.1.353, Codex CLI 0.179.0 and
agy 1.6.1 installed with the commands above, printed their version and
help, ran their update path (each was current; Codex reinstalled its
version) and, started by name in a `td-mux new NAME --here` session,
reached their sign-in screens. Nothing was signed in to, so what runs
after sign-in, an agent's tool calls among it, is unverified.

### Check worker and reviewer

Every server image ships `/bin/td-forge`. On a volume carrying the
devbox marker ("Provisioning") td-svc runs two units as the primary
account, after the network, the other devbox units and boot health:

| Unit | Command | Setup it looks for |
| --- | --- | --- |
| `forge-worker` | `td-forge worker serve` | the enabled profile in `~/.td-forge-worker` ([DESIGN.md](DESIGN.md#desktop-worker)) |
| `forge-reviewer` | `td-forge reviewer serve` | `reviewer.conf` or `sandbox` in `~/.config/td-reviewer` or a directory of `~/.config/td-reviewers` ([DESIGN.md](DESIGN.md#the-reviewer-as-a-service)) |

A unit that finds none exits with success and stays idle, without a
process, a retry or an effect on boot health. `td-forge worker enable`
starts the worker and `td-forge reviewer enable` the reviewer,
neither with a reboot. A setup lives in the account's home, so it
survives an update of the system, and the unit then runs the new image's
`td-forge` with it. A unit that fails is restarted with td-svc's
backoff, from 100 ms up to five minutes. Without the marker td-svc skips
both units and refuses to activate them.

One process serves from each setup, the reviewer's also several reviews at
once if its setup says so (`parallel`), without a second key or setup. The
account can have several reviewers, each with a setup and a key of its own
([DESIGN.md](DESIGN.md#several-reviewers-on-one-machine)). The reviewer's unit
keeps a process for each that is on, and starts one that fails again within a
minute without ending the others. A unit that finds a copy started by hand
waits, and takes over when that one ends.

A unit's processes have what a login of the account has: its groups, so
`/dev/kvm` too ("KVM"), its limits and umask. They differ in two things.
`PATH` is `/bin` alone, so the reviewer also looks for its CLI in
`~/.local/bin`, and they run in the account's session cgroup, which has
no limit, and not in td-sshd's.

[OPERATOR.md](OPERATOR.md#run-the-worker-and-the-reviewer-on-a-devbox)
says how to set them up, watch and stop them.

### Network

The guest runs on td-vmm's public network (`--net public`,
`td-vmm/DESIGN.md`, "Public network"): outbound connections reach
globally reachable IPv4 destinations only, never the `10.0.2.2` mapping
to the host's loopback. The guest reaches the internet, including the
provider APIs and the forge's public SSH address, but not the builder's
loopback services or its LAN. The builder runs it with `--dns` naming
a public resolver, which the guest reaches at `10.0.2.3`, and keeps its
own services off any address the guest could still reach as global, as
that section requires.

td-vmm's inbound forward (`--forward-ssh`, `td-vmm/DESIGN.md`,
"Inbound forward") connects each client of a private mode-0600 Unix
socket in the devbox's directory to the guest's TCP port 22. Nothing
listens on a host network address.

### Provisioning

Each devbox boots its first time with a read-only NoCloud seed
(`td-svc/DESIGN.md`, "Instance metadata") carrying the devbox name as
hostname and the operator's authorized SSH keys for the primary
account. The seed carries no secret and, as instance metadata,
authorizes ordinary login only. The builder writes it from the forge's
create request with `td-nocloud`, the one seed writer td's boot checks
also use, and attaches it only on first boot.

The template's volume carries the root-owned devbox marker
`/var/lib/td/devbox`, which `./build-server-image --devbox` stages. On
a volume with it, `td-firstboot metadata` also keeps the seed's keys
in persistent `/var/lib/td/devbox-authorized-keys`, root-owned, and
the devbox's SSH policy names that file after the seed's volatile one
(td-login/TOKEN-LOGIN.md, "SSH"). The keys therefore still admit the
operator on the boots after the first, which have no seed. A later
seed that offers keys replaces them. A server without the marker runs
exactly as before.

On first boot the guest generates its SSH host key, and the oneshot
`devbox-keys` unit, which runs only on a marked volume, generates the
primary account's `~/.ssh/id_ed25519` for its forge grant. On every
boot the unit writes both public keys to the serial console as
`TD-DEVBOX-HOST-KEY ssh-ed25519 BLOB` and `TD-DEVBOX-PUSH-KEY
ssh-ed25519 BLOB`. The builder reads them from the console it already
drains, and forwards them to the forge with the creation result. The
forge records the host key fingerprint, shows it with a ready
`known_hosts` line, and creates the devbox's delegated agent grant for
the push key (DESIGN.md, "Private Git over SSH"). The grant covers
every branch but main (`refs/heads/`), one per devbox. Private keys
never leave the guest.

The builder generates one devbox administration key and builds its
template with that public key as the image's admin key, as
`./build-server-image --admin-key` does for any server image
(`td-update/ADMIN.md`, "Initial key enrollment"). The key reaches only
the guests' `td-admin` role and can request nothing that role does not
already admit: signed-release or trusted-main installation, status,
rollback and reboot. The Devboxes section offers those through it. The
private key stays in the builder's devbox storage directory.

## Lifecycle

States are `creating`, `stopped`, `starting`, `running`, `stopping`,
`paused` (S3 or `nospace`), `failed` and `deleting`. The builder
reports each transition and the space used. The forge keeps the
latest report, the operator's intent and a bounded lifecycle log.

- **Create** names the builder, devbox name, vCPUs, memory and disk
  size. The name becomes the guest's hostname, so it is one hostname
  label as td-nocloud and td-firstboot admit it: 1 to 63 lowercase
  letters, digits and hyphens, starting with a letter and ending with a
  letter or digit. The forge records the intent, the builder
  copies the template, writes the seed and boots. The devbox is
  `running` once the guest's keys arrive and its SSH answers through
  the forward.
- **Start** boots a stopped devbox if it fits the budget.
- **Stop** presses the guest's ACPI power button (`button`,
  `td-vmm/DESIGN.md`, "Machine control"), which the image answers with
  an orderly poweroff (`td-svc/DESIGN.md`, "The power button"), and
  cuts power if the guest has not powered off within two minutes.
  **Force off** cuts power at once (`td-vm stop --force`), losing what
  the guest had not written back, as a power cut on hardware does. The
  owner chose this order on 2026-12-20.
- **Resize** changes vCPUs, memory or a larger disk on a stopped
  devbox. The guest grows its root filesystem on the next boot.
- **Delete** requires a stopped devbox and the typed name. It removes
  the disk, revokes the devbox's forge grant and keeps the lifecycle
  log. Deletion cannot be undone.

The builder restarts devboxes that were running when its worker last
stopped, in name order, while they fit the budget, and reports the
others as stopped with the reason. A builder that is asleep or offline
shows its devboxes as unreachable, with their last report.

## Connecting

Console traffic is end-to-end SSH between the operator's client and
the guest's td-sshd. The forge and the builder relay opaque bytes and
see no keystrokes or output.

The builder keeps one outbound control session to the forge, a fixed
`serve-devboxes REPO NAME` role bound to the builder's key like the
ready roles. It carries create, start, stop, resize, delete and
administration requests from the forge, and state reports and key
deliveries from the builder, as bounded frames. The builder only acts
on requests that name a devbox it holds or create one within its
budget.

The operator's SSH key gains `devbox-proxy NAME` on the forge. It
generates a random 256-bit stream token, asks the devbox's builder over
the control session to open a stream with it, and waits up to 30
seconds. The builder dials a new outbound session to the fixed
`devbox-stream REPO NAME TOKEN` role, connects it to the devbox's
forward socket and relays bytes both ways. The forge pairs the two
sessions by token, consumes the token, and relays until either side
closes. There is no other inbound path to a builder or a guest. Bound
concurrent streams per devbox and per builder.

Configure the client once, for example in `~/.ssh/config`:

```text
Host *.devbox
    ProxyCommand ssh td-git@code.tdlinux.org devbox-proxy %h
```

`devbox-proxy` accepts the devbox name with or without the `.devbox`
suffix.

`ssh -t alex@issue-42.devbox td-mux attach issue-42` then attaches the
td-mux session, or `td-mux new issue-42 --here` starts one as the
primary account (`td-mux/DESIGN.md`). The session survives
disconnects. `scp`, `rsync` over SSH and Git remotes work the same way. The details view prints
these commands with the devbox's names and its `known_hosts` line.

## Browser console

For an existing devbox, the review handler connects directly to an
SSH endpoint it can already reach. It does not create a VM, open a
listener or set up forwarding. A builder's private Unix socket alone
is insufficient. Keep using direct SSH for terminals whose contents
the forge must never see.

**Trust the forge with the guest account.** The HTTPS gateway, handler
and every signed-in operator browser can see console traffic and
control existing sessions. An interactive shell gives the account's
full authority. Reserve the account for this purpose. Use a separate
key for each devbox, never the operator, publisher or guest push key.
Before enabling access, check passkey enrollment and revoke previous
browser sessions with `revoke-review`.

### Set up an existing devbox

1. Install a td-mux with the `console` command on the devbox. As the
   review handler account on the forge, work in its private
   `--passkeys DIR` directory, mode 0700, on the appliance
   `/var/home/td-git/review-passkeys`. Use trusted stable paths.
   Generate a dedicated identity there, for example
   `td-ssh-keygen -t ed25519 -N '' -f lab.key`. Keep the private file
   mode 0600 on the forge.
2. In the devbox account's `~/.ssh/authorized_keys`, mode 0600, add
   the contents of `lab.key.pub` prefixed on the same line with
   `restrict,command="/bin/td-mux console" ` including the space.
   Confirm the guest host key through an independent trusted channel.
   Write `lab.hosts` in DIR as one line `lab ssh-ed25519 BLOB` with
   that host key. The alias is always the devbox name, even on a
   nonstandard port. Make both SSH files regular, singly linked and
   owned by the handler, at most 64 KiB, with no shared write access.
3. Publish a handler-owned mode-0600 regular file `DIR/devboxes`
   with one link, up to 8192 bytes. The first line is the exact review
   hostname. Each following line gives a unique devbox name (the
   hostname label from Create), account, lowercase DNS name or IPv4
   address and TCP port, separated by single spaces. List up to 16.

   ```text
   code.tdlinux.org
   lab alex lab.example.org 22
   ```

4. From your usual SSH login inside the isolated devbox, start
   `td-mux new work --here`, then press Ctrl-] followed by d.
   Sign in to the forge, open **Devboxes** from the review queue and there the
   browser console, choose **lab** and attach **work**. Select it again to
   refresh. Only detached sessions offer attachment. Use **Older**,
   **Newer** and **Redraw** for scrollback and repaint. **Detach**
   releases the viewer. Exiting the shell ends the session.

The handler reads the file on each listing of devboxes and each SSH
open. A missing list disables new connections. To withdraw access,
remove the entry, revoke review sessions to disconnect existing
viewers and remove the guest's authorized key. Keep these files out of
repository backups. After a review hostname change, verify the new
origin before updating the first line.

### Browser transport

Only paired review serves `?console`. A configured page admits the
embedded script's SHA-256 and same-origin fetch. Each exchange is a
query-free form POST to `/` under the usual 1024-byte limit, origin
and browser session checks. The page lists aliases only. A click
starts `/bin/ssh` in batch mode with a fixed remote command, no PTY,
strict host key checking and the selected identity and pin files.
The SSH connection lasts across requests. The handler holds four
connections in all. Local reads wait up to 1 ms and writes up to
250 ms per call. A stalled writer disconnects. Expire connections after
30 seconds without an exchange or at session expiry, checked every
two seconds. Sign-out and revocation deny further exchanges at once
and the same sweep releases their slots.

`console=open.NAME.HEX` carries the [td-mux opening](../td-mux/DESIGN.md#console-transport).
Each reply gives a fresh 64-hex-digit nonce and up to 48 KiB of
base64-encoded display data (limit before encoding). The next
`console=io.NONCE.HEX` spends it under the same browser session.
Send a piece of the event stream or an empty poll. Close with
`console=close.NONCE.`. Send requests in sequence and reconnect after
a lost reply. Never replay input. Keep keys, display and nonces out
of URLs and logs. The page decodes UTF-8 across replies and paints
the bounded td-mux grid on a canvas, interpreting cursor, erase,
style, application cursor and bracketed paste modes. Guest text
never supplies markup, links or clipboard operations. Use a browser
with canvas, fetch, ResizeObserver and text codecs. Mouse reporting
and text selection are unavailable.

To exercise a real shell through the paired handler and loopback
td-sshd on a td test host, build td-mux, set `TD_FORGE_CONSOLE_MUX`
to its absolute binary path and run
`TD_TEST_TRUSTED_ROOT=private cargo test --manifest-path td-forge/Cargo.toml --test client console_round_trip -- --ignored`.

## Increments

1. The devbox image: the server image on a volume marked a devbox's,
   with td's glibc layout and PATH for the coding agent CLIs, and a
   boot check that provisions from a seed, reports both keys, answers
   SSH through the forward and proves the CLIs' runtime.
2. Builder side: devbox budget in worker enrollment, the instance
   manager over td-vm, slot accounting, and `worker settings` output.
3. Forge side: the devbox registry, the `serve-devboxes` control
   session, `devbox-proxy` and `devbox-stream`, grant creation and
   revocation, and the Devboxes section with lifecycle forms.
4. Administration through the builder's key: update, rollback, reboot.
5. Route managed guests' browser consoles through the builder proxy.
