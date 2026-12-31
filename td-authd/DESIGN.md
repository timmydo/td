# td-authd

This supplies the private channel, fixed terminal launcher and root side of
one-operation token release. The paired compositor invokes its secret session extension for physical
enrollment, release, and a queued credential write. The public write intake
admits only the configured human; it cannot select or acknowledge a prompt. The image
starts it paired with the dedicated compositor and uses its terminal launcher.
The eventual operation policy follows
`applications/privilege-separation.md#elevation` and principle 7: one
named operation, typed and descriptor-pinned arguments, one protected
consent bound to that request, no remembered approval. Protector changes
add fresh hardware-backed authentication under
[`td-install/ENCRYPTION.md`](../td-install/ENCRYPTION.md). Separate
compositor/application identities and exclusive device ownership precede
enabling that path. Its first operations are specified in "Elevation
operations", where `deploy-rollback` is live and the rest a target.

## Portal file preparation

The root-only `prepare-portal-files` startup operation exposes the fixed
human Downloads directory `/var/home/NAME/Downloads` at
`/var/td-portal-files/1000/Downloads`. It changes neither on-disk ownership
nor file contents. A detached, nonrecursive idmapped mount maps filesystem
UID/GID 1000 to portal UID/GID 991 and requires read-only, nosuid, nodev and
noexec mount attributes before publication. This lets FileChooser retain
its bounded Downloads view when the portal stops sharing the human UID,
including files created with mode 0600. It grants no access to the rest of
the human home. Firefox alone chooses in this view (td-web chooses in a
view of the person's home, `applications/portals.md`, "Caller
authentication"), so it exists only
while the workload grant table holds Firefox's `Downloads` row
("Workload grant table"): boot preparation and every Firefox launch
release it when the row is revoked or its source is gone, keep a present
view only while it still shows the source with its required options, and
otherwise publish it again. With the row revoked FileChooser answers that
its Downloads grant is unavailable. The source passes the grant views'
checks ("Application filesystem grants"), a stacked mount included. Both
callers take one lock, a private file in root's private lock directory
below `/var/lib/td/grant-views`, waited for within a deadline, so they
never publish over each other; before publishing, every mount at the
view, a stack included, is unmounted until none remains. A Firefox
launch whose portal sync fails logs it and goes on. The portal does not
receive a mount or namespace descriptor. The empty root-owned destination
directories persist under `/var`, with the mount recreated at boot. This
shared view stays outside reserved private-runtime trees so the jail's
alias refusal does not also reserve human Downloads.

Grant creation and jail admission share `primary_account.rs`: resolve UID
1000 from `/etc/passwd`, require GID 1000 and a canonical `/home/NAME` or
`/var/home/NAME`, and derive the physical home under `/var/home`. The
primary name starts with a lowercase ASCII letter and contains only
lowercase letters, digits, underscores and hyphens (at most 32 bytes).
All rows must have seven fields, unique names and UIDs, canonical decimal u32 IDs,
and absolute home and shell paths. The reader requires newline-terminated
UTF-8 without other ASCII controls, at most 64 KiB, 1,024 records and
4,096 bytes per record. Blank or malformed unrelated rows refuse too.
It refuses account-file symlinks, requires a root-owned regular mode-0644
file (also pinned by the image shape check), compares identity and metadata
after opening, and checks the read length against the opened size.
Configuration publication is trusted root work serialized before sessions;
this reader does not defend against a privileged concurrent file rewrite.
It grants no authentication authority. The stock
account remains `tester`; this lookup alone does not enable account rename.

There are no caller-selected paths, IDs, flags or permissions. Startup uses
the same single-root-thread, no-controlling-terminal and standard-descriptor
admission as the terminal authority. Each path component is opened through
a retained parent descriptor without following links. Root ancestors and
the human home must exclude other writers; Downloads must be directly
owned by human UID/GID 1000. Root owns all destination parents and permits
traversal. Repeated preparation keeps a present view only when it is the
one mount at the fixed mountpoint, shows the same source inode with all
four restrictive mount flags and portal ownership; a view of a replaced or
renamed Downloads, or a stack, is released and published again. Changed
parent metadata refuses. The portal waits for this unit to settle but does
not require its success.
An unavailable grant refuses FileChooser requests; Settings and Secret
remain available.

**The home view.** td-web's chooser reads the person's whole home at
`/var/td-portal-files/1000/home` (`applications/portals.md`, "Caller
authentication"): one detached, nonrecursive idmapped bind of
`/var/home/NAME`, mapping UID/GID 1000 to the portal's 991, read-only,
nosuid, nodev and noexec, so none of the human's own mounts below the
home shows in it and no device node, set-ID bit or program in it works
through it. Each top-level dot-directory of the home present when the
view is published (`.ssh`, `.td`, `.config` and every other whose name
starts with `.`) is covered in the view by an empty read-only
directory, so its name shows and its contents do not; one made after
is not covered until the next publication, and rests, as every deeper
dot-name does, on the portal's rule: it lists no dot-name at any depth
and opens no path holding one. The portal can read the rest of the
home through this view. Only td-web's authenticated chooser request
receives the person's selected files, as read-only descriptors.

Boot preparation and shutdown take the Downloads lock for this view
as well. Both views are attempted even if one fails. Firefox's launches
and grant changes affect only the Downloads view. At boot, before the
portal starts, prepare the home mount under a root-only mode-0700
`.private` directory beside its destination. Require the mapped owner,
source device and inode and all four restrictive flags there. Open
each immediate dot-directory on this nonrecursive clone without
following links, and cover it with a nonrecursive read-only clone of
root's empty directory with the same restrictions. Move the complete
tree to its destination through held descriptors. No stage of a
failed preparation becomes visible to the portal.

The covers may take half of the 1 MiB mount table, each charged 512
bytes and four for each byte of its name (some 900 hidden directories,
340 of the longest names), and the other half is left free before
staging. A hidden directory
name must be UTF-8 without whitespace the kernel leaves unescaped,
so the shared mount table reader can resolve each cover. Exceeding
this limit refuses the home view, and the reason says so. As with the account record, boot
preparation runs before the human session, without concurrent edits.
The names of the covered directories appear in the host mount table.

Each preparation releases any prior tree and interrupted staging.
For release, move the complete tree back into the private directory
before removing the covers. Check each immediate cover's mount ID
through its held directory, move that mount to the fixed private
`retired` destination and unmount it there. Then unmount the private
`stage`. No name from the home reaches the unmount command.

The internal `portal-file-namespace` child also requires root startup and
has only the standard descriptors. Its parent clears the environment,
replaces stdin with a private socketpair endpoint, and replaces both log
descriptors with `/dev/null` before execing the fixed td-authd binary. The
child creates only a user namespace, reports readiness, then waits for its
parent to write the fixed one-entry UID/GID maps with setgroups denied.
The parent retains this unreaped direct child while opening its namespace
descriptor, so the numeric PID cannot identify a replacement process.
Each socket read/write has a five-second timeout. A child guard kills and
reaps the helper on failure; the namespace remains alive through the
retained descriptor after normal helper exit. This IPC carries no secret
or consent and does not use the attention channel.

`mount_sys.rs` confines four fixed calls and descriptor adoption separately
from the channel transport. The compositor does not include this module.
`unsafe/td-authd.md` records the exact syscall numbers, flags and layouts. The
kernel or filesystem refusing idmapped mounts fails preparation; there is
no chmod, ownership rewrite, writable view or ACL fallback.

The fixed root-only `release-portal-files` operation runs after services stop
and before `/var` is unmounted. It accepts no arguments and checks the bounded
mount table. An absent view succeeds, including failed preparation. A present
view invokes the existing td-init `/bin/umount` applet with exactly that path,
from `/`, with a cleared environment, null stdin and stdout and a
stderr tail quoted in its failure, then requires the mount to be absent.
It reports unmount failure; it does not use lazy detach or fall back to
another path. This uses no new raw syscall surface.

## Portal handoff

The root-only `prepare-portal-handoff` startup operation gives the portal
one writable directory for each handler OpenURI.OpenFile copies a file
for, which that handler, and only it, reads (`applications/portals.md`,
td-pdf/DESIGN.md §8.5, "Open with"). The handlers are a fixed table:
Firefox, whose view is always prepared, at
`/var/td-portal-files/1000/Opened`; and td-pdf-view (`pdf`), at
`/var/td-portal-files/1000/Opened-pdf`, prepared only once the image's
application registry (`/etc/td-applications.tsv`) declares it, so an
image without it prepares Firefox's alone. Each directory is `Opened` in
its application's private home `/var/lib/td/applications/UID`, with UID
the active, ledger-admitted assignment. Preparation creates it at mode
0700 owned by that UID when absent, and otherwise requires exactly that
ownership and mode. A detached, nonrecursive idmapped clone maps
filesystem application UID/GID to portal UID/GID 991 with nosuid, nodev
and noexec, and is published at the handler's root-owned view. The
portal therefore sees a private directory per handler and every file it
creates there is that application's on disk; the application's
read-only `~/Opened` grant resolves to the same directory at
`/home/td/Opened`. The human UID and the other applications have no
mapping and no grant, and the application home's mode 0700 keeps them
out of the source. A compromised portal reaches every handler's
`Opened`, as it reaches Firefox's (applications/privilege-separation.md).

Every component is opened through a retained parent without following
links, as above. Repeated preparation accepts only the same directory at
the fixed view with rw, nosuid, nodev and noexec. It uses the existing
namespace helper with the one-entry map of the application's UID to 991,
the existing application mount attributes and the existing publication;
no syscall, flag value or caller-selected path is added. Each handler is
tried whatever became of another's, and the first failure is the
unit's. Firefox and the portal order after this unit without requiring
it, as td-pdf-view's does: an unavailable
view refuses the copies for that handler alone (the portal offers a PDF
to Firefox alone without td-pdf-view's), and the handler still starts.
Only a missing or unreadable directory stops a handler, since the jail
refuses a read-only grant without create whose source it cannot use. An
interrupted creation leaves a root-owned directory, which the next
preparation completes when it is still empty and private, as application
filesystem grants do; a non-empty or wider root-owned remnant is refused
and needs removing by hand. The fixed root-only `release-portal-handoff`
operation runs at shutdown beside `release-portal-files`, trying to unmount
every view prepared with the same fixed-path unmount and checks.

## Private channel

Root td-svc creates the socketpair through `pair-exec`; each peer receives
its endpoint on stdin. Both peers enable kernel credentials and sender
pidfds before their first write, then exchange an exact versioned greeting.
The receiving socket's `SO_PEERCRED` must identify a root creator. This
checks the launch boundary, not the opposite endpoint's eventual holder.

The trusted exec chain must complete this greeting before forking, starting
workers, launching subprocesses, or passing the endpoint elsewhere. The
first greeting pins its actual sender; the transport cannot identify the
intended direct child if trusted startup has already delegated the
descriptor. The channel diagnostic has no process-launch or thread path.
Terminal serving checks startup descriptors before the greeting and launches
children only after it; confinement tests pin that ordering. Every consumer
must enforce the same ordering. The inherited fd 0 remains open and must
never reach an untrusted child. Authentication pins a process, not its
executable: exec retains the pin, and same-uid ptrace would retain its
authority. Dedicated identities and a trusted exec chain are therefore
mandatory before any consumer enables consent.

Sender authentication supplies no protection against an inherited endpoint
reading bytes. A consumer must keep its endpoint exclusive throughout its
lifetime, including after the greeting; no secret or replayable authority
may be sent until that ownership is enforced. Shutdown invalidates every
duplicate, including stdin, deliberately.

Each receive must instead carry exactly one `SCM_CREDENTIALS` and one
`SCM_PIDFD` supplied by Linux for the sending process. The configured peer
uid must match, and the constructor refuses overflow uid 65534 and u32::MAX.
A live pidfd is retained for the whole connection, and its device and inode
identity must match every subsequent receive's pidfd. A reusable PID is
never used to authenticate or signal the peer. After the greeting, a
descendant that inherits the stream is a different sender and is refused. A
dead peer is refused even if bytes remain buffered. Root and the kernel
remain trusted.

Frames contain a four-byte big-endian length and at most 4096 payload bytes.
The greeting and each complete frame have absolute five-second deadlines;
partial reads, writes, and interrupts spend that same deadline. Every
receive is bounded by the bytes remaining in the current frame and validates
its own ancillary identity. This relies on Linux AF_UNIX delivering
stateless sender credentials and pidfds on every fragment, including a
partial read of one socket buffer; it is a hard kernel dependency, not a
portable stream API. Any protocol, identity, transport or liveness failure
permanently closes the channel, and a receive that fails, partway through
a frame or after all of it, first zeroes the bytes it read, since a request
may carry a PIN. There is no reconnect on an existing endpoint.
A frame whose completion this channel observes after its deadline is
refused even if the last bytes arrived before it: success is bounded by
observation, not kernel arrival time. This rule is the channel's own; the
login supervisor's last look at its operation deadline ("Login-key
operation supervision") concerns the private worker, not this channel. A send error may follow partial or complete delivery, as with
any stream; it is never permission to retry an operation.

All installed descriptors are owned before an ancillary-policy refusal. The
bounded walk collects recognizable rights and pidfds even after an
unsupported record; truncation and malformed data then drop every collected
owner. Broken framing stops at the last trusted boundary. Linux supplies
conforming control framing, installs a distinct descriptor number for each
delivered owner, and closes rights that do not fit. No received descriptor
is exposed to an operation or caller; only the admitted peer pidfd survives.

## Raw boundary

Linux x86-64 only. One function-scoped syscall instruction carries
recvmsg(47), setsockopt(54), getsockopt(55), and poll(7). The socket options
are fixed to SOL_SOCKET: SO_PASSCRED(16)=1, SO_PASSPIDFD(76)=1, and
SO_PEERCRED(17), with an exact twelve-byte credential result. Receive always
sets MSG_CMSG_CLOEXEC and uses one borrowed byte slice plus 128 aligned
control bytes. Poll asks POLLIN on one borrowed pidfd with timeout zero; any
returned event or error refuses liveness. One other function-scoped
allowance adopts freshly installed nonnegative descriptors into OwnedFd.
Linux SCM_PIDFD carries a nonnegative installed fd or a negative errno; the
latter is refused before adoption. MSG_CMSG_CLOEXEC additionally covers
refused rights; the behavioral pidfd test proves the pidfd itself is
close-on-exec, as Linux already guarantees. Safe std owns all other I/O,
duplication, timeouts, shutdown, metadata, and closes.

Confinement tests enumerate production source files, pin both allowances and
their bodies, all four syscall numbers, socket options, ABI sizes, and
wrapper call sites. No caller-selected option, raw descriptor, pointer, or
signal is exposed. Any expansion amends this document and UNSAFE.md in the
same landing.

## Proof

Kernel tests exchange frames between separate processes over an inherited
socketpair, distinguish its creator from the message sender, reject a child
that inherits an authenticated endpoint, and reject buffered data after peer
death. Refusal tests cover credentials, unexpected rights, truncation,
bounds, and partial frames. Host diagnostics are not a target-kernel or boot
claim; the target recipe runs the same transport fixtures compiled with its
target toolchain. The production `channel-check` entry point is a diagnostic
and exports no operation. Its ping loop also expires after five idle
seconds; a diagnostic peer must drive it within that deadline. Its stdout
marker is the pass signal; all exits, including peer shutdown, fail the
paired lifecycle. It requires a root-created, unnamed socketpair on stdin;
there is no shipped bypass for a different creator. Tests exercise other
creator uids only through a private constructor.

The Linux 7.3.11 source pins the relevant kernel behavior in `net/core/scm.c`
(`scm_pidfd_recv`) and `fs/pidfs.c` (`pidfs_init_inode`): the received
descriptor identifies the sending task and each pid owns its inode identity.
Polling the retained descriptor rejects death before any numeric PID could
be reused. The supported runtime is td's configured Linux 7.3.1 or newer,
with pidfs, not every kernel that happens to accept SO_PASSPIDFD. Tests
compare pidfd inodes for distinct processes independently of credential
equality, so anon-inode pidfds on older hosts fail rather than silently
weakening the pin. Unsupported host kernels fail the tests rather than skip
them. The x86-64 `SO_PASSCRED` value is 16, as the pinned UAPI header
specifies.

## Principal registry prerequisite

The identity cutover uses one immutable `/etc/td-principals.tsv` table
shared by the trusted launcher, broker, provisioner, and secret authority.
UIDs are explicit assignments retained across deployments, never derived
from row order or application names. A session row binds a human account to
its dedicated compositor, broker, and portal identities; an application row
binds that human account and the deployment's installed application name to
a distinct external uid/gid. All application namespaces still present
uid/gid 1000 internally. Root launches the unprivileged jail at the assigned
external identity, so its existing single-entry self-mapping needs no
separately privileged id-map daemon.

The canonical format begins `td-principals-v1` followed by tab-separated
rows:

```
session<TAB>human-uid<TAB>compositor-uid<TAB>broker-uid<TAB>portal-uid
notebook<TAB>human-uid<TAB>notebook-uid
application<TAB>human-uid<TAB>application-name<TAB>application-uid
```

Session rows precede notebook rows, which precede application rows. Each group is sorted by numeric human
uid, then application name for application rows. Human uids are 1000 through
65533, dedicated service uids are 1 through 999, and application uids are
65536 through 2147483647; gid equals uid for each dedicated identity. Zero
and the usual overflow ids are excluded. These parsers admit 65532 and 65533,
which a human account must never take: they are td-disks's identify worker and
td-svc's Ctrl-Alt-Del sentinel, whose uids nothing else may hold. Only uid 1000
is provisioned today. The producer must also reject any
assigned uid/gid already occupied by another system account. The parser
independently rejects duplicate service/application assignments, unknown
session owners, noncanonical decimal spelling, duplicate or unsorted rows,
and invalid names. It bounds the whole table to 64 KiB and 256 principal
rows, and admits only ASCII application names up to 64 bytes with a leading
lowercase letter and remaining lowercase letters, digits, dots, hyphens or
underscores.

The table contains identity, not authority to execute an arbitrary program.
A launch request names only an installed application. The authority selects
its immutable package and account from compiled deployment configuration; no
caller may select an executable, Unix identity, state directory, or cgroup.
Terminal arguments remain literal unprivileged application arguments. The
image activates these identities together with private state ownership and
credential/socket admission. The typed launcher consumes that reservation;
this identity parser grants no token consent.

The live reader pins the root-owned `/etc` directory and opens only the three
fixed children `td-principals.tsv`, `passwd`, and `group`. Each
directory excludes unprivileged writers. It refuses leaf symlinks, bounds
reads, and requires single-link root-owned regular files: mode 0444 for the
principal table, and no group/other write or special mode
bits for passwd and group. Nonblocking open prevents malformed FIFOs from
hanging admission. A broker or portal sharing the human or an app uid would
remain vulnerable to ptrace and message forgery, so their identities are
separate in the same table.

The image recipe runs `td-firstboot check-principals ROOT` before packing,
using the same parser and account checks. This read-only diagnostic pins the
selected staging tree and requires its files to share its owner's uid and
gid; the build sandbox uses its build identity, and the image packer
normalizes ownership to root. It never enrolls identities or writes state.
The live enrollment path always requires root ownership. The current image
declares one graphical session for uid 1000; adding another passwd account
does not implicitly create a second graphical session.

`td-firstboot stage-primary-name ROOT NAME OUT` is a preparation-only
consumer of the same staged account validation. It validates name
collisions, complete membership and the resulting renamed tables before
writing a new private `OUT/etc`. It copies the reservation table unchanged
and preserves credential/lock fields and numeric IDs, changing only the
primary name, canonical home and matching group/member references. Its
files have exact passwd/group 0644 and reservations 0444 modes;
its output root is 0700 and its `etc` directory 0755, independent of umask.
Both remain outside the live account view. Staging requires a
consistently owned parent without other writers and refuses an existing
output. The invoking uid/gid must match the source owner, and `/proc` must
be mounted for descriptor-relative access. Only a successful, synced
staging result may be consumed; failure
can leave a private partial output. This is neither enrollment nor live
account publication, and grants no session or authentication authority.
The caller must verify the source deployment and serialize any eventual
activation before account consumers start.

Account files have bounded, newline-terminated records: passwd has seven
colon-separated fields and group four, group with `x` in its password field
and passwd with td-login's marker in its own. Comments, blank records, extra fields, duplicate names or
IDs, and noncanonical numeric IDs are refused. These are immutable generated
account databases, not the unrelated mutable `/etc` identity symlinks. An
invalid account edit therefore fails image construction and firstboot.

GID 978 is reserved for physical browser keys with the same account
and registry exclusions as GID 983.
The render group `td-render` is a numeric reservation, GID 983
(`workload_accounts::RENDER_GID`). td-firstboot's staged and live
principal checks reject that primary GID in passwd and any group
row at that GID. Parsing the registry rejects a service reservation
that would use it, including a retired one.
Keeping it out of the account files leaves the spelling available as
a human name and prevents static membership. The graphical session,
the paired compositor service, the web browser wrapper and the conditional Firefox launch can
receive this group (`td-login/threat-model/account-database.md`).

The current consumer is td-firstboot's explicit `--enroll-principals`
mode. It requires the default persistent state directory and all four
root uid and gid fields. Before reporting machine identity or
provisioning applications, it loads the immutable table and reserves its
identities in `/var/lib/td/principals.tsv`, a notebook's in
`/var/lib/td/principals-notebooks.tsv`. The image enables this mode
at sysinit. These are reservations only: it creates no accounts and
changes no running uid. Every reserved uid/gid is checked against the
complete current passwd and group tables, including retired
assignments. A future activated account must use the canonical name
`tdc<owner>`, `tdb<owner>`, `tdp<owner>` or `tdv<owner>` for compositor,
broker, portal or notebook. A workload account, an application's or a sandbox's, is no passwd
entry: it is the workload account ledger's row (below), and passwd and
group must hold no entry of the `tda<digits>` or `tdw<digits>` form, none
at a uid or gid in the ledger's ranges
(65536 through 163839) and none at a retained application reservation's
uid. Its primary gid equals uid,
shell is `/bin/false`, and password field is exactly `!td-service`; it has
no supplementary membership and its primary group exists and admits no
other members. Aliases, shared primary gids, missing active human owners,
duplicate account records, and human-login password classes fail enrollment. The
image generator validates these same tables with the provisioner's
parser. A registry row alone does not activate a service. The image
consumes the compositor assignment through its paired root authority;
the broker consumes UID 992 through its service-only login path and
protected runtime. The portal account `tdp1000` consumes UID/GID 991 and
its private `/run/td-portal/1000` runtime. Firstboot transfers
credential files and volatile release ownership to it. Stock
applications consume their assigned service accounts, private state and
runtime in one cutover. The paired compositor may enter its inert
credential and channel startup at its reserved UID before ledger
admission; the authority verifies the ledger before allowing device
access, worker creation, or human terminal launch. A failed firstboot
unit settles ordinary service ordering; the broker requires its success
explicitly. Ordering alone is not authorization. The boot oracle
requires the exact `TD-PRINCIPALS-ENROLLED` line on every successful
boot. Retired human accounts may disappear while their service and
application reservations remain.

The canonical table parser and reservation union live in
`engine/src/principals.rs`. td-firstboot includes that dependency-free source
and owns file validation, account checks, locking and persistent writes.
Registry maps remain private and have no unchecked constructor or mutable
accessor. Session and application row values are plain data, not authority
tokens: an admission consumer must obtain its assignments from a Registry
parsed from an authorized input. This shares source implementation, not Rust
type identity between separately compiled programs. The engine and host
provisioner compile the parser/enrollment fixtures; the target provisioner
recipe stages the same source and executes those fixtures.

The ledger retains the union of every successfully enrolled deployment,
including removed applications. Reassigning a tuple or reusing a retired uid
fails boot provisioning. A malformed existing ledger is never reset. A
separate, never-renamed lock serializes writers; a private staging file is
synced and renamed through a held directory descriptor, then its directory
is synced. Interrupted staging is removed only after its descriptor proves
it is a private, single-link, bounded regular file owned by root. Scratch
inspection uses O_PATH so an interrupted creation with masked owner bits can
be handled. The empty stable lock permits only owner read/write mode bits;
it is normalized through its pinned descriptor before blocking lock
acquisition. Staging with those same private mode bits may be removed.
Published ledgers still require exact mode 0600 and are never repaired.
Initial ledger and scratch opens refuse symlinks, and every directory is
root-owned without unprivileged writers. Once opened, directory identity
survives a rename. The persistent ledger is not an alternate source of
active applications: only the current immutable deployment declares those.
Root and deployment configuration remain trusted; these checks catch
accidental UID recycling, not a root attacker rewriting the ledger.
The image's own table holds no application row: an application's uid is
the workload account ledger's. Retained application rows stay, from
deployments before it, and seed that ledger; enrollment refuses an image
table that reserves an application.

### Application runtime preparation

For each installed and validated application assigned a service UID, firstboot prepares
`/sys/fs/cgroup/td-app-APP_UID` after private state conversion, before its
state-ready and enrollment markers. It requires one writable cgroup2 mount
at the unified hierarchy root, binds its major/minor device to the opened
hierarchy's metadata, and requires the cpu, memory and pids controllers
already enabled there by td-svc. It never changes the system root's policy.
An unavailable controller, foreign owner, redirected path, live descendant
or threaded cgroup fails firstboot before machine-id and host-key
provisioning as well as withholding enrollment and dependent services.
The supervisor's independent console-start guarantee remains in force.
All operations use safe filesystem
I/O through retained directory and control descriptors. Startup before any
human/application process and a root-controlled mount hierarchy are trusted.
This is not live cgroup repair or a credential-switch authority. The
preparations outside sysinit are an allocation's, an install's for an
application and root's for a sandbox's `td-workload-UID` ("Workload
account ledger"), each of which delegates only a cgroup that is absent or
an interrupted root-owned creation, never again one already delegated to
the account.

The app delegation is an empty domain cgroup. Firstboot enables and reads
back its three controllers, creates an empty domain `session` leaf without
subtree controllers, and requires that leaf and its subtree-control/type files to remain
root-owned. An existing app-owned leaf or subtree control refuses; it is
never reclaimed as a repair. The app owns the
leaf's cgroup.procs/cgroup.threads and the delegation's cgroup.procs,
cgroup.threads and cgroup.subtree_control. Directory ownership is published
last, after every control assignment reads back. The kernel hierarchy is
volatile; repeated pre-session preparation accepts those same assignments
but refuses populated subtrees. No limits are written here: td-jail applies
its immutable per-instance policy in siblings of session.

Firstboot then prepares root-owned mode-0755 `/run/user` and app-owned
mode-0700 `/run/user/APP_UID` using the existing pinned runtime provisioner.
An existing published runtime with wrong ownership or permissions refuses;
only interrupted root-owned creation is completed. No socket is created.
Every declared application consumes this preparation, including mail and
news on their carried accounts 65537 and 65538. Each has its own runtime
and fetch daemon.

On the desktop, before any application's, firstboot prepares the Flathub
runtime account's delegation the same way: `/sys/fs/cgroup/td-runtimes`,
delegated to `td-runtimes` (UID 998), with its root-owned `session` leaf,
so td-app running as that account for "Runtime cache operation" below
lands in a cgroup of its own rather than in root's request's. It also
prepares that account's home, the runtime store root
`/var/lib/td/runtimes`, as for a notebook's: created below the
root-owned `/var/lib/td`, owned 998:998, mode 0755 exactly, an existing
one with another owner or mode refused and only an interrupted root-owned
creation completed. No `/run/user` runtime is made for it.

Before dropping credentials, td-login selects `td-user-1000/session` for
the human, `td-runtimes/session` for UID 998,
`td-app-APP_UID/session` for the reserved application UID range and
`td-workload-UID/session` for the sandbox and workspace range ("Workload
account ledger"). The
kernel enforces placement and td-login reads membership back. Its
ordinary placement failure remains a diagnostic for console recovery;
the application launcher must require the expected membership after the
credential switch. UID selection creates no account, cgroup or privilege.

### Application state preparation

An activated application account's home must be exactly
`/var/lib/td/applications/APP_UID`. td-firstboot, td-authd and td-jail each
derive it from the uid, and no passwd or group entry may name the account.
Its ledger row alone creates no application state or runtime.
Every declared application runs as its ledger account. Mail and news use
65537 and 65538, with private homes and runtimes. Firstboot provisions
missing configuration templates in the human's `.config/td-mail` and
`.config/td-news`, preserving existing files. Explicit grants expose
only the matching application's directory read/write; mail also receives
Downloads. Old private configuration and plaintext password files are
never used as a fallback for those human configuration files.

Mail and news may already have an older private home beside their active
human-owned `.td/app/NAME`. Before either account or the human starts,
under `.migration.lock`, firstboot validates the active tree, then moves
any previous private home whole to
`applications/.mail-news-transition/NAME/previous-home`. The transition
parent and each NAME directory are root-only mode 0700; no archive is
merged or overwritten. Active human state is then migrated by the bounded
walk below. Without active human state the existing private home is kept.
Root-owned, single-link, empty mode-0600 `prepared` and `done` receipts
are synced before creating the replacement home and after publishing it,
respectively. An archive without `prepared` resumes after its rename;
`prepared` without `done` resumes home preparation. After `done`, even a
missing private home is recreated without importing a later human tree.
Before `done`, firstboot also moves the selected home's private `config`
directory, if present, to `previous-config` beside the receipts. This
preserves old settings and plaintext passwords without exposing them under
an absent, refused or revoked human configuration view. It never overwrites
an archive; a crash after this rename resumes with no source. The jail
creates an empty private config directory on its next launch. After `done`,
subsequent private configuration is left alone.
These receipts are validated on every preparation. Rolling back to a
human-account deployment does not export the new private state back.
Firstboot separately creates a missing portal credential store, owned by
the portal account, so secure-attention enrollment has an empty store to
open. It inserts no placeholder mail credential and releases no key.

When a deployed application uses its service account, firstboot prepares its home
after checking the durable registry and before reporting enrollment success.
It requires the configured human migration home for that application's
owner. The image invokes `td-firstboot provision --application-primary`,
which resolves the shared validated UID/GID-1000 account before any
provisioning write. Its canonical `/home/NAME` becomes the migration source;
missing or malformed account data fails without a fallback. The explicit
`--application-home DIR --application-owner UID:GID` pair remains available
for root configuration and fixtures, and cannot mix with the primary
selector. The current invocation configures one human home and refuses a
deployment with active applications for another owner. This is a
sysinit operation before human or application processes start, not a live
ownership conversion. Root configuration and that startup ordering are trusted.
It does not revoke descriptors or historical copies from an earlier session.
Unlike optional template provisioning, failed active-account preparation is
fatal to firstboot and withholds enrollment success and dependent services.
It must never authorize launch against an unconverted state tree. The image
currently has one human session; multiple active owners need a provisioner
configuration naming each migration source before that deployment can boot.
A refused source remains available for correction from a previous deployment;
an I/O-interrupted moved tree may require root offline repair. No fallback
silently creates a fresh app profile or discards existing data. Human UID and
GID may differ; the application account uses its assigned UID for both.
The stock /home link and private state share the persistent @var subvolume.
Cross-filesystem rename is unsupported and refuses before moving data.

The persistent applications parent is root-owned mode 0755. A stable,
root-owned, single-link, empty mode-0600 `.migration.lock` serializes home
conversion writers with an immediate busy refusal. It is acquired per home, not across template provisioning or credential
writes. It is never renamed or removed.
Interrupted creation may normalize missing owner mode bits on this validated
empty lock. Root must not replace a live lock or change the mount hierarchy.

Only an account of the carried block (65536 through 66559, "Workload
account ledger") can have legacy state of the human's, written when the
application ran as the human, so boot migrates only into one of those.
An account allocated at install, while the human's session runs, gets
its home from the same code with no migration source: an empty
`.td/app/APP` and nothing of the human's, published to the account the
same way, and boot's preparation of such an account is the same, never a
migration, even over the install's interrupted root-owned home. A
published home's contents are left as they are, so a reinstall finds its
state, and the next boot's preparation finds it published and returns.
The account may change its own home's mode; every preparation of a
published home, boot's and an install's, sets it back to 0700 through the
unfollowed descriptor rather than refusing, so an application cannot
make its next boot or install fail that way. The human's
inodes in an unpublished home, which only an interrupted migration
leaves, are refused by a preparation that migrates nothing. A new row
never takes a uid with a home, `td-app-UID` cgroup or `/run/user/UID`
left ("Workload account ledger"), so its install finds none; as a
defence, an install that added the row still refuses any existing home,
and any cgroup or runtime directory the account owns.

Each new home stays root-owned mode 0700 until its entire conversion is
synced. Firstboot validates the existing human `.td/app/NAME` tree without writes,
then moves its directory into
that home, through retained source and destination directory descriptors.
It keeps the jail's `.td/app/NAME` layout. It never copies or merges a second
tree over existing state. A published app-owned home is complete (its mode
restored to 0700 when the account changed it);
later human recreations of the old path are ignored. All supported launches
must use the private home when the image activates the account.

Conversion preserves regular-file bytes and permission bits, changes UID/GID
to the reserved app identity, and syncs files and directories before
publishing home ownership. It preserves symlink text without following it;
only the link's owner changes. Special files, hardlinks, foreign owners,
cross-device trees and setuid/setgid bits are refused. Traversal is bounded
to one million entries and depth 64. A preflight refusal leaves the human pathname and ownership intact.
A later I/O failure during conversion leaves the moved tree behind
the root-owned home; it is not discarded. Failure before the move does not
claim removal of human access. Same-device bind aliases and previously open
descriptors are excluded by the trusted pre-session startup assumption,
not detected by the device-number check.

Restart accepts partially converted app-owned children under the root-owned
home, including converted scaffolds and an interrupted empty creation with
masked permissions. An unpublished empty destination does not override an
existing legacy tree: validation and rename are retried first. It never repairs a published app-owned home's contents.
The terminal configuration provisioner then writes only each application's
own template into its private home. Credential records retain the logical
human UID and the portal file owner; an application UID never becomes the
credential-store identity. No account, launch or FIDO consent is enabled by
this preparation support alone.

Recovery of this non-secret ledger is an offline maintenance operation, not
token recovery or an authorization bypass. Stop all enrollment writers
before repairing a scratch file; unlinking a live lock would split writer
serialization. A corrupt ledger requires a backup preserving every reserved
assignment, or reconstruction from complete deployment history and retained
state. Never reset it to the current table or prune retired rows. If the
union exceeds its bounds, raise the format's reviewed bounds in a deployment
update; overflow never silently drops reservations. Without a complete
ledger, keep the application UID launcher disabled. Console recovery does not
make an unverified deployment pass the boot oracle.

## Workload account ledger

Every workload account (WORKLOADS.md, "Accounts") is a row of one ledger,
`/var/lib/td/accounts.tsv`, root:root mode 0644 in the root-owned 0755
`/var/lib/td`. It holds only each account's kind, name and uid. The mode is
a trade: every local uid, applications' included, can read the name of
every application ever installed, removed ones included, and every
sandbox and workspace name; in return the readers coming next need no
privilege to resolve an account. The canonical format begins
`td-accounts-v1` followed by tab-separated rows sorted by kind, then name:

```
KIND<TAB>name<TAB>uid
```

`KIND` is `application`, `sandbox` or `workspace`, and allocation writes
all three. v1 parsed workspace and sandbox rows before anything wrote
one, because a deployment that rolls back must
still read the ledger a later one extended. Any further kind or format
change is `td-accounts-v2`, landed in two steps: first a deployment that
reads both versions, then one that writes v2, which may not ship until
the reader is the oldest deployment an install can retain as `previous`.
Names follow the principal table's application name grammar above, under
each kind; a sandbox and a workspace
may share a name, never a uid. Application uids are 65536 through 98303;
sandbox and workspace uids share 98304 through 163839. The application
range's first 1024, 65536 through 66559 (`CARRIED_UIDS`), are the carried
block: the image's carried rows, the reservations that predate the
ledger (Claude Code's 65539) and the uid of any application a later
image ships, which takes a carried row from the block. Allocation draws
from 66560 through 98303 (`ALLOCATED_UIDS`) and never enters the block,
so no carried row a later deployment adds and no reservation a
rolled-back one retains can meet a uid an install took. Both lie inside
the principal table's application range (65536 through 2147483647), which
still bounds its retained rows, and clear of 65534,
65535 and every other uid td assigns; a subordinate id range, should td
ever allocate one, belongs above 163839. The parser refuses an unknown
kind, a uid outside its kind's range, noncanonical decimal spelling, an
invalid name, unsorted rows, a name held twice under one kind and a uid
held by two rows. It bounds the ledger to 4096 rows and 256 KiB, a 64-byte
average row, with the same headroom reason: a bound a later deployment
outgrows strands the rollback. Allocation, not the parser, bounds
sandbox and workspace rows together at 2048 (`WORKLOAD_ROWS`) and each
kind at half of that, 1024 (`WORKLOAD_KIND_ROWS`): any program running
as the human can have root allocate a sandbox under any name through
root's workspace intake, so cycling names would otherwise spend every
row and leave no application install or carried row a place, and one
kind's names would leave the other kind none, td-agent's workspaces none
once sandboxes were cycled. Applications keep the rest of the row and
byte bounds (with long names the 256 KiB bound binds first, still far
above the declared Flathub set). An existing row is returned at any
count, and a ledger already holding more still parses.

At a bound that sandboxes fill, a new sandbox, or a workspace where the
joint bound is reached, takes the place of the sandbox deleted longest
ago, by its mark's time, in the one write of the ledger that adds it, so
the bound is on the sandboxes that exist. Its uid is the lowest free one
above every row of the two kinds. Such a sandbox must have
nothing left: its home holds root's deletion mark alone, its scratch
tree its own four directories, empty, or is absent, the grant table
names it nowhere, no process holds its uid, no mount names it, it has no
runtime directory, and its delegation, removed at that point, held
neither a process nor another cgroup than its leaves; one that stays
keeps those too. Anything else, or anything that
cannot be read, keeps the row, and with no such sandbox the allocation
is refused, saying to delete one or, for those deleted since the last
start, to restart. A crash after the write leaves the new row, which the
next try completes as any interrupted allocation. Root's intake runs one
creation at a time, from its look at the slot to the mark's removal, so
none finds a sandbox whose row another gives away.

The emptied home stays, with its mark, so allocation, this deployment's
and an earlier one's, never gives that uid again: a number is given once.
The launcher encodes a sandbox as a two-byte offset from 98304.
Readers accept the entire interval, including rows created after an
upgrade and retained on rollback. New assignments stay at or below
131071 until the oldest possible previous deployment reads through
163839. Empty homes must still reserve their numbers across rollback.
The issuing range holds 32,768 creations of a sandbox that took a new
number, deleted ones included. `td-sandbox create` says so once three
quarters are used, and past the last a new sandbox is refused, while
those that exist, and names whose row still stands, keep working.

Every check that a uid is an application's uses the ledger's application
range, 65536 through 98303 (`APPLICATION_UIDS`): td-login's and td-jail's
cgroup delegation, td-jail's private-home check, td-authd's launcher and
allocation replies, the consent codec's credential target (a data-only
copy td-authd's tests hold equal) and firstboot's state and runtime
preparation. Only the principal table's parser keeps its wider range,
for retained rows. A sandbox's or workspace's account is named
`tdw<uid>` (`WORKLOAD_ACCOUNT_PREFIX`), one form for both kinds, since
they share a range, and its delegation is `td-workload-UID` beside an
application's `td-app-UID` (`delegation`, by range). No
passwd or group entry may hold a uid or gid anywhere in 65536 through
163839 (`LEDGER_UIDS`) or take the `tda<digits>` or `tdw<digits>` form
(`ledger_account_name`); the ledger reader's file shares both with
td-login, td-firstboot and td-ssh, and the server check's reserved name
prefixes take the application and workload ones from it.

The ledger narrows the principal table in two ways. Its application uids
stop at 98303, and its rows are keyed by name alone, not by human owner.
A retained principal table whose application row lies above 98303, or that
gives one application name to two owners at different uids, therefore
refuses the boot; serving more than one human with applications is a later
decision. The image build's `td-firstboot check-principals` refuses an
image table that holds any application row, and an application the image
declares (`/etc/td-bus-applications.tsv`) and ships in the image without
a carried row, since nothing allocates one at boot. A Flathub declaration
(`flathub_app::FLATHUB_SOURCES`) needs none: td-authd allocates its row
when td-software installs it.

An application's row is never removed: a removed one keeps it, so a
reinstall gets the same uid and no uid is ever reused. A lost ledger,
restored offline from a copy missing later rows, forgets those
allocations, but no allocation re-issues a uid whose home remains under
`/var/lib/td/applications` or `/var/lib/td/workloads`, or whose scratch
tree, cgroup or runtime directory remains; the forgotten account's state stays there,
owned by its uid, for that offline repair to restore. The ledger is
assignment data, not authority: which workloads are installed and what
they may do stays with their declarations and grants.

`engine/src/workload_accounts.rs` holds the dependency-free parser,
encoder, seed and allocator; td-firstboot includes it and is the ledger's
one writer, at boot and when root allocates (below). Under the
principal ledger's lock its `--enroll-principals` mode merges
the reservations, then seeds the account ledger with the rows the image
reserved before it existed (firefox 65536, mail 65537, news 65538, web
65540, pdf 65541) and every application row the retained reservations hold, a
retired application's included, such as a former install's Claude Code at
65539. Both are computed and checked before either is published, so a
seed that would give a name another uid, or a uid to a second name,
refuses the boot and changes nothing; then the reservations are
published, and the ledger after them. Seeding is idempotent. The ledger
is published like the reservations, through staging (`.accounts.next`)
synced and renamed through the held directory, at its public mode; an
existing ledger must be a single-link, bounded regular file of exact mode
0644 owned by the directory's owner and group, opened without following
links. Interrupted staging is removed only when it is a single-link,
bounded file holding no mode bits beyond 0644.

A malformed, foreign-owned, wrong-mode, linked or oversized ledger refuses
the boot and is never reset. td-boot's rollback to a deployment older than
the ledger ignores it. Otherwise repair is offline, as for the
reservations above: restore a copy holding every row, or rebuild it from
complete history; never drop a row, and keep every application launcher
disabled until it is whole.

The ledger is the one source of an application's uid. Its readers share
`load` in the same file, which opens `/var/lib/td` without following
links, requires it root-owned and writable by no one else, and admits
the ledger only at the published shape above. To a launcher, a credential
binding or a check (`app_policy::load`) a missing or malformed ledger is
an error, never an empty ledger:

- td-login's `exec-service-as tda<uid>`, and `tdw<uid>` for a sandbox or
  workspace row, resolves the name from the ledger alone
  (`td-login/threat-model/account-database.md`).
- The application policy (`td-busd/src/app_policy.rs`) joins the image's
  declarations, `/etc/td-bus-applications.tsv` at
  `td-bus-applications-v2`, a `NAME CLASS OWNED` row per application with
  class `service` (runs as its own account) and no uid; `personal`
  declarations are refused. The join uses the ledger's application rows. An
  application is active when the image declares it and the ledger holds
  its row. The broker, td-portal, td-jail, td-compositor, td-audio,
  td-authd, td-secret and td-firstboot include it. A loaded policy reads
  the ledger at start and, on a miss (an uncovered uid in the application
  range, or a declared application without a row), inspects the file
  through the pinned directory and reads it again only when its device,
  inode, size, modification or change time differ from the last read or
  attempt. Publication renames a new file into place, so a row published
  just after any miss is seen by the next one; a stream of misses against
  an unchanged ledger costs one inspection each and no read. A failed
  read is retried once the file changes. The fresh ledger is adopted only
  when it extends the one held: a deleted sandbox's row alone may go, its
  uid nobody's, the sandbox and workspace rows no fewer and the newest uid
  above all it held, so an earlier copy or one
  that drops or moves a row otherwise is ignored, with one line on stderr. Neither
  an undeclared name nor a uid outside the application range causes a
  read.
- The long-running session services, the broker, the compositor, the
  portal and the audio daemon, load it with `load_session`: a ledger they
  cannot read at start leaves them running with no application rows, says
  so on stderr, and is read again once it changes, so a damaged ledger
  refuses every service application without taking down the human's
  session. Their declarations stay strict.
- td-authd's credential intake and td-secret's private write bind the
  ledger's uid of a declared application; td-firstboot's
  `check-launch-application` selects the launch uid from the policy and
  refuses when a retained reservation names the application at another
  uid, and `allocate-application` applies the same admission before it
  publishes; per-boot preparation iterates the declared service
  applications the ledger holds.

An application's row is allocated when td-software installs it.
td-authd's `application-cache OWNER APP install` ("Application cache
operation") first runs `/bin/td-firstboot allocate-application OWNER
APP`, as it runs the launch check: an empty environment, `/`, null
stdin, its stderr root's private tail, and one bounded reply line on a
private socket, `TD-APPLICATION-ALLOCATED`, a tab and the uid, which
must lie in the application range; 30 seconds bound it, since it syncs
the ledger and prepares a cgroup and may wait on another allocation's
lock. On slow storage the bound can expire mid-preparation; td-authd
then kills the child, and every point it can stop at is recoverable:
before publication nothing changed, and after it the row stands and the
next install, not new, completes the root-owned remainder. td-firstboot requires root credentials, the deployment enrolled
and its accounts verified as `check-launch-application` does, and admits
only an application the session OWNER's deployment declares as a
service application among its Flathub declarations: an undeclared name
and an application the image ships, which has its carried row or none, all refuse. Then, under
`.principals.lock`, it reads the published ledger (an absent one
refuses: boot seeds it first) and returns an existing row unchanged, or
adds the lowest uid of 66560 through 98303 that no row of any kind holds
and that no retained principal row (of any owner), passwd uid or gid,
group gid, entry of `/var/lib/td/applications` or `/var/lib/td/workloads`,
`td-app-UID` or `td-workload-UID` cgroup at the unified root,
`/run/user/UID` entry or workload scratch tree below
`/var/lib/td/workload-scratch` names: one taken set for every kind, so
a uid one kind left behind is never another's. Each directory is read
under the lock, listed without following links, its names taken in
canonical decimal after their prefix and bounded at 65536 entries; an
absent directory names none, and a linked or unreadable one refuses, so
an install fails closed on a damaged `workloads` or `workload-scratch`
as on a damaged `applications`. A new uid therefore has no home, scratch
tree, cgroup or runtime directory to inherit. No
caller supplies a uid. Before
publishing, it applies `check-launch-application`'s admission to the
resulting ledger, so an install refuses exactly what a launch would,
then publishes the ledger as boot does. Still under the lock, it
prepares the account: its home with nothing of the human's migrated
("Application state preparation"), its cgroup delegation unless one is
already published to it, since an install or update while the
application runs finds that delegation populated, and its
`/run/user/UID` runtime ("Application runtime preparation"). For a row
this install added, an existing home, or a cgroup or runtime directory
the account owns, still refuses, as a defence: the choice above avoided
every one that existed under the lock, so only one made since, by
something other than an allocation, is refused. A preparation that
fails leaves the row, and the
next install, which finds the row, completes root's interrupted
creation. A removed application keeps its row and home, so its
reinstall is allocated the same uid and finds its state.

A sandbox's or workspace's account (WORKLOADS.md, "Accounts") is
allocated by `td-firstboot allocate-workload OWNER KIND NAME`, the kind
`sandbox` or `workspace`, which root runs as it runs
`allocate-application` and which answers one line,
`TD-WORKLOAD-ALLOCATED`, a tab and the uid. Root's workspace intake
runs it for a sandbox's `create`, its one path to a sandbox's row, and
runs `td-firstboot prepare-workload OWNER sandbox NAME` instead at every
launch and deletion ("Workspace launch intake"), which takes
the same words and checks, finds the kind's row under the principal
lock and refuses when there is none, never adding one, prepares its
account again as an allocation that finds its row does, and answers
`TD-WORKLOAD-PREPARED`, a tab and the uid. td-firstboot requires root
credentials and the deployment enrolled and its accounts verified, as
for an application; OWNER must be a session owner of the deployment's
principal table, NAME a name in the ledger's grammar and the kind
`sandbox` or `workspace`; `application` is the install's.
td-sandbox's names before sandbox accounts were 1 to 32
lowercase letters, digits or hyphens: one that begins with a letter is
a ledger name, and one that begins with a digit or a hyphen (`1box`,
`-x`) is not, so td-sandbox's one-time import reports and drops such a
profile, as the repository user decided (td-sandbox/DESIGN.md,
"Import"); its names now are the ledger's. A workspace's account is a
td-agent slot (WORKLOADS.md), reused once a deletion frees it,
and root admits no other workspace name, at allocation and preparation
alike (`workspace_slot`): `agent-N`, a conversation's, for N from 1
through 960 (`AGENT_SLOTS`), and `review-N`, a review's, for N from 1
through 64 (`REVIEW_SLOTS`), N in canonical decimal. The slots number
exactly the kind's 1024 rows, so a program that spends workspace rows
through root can only make td-agent's own slots, which td-agent adopts
and reuses, and never leave it none by spending them on other names. A
sandbox keeps any ledger name, a slot's included. Root's workspace
intake asks for a workspace's account through these two verbs alone
("Workspace instances"). No caller supplies a uid. Under
`.principals.lock` it reads the published ledger (an absent one
refuses) and returns an existing row of the kind and name unchanged, or
adds the lowest uid of 98304 through 131071 that no row of any kind
holds and that the taken set above does not name, while the two kinds
hold fewer than `WORKLOAD_ROWS` rows and the kind fewer than
`WORKLOAD_KIND_ROWS`, or else, in the place of a deleted sandbox, one
above every row ("Workload account ledger"), then publishes the ledger as
boot does. Rows are keyed by kind and name, not by human owner, as
applications' are: a second session owner would share them, and a
sandbox and a workspace of one name are two accounts. There is no
launch admission to agree with: a sandbox's or workspace's policy is
the grants the human made for it, not a declaration, and a grant
request admits a sandbox's grant only once this row exists and never
allocates one ("Grant requests").
Still under the lock it prepares the account. Its home is
`/var/lib/td/workloads/UID`, made below a root-owned mode-0755
`workloads` created when absent, as `applications` is: an empty directory
created root-owned at mode 0700 and given to the account last, with
nothing of the human's moved in and no `.td/app` layout. A home published
to the account keeps its contents, its mode set back to 0700 if the
account changed it, as an application's is, so a sandbox cannot make
its next allocation, or a root launch's per-boot preparation, refuse; root's
interrupted creation, which can hold nothing, is completed, and one
holding anything is refused.
Only application homes migrate, so a workload's takes no
`.migration.lock`; the principal lock serializes it. Its cgroup is
`td-workload-UID` at the unified root, delegated as an application's is
("Application runtime preparation") and only when absent or root's
interrupted creation. For a sandbox row, td-firstboot also creates
the root-owned `builders` sibling of `session` as an empty domain
leaf and gives the account only that leaf's `cgroup.procs`. When the
delegation offers `io`, it enables and verifies that controller too.
Both leaves are prepared before publishing the delegation. Workspace
rows retain the single session leaf at preparation. A delegation already
published keeps what runs in it; a leaf it lacks, or one whose
preparation stopped, is made again.
It gets no `/run/user/UID`: td-login sets no
`XDG_RUNTIME_DIR`, and a workspace jail binds nothing of `/run`. For a row
this allocation added, an existing home, delegation or `/run/user/UID`
the account owns refuses, as for an application. A failed preparation
leaves the row, and the next allocation completes it.

Sandbox and workspace accounts get a scratch tree for persistent
`/tmp` and `/var/tmp`. Workspace accounts also use it for `/dev/shm`
and `/run` between tool calls. The tree is outside the home so the jail's
directories do not nest. Root prepares `/var/lib/td/workload-scratch/UID`
under a root-owned mode-0755 parent. Each uid directory is owned by
root and the account's group at mode 0710. Both kinds use the same four directories on disk so that deletion by a
retained deployment empties the entire tree. A sandbox mounts only
`tmp` and `var-tmp`. A workspace also mounts `shm` and `run`. Each belongs to
the account at mode 1777. The tree's group keeps every other account from the
1777 directories: no passwd or group entry may hold a gid of the
ledger's ranges (`LEDGER_UIDS`, above), so only the account has its
group. The account reaches its directories by name and can neither
list the tree nor add, rename or remove an entry of it, so it cannot put
a link or another tree in one's place. Root makes the tree its own at
0700, each directory its own, then the account's at 1777, and gives the
tree to the account's group last. A published tree keeps what the
directories hold, their modes set back to 1777 if the account changed
them; root's interrupted creation is completed, a directory root made
but did not give only while it is empty; a tree or directory of another
owner or a wider mode, a link in a directory's place, or a file in a
directory root made but did not give refuses. Root lists no further
entry of the tree, which only root can add. For a row this allocation
added any existing tree refuses; as for a home, the row and its home
then stand, and the next allocation, finding the row, adopts the tree.
`workspace-empty` empties the tree's directories as the account, beside
its home ("Workspace launch intake"), and leaves them at 1777. Root's
spec for a `development` instance names the four directories as its
scratch lines, and td-jail admits those from a workspace account's spec
alone, and only its own tree's, whole and in order
(`applications/jail.md#the-workspace-kind`). A deployment from before the tree
does not count it among the taken uids, so after a lost ledger such a
deployment could give a forgotten workspace's uid to a new sandbox,
whose account would then hold that tree's group.

The unified hierarchy is volatile and boot iterates only applications,
so a sandbox's delegation exists from its allocation until shutdown.
Whatever launches a sandbox through root must therefore prepare the
delegation again on its first launch of each boot, as the allocation's
preparation does, before td-login places the account; until then
td-login's placement for `tdw<uid>` finds no `td-workload-UID` and warns,
as for any account without one
(`td-login/threat-model/core-invariant.md`). Root's workspace intake
does so at every sandbox launch, and at a workspace's first instance
since the service started and after each creation or deletion of its
slot, through `prepare-workload`, and makes a failed placement fatal.

## Workload grant table

What a workload account may reach of the human's (WORKLOADS.md,
"Grants") is one root-only table, `/var/lib/td/grants.tsv`, root:root mode
0600 in the root-owned 0755 `/var/lib/td`: unlike the account ledger, no
workload or human program can read the table. That hides rows, not
views: a published view is a mount, and any unjailed process reading
`/proc/self/mountinfo` sees each view's root and the account's uid in its
path, so which directories an account holds while its views are mounted
is not secret from the host. Its format is
`engine/src/workload_grants.rs`, which td-firstboot, td-authd and td-jail
each include by path, and from which td-agent reads the sensitive trees
below. It begins `td-grants-v1`, followed by tab-separated rows, each
line compared with its trailing newline in strictly ascending byte order
with no duplicate (an edit by hand must keep that order: `ro` sorts
before `rw` in the same account's rows), keyed by the account as the
ledger keys it, kind and name:

```
KIND<TAB>name<TAB>directory<TAB>ro|rw<TAB>PATH
KIND<TAB>name<TAB>socket<TAB>SOCKET
KIND<TAB>name<TAB>network<TAB>off|host
```

An application's `directory` rows take effect at its launches through
`application-start`, and a sandbox's directory and network rows
("Grant requests") at its launches through root's workspace intake
("Workspace launch intake"), the only way a sandbox runs. An
account without a network row has no network; the writer
writes only `host` and removes the row to set `off`, and an `off` row an
edit by hand left means the same. v1 parses socket rows, which nothing
writes yet, for the same reason the ledger parses kinds it does not yet
write, and rejects malformed rows of every form; a later format is
`td-grants-v2`, landed as the ledger's would be. An account holds at
most 32 directory rows, 16 socket rows and one network row; the table at
most 4096 rows and 1 MiB.

Sandbox and workspace rows together, directory and network alike, keep
to half of that (`WORKLOAD_GRANT_ROWS`, 2048 rows, and
`WORKLOAD_GRANT_BYTES`, 512 KiB of rows as the table writes them), and
applications keep the rest. Any program running as the human can grant
a sandbox the human's directories and, through root's workspace
intake, name new sandboxes to grant, so
without this budget it could fill the table and leave every later
application grant, Firefox's included, refused. The writer applies it
in `Table::grant` and `Table::set_network` to a sandbox's or
workspace's change that would grow those rows past it, refusing with
"revoke some first"; a change that does not grow them (an equal grant,
the other access, `off`, a revoke) stands, and the parser applies
neither bound, so a table a later deployment or an edit by hand took
past it stays readable and every row in it revocable. The human
recovers by revoking sandbox rows.

`PATH` is relative to the human's home: at most 1024 bytes, 16
names of at most 255 bytes, no empty, `.` or `..` name, and UTF-8 with no
control character (C0, DEL or C1) and none of the format characters that
reorder or hide what a path shows (U+061C, U+200B to U+200F, U+2028 to
U+202E, U+2060 to U+2069, U+FEFF), since a consent will show it, nor
U+FFFD, which td-authd's lossy reading of mountinfo makes of a name that
is not UTF-8. It may not be, lie below or contain:

- td's own trees: `.td`, every top-level `.td-*` name (`.td-update`'s
  publisher keys, `.td-agent`, `.td-rust`, `.td-build-cache`), `.cache`,
  `.config` whole (td's configuration, and what the session or git runs
  on the human's behalf), `.local/share` (td-sandbox's records and the
  homes of its sandboxes from before sandbox accounts, keyrings,
  desktop entries) and `.local/state`;
- the sensitive trees td-agent refuses a workspace too, one list in the
  format file: credentials, keyrings and profiles (`.ssh`, `.gnupg`,
  `.password-store`, `.aws`, `.mozilla`, `.var/app` and the rest) and
  where the human's own programs live (`bin`, `.local/bin`,
  `.cargo/bin`), where a writable grant would run the workload's code as
  the human.

So `.local`, `.cargo` and `.var` are refused as ancestors. Two directory
rows of one account may not be equal or nest, since two views of one
tree would let the account reach one name through two grants of
different access. The shared validator admits one configuration exception:
application `mail` may receive exactly `.config/td-mail`, and `news`
exactly `.config/td-news`, at either access. No other account, parent,
neighbor or descendant receives that exception. `ViewPolicy` carries the
admitted application name through the manifest and source identity checks;
the generic `validate_path` keeps refusing both directories. td-authd
validates before opening a source and td-jail validates every source it
admits, so a table and a jail cannot disagree on what is reserved. Every
path it admits is a grant target td-jail accepts, apart from one meeting
the application's own policy grants (Firefox's `Opened`, say): td-jail
then leaves that view out of the launch with one line on its stderr and
binds the policy's grant. No row asks for execution: an application's
views are always noexec, and a sandbox's or workspace's views are
executable, by the account's kind alone
("Application filesystem grants").

What fails the whole table is kept to what a later deployment will not
loosen or tighten: the format line, row shape, strict order, the row,
byte and per-account bounds, and each directory being 1 to 1024 bytes of
UTF-8 without a control character (`table_path`), so a row stays one
line wherever it is listed. The rest is `validate_path`'s, which a later
deployment may widen (more reserved trees, more refused characters): a
row it refuses is inert, not fatal. The table still parses, boot keeps
it, and every other row publishes as before; the inert row is held,
listed and revocable, overlaps nothing, and is never published, each
launch logging it with the reason on td-authd's stderr. A grant of its
path is refused, and so is a grant nested with it: the deployment that
wrote the row publishes it, and after a rollback to that deployment the
two would overlap and its parser refuse the whole table. Without this a
rolled-forward validator would refuse
the table a human's request wrote, and with it every row, Firefox's
`Downloads` included, and the one way to remove the row.

The table is read without the writer's lock by every launch and every
listing, so a reader that opened it just before td-firstboot renamed a
successor over it finds the inode it holds at no link. Such an inode,
root's, of mode 0600 and within the bound, was the whole earlier table,
and these readers take it; a locked reader, and every other state file,
still require exactly one link.

td-firstboot seeds a missing table with Firefox's writable Downloads.
Under the same principal lock, one upgrade adds mail's writable Downloads
and the two application-scoped configuration grants. Existing exact rows
retain their access; unrelated rows and revoked Firefox grants remain
unchanged. The updated table is staged, synced and renamed before the
root-owned mode-0600 `mail-news-grants-v1` receipt, containing `complete`
and a newline, is published. A crash between the two publications retries
idempotently before sessions start. A receipt prevents later boots from
restoring revoked grants. A malformed receipt or table, or a missing table
after completion, refuses without resetting it. Every launch uses the
account's current rows. After this transition, changes come only from
"Grant requests" below or root editing the file, and take effect at the
account's next launch.

Rolling back to a deployment from before this table re-grants Firefox's
`Downloads` by that deployment's own boot unit whatever the table says, and
leaves the table and the view tree in place, harmless: nothing there reads
them.

## Grant requests

The human lists, adds and revokes an application's or a sandbox's
directory rows, and sets a sandbox's network, through the compositor
control socket (`grants`, `grant`, `revoke`, `network`;
td-compositor/DESIGN.md §15), which the compositor forwards on its
private channel as request `2c`, queued to its authority worker as
request `24` is; td-sandbox makes a sandbox's same changes over root's
workspace intake, which needs no compositor ("Workspace launch
intake"), and both reach the writer through one spawn path. A grant is
not elevation (WORKLOADS.md, "Grants"): it
delegates the human's own authority over the human's own files and
network, so the request needs the human's kernel credentials at the
control socket, not secure attention or consent. Any program running as
the human can therefore grant a non-reserved directory to any
application account the human owns, a networked one included, or to any
sandbox with an account, and give such a sandbox the host's network
(td-login/THREAT-MODEL.md).

```
2c VERB KIND LEN NAME TAIL
```

`VERB` is `00` list, `01` grant read-only, `02` grant writable, `03`
revoke or `04` network. `KIND` is `00` application or `01` sandbox; a
workspace's account takes no requests: its views come from its
instances' plans ("Workspace instances"). `NAME` is 1 to 64 bytes in the registry
grammar, which the ledger's shares. A list's `TAIL` is one start row
below 32; a grant's or revoke's is the path, 1 to 1024 bytes; a
network's is one byte, `00` off or `01` host, and only a sandbox's
network is set, since an application's is its declaration's. Before
anything else root runs `validate_path` on a grant's path and
`table_path` on a revoke's, so a revoke can name an inert row ("Workload
grant table"), and refuses a path that fails by its reason. Nothing else
is admitted, and a malformed request, a network for an application
included, ends the generation as every malformed request does.

Root runs the table's one writer, `td-firstboot grant-table OWNER VERB
KIND NAME [ro|rw|off|host] [PATH]`, the kind and the access or network
one of root's fixed words, as every authority child runs (null
stdin, `/`, no environment, its output on private sockets root drains
without blocking), and waits for it at most three seconds in the serving
loop, reading at most 64 KiB; it is killed and reaped past that, which
can interrupt a publish but never leave half a table, since the publish
is a rename. The wait is the serving loop's, which answers one request
at a time, and the compositor's authority worker carries physical and
control-socket requests alike over its one wire, one at a time: it
takes at most one control request a turn, after that turn's physical
request, but a secret attempt, keyboard launch or other physical
request that arrives while a grant request is in flight waits for it.
A change holds the worker at most three seconds; a listing asks one
writer run a page and no further page once four seconds have passed
since it began (td-compositor/DESIGN.md §15), so with the page then in
flight it holds the worker at most about seven. A program running as
the human that floods the control socket with grants therefore delays
physical work by at most one such request a turn, and other grant and
application requests by a turn each. A writer that exits 2, the usage
status, or is ended by a signal is root's failure, `ff 02`, so
td-firstboot's usage text is never shown
as a reason. The writer checks its own operands as root did (a grant's
path by `validate_path`, a revoke's by `table_path`), refuses a
workspace's every verb but `clear`, and an application's network,
itself, then:

- lists without the lock, reading the table as it is published (a table
  renamed over while it read is still taken, "Workload grant table");
  every directory row is listed, an inert one too, and a sandbox's
  network with them, `off` without a row; an absent table refuses;
- for `clear`, a sandbox's or a workspace's, under the lock below removes
  every row of its kind and name, directory, socket and network alike,
  publishing only when it removed one, and answers `TD-GRANT-CLEARED`, a
  tab and the count; it admits nothing and needs no ledger row, and
  leaves the other kind's rows of the name. Request `2c` has no clear:
  only root's workspace intake asks it, deleting a sandbox or a slot
  ("Workspace launch intake"), through the same spawn path, a slot's
  clear freeing it for the next conversation;
- for a grant, and for a sandbox's network set to `host`, first admits
  the request: an application must be one the image declares, owned by
  OWNER; a sandbox's OWNER must be the primary human, uid
  1000, whose session the deployment's principal table names, since a
  grant's source is always that human's home and a row names no owner,
  so another session owner is refused. A grant's source
  must exist below the human's home, reached name by name without links,
  each name a directory of 1000:1000 writable by neither group nor
  others. That check is early refusal for the human's sake; the launch's
  publication ("Application filesystem grants") remains the boundary and
  checks the source again;
- then waits at most a second for the principal state lock the ledger
  and seeding use, refusing "the grant table is busy" past it. A
  sandbox's grant or `host` then needs the sandbox's row in the published
  ledger, refused as having no account without one: allocation, when
  root's workspace intake creates the sandbox ("Workload account
  ledger"), makes the
  row, and a grant never does, so no grant spends one of the
  `WORKLOAD_ROWS`. It rereads the table and applies the change through
  `Table::grant`, `Table::revoke` or `Table::set_network` in
  `engine/src/workload_grants.rs`, which re-validate the whole result
  through the one parser: a reserved path, a nested or equal row, one
  nested with an inert row, a 33rd directory and a sandbox's row past
  the sandbox and workspace budget ("Workload grant table") are refused
  there. An
  equal grant changes nothing and writes nothing; one of the other
  access replaces the row; revoking a row the account does not hold is
  refused. A network set to what the sandbox has changes nothing and
  writes nothing, so an `off` row an edit by hand left stays; `host`
  adds or replaces its one network row, and `off` removes a `host` row.
  A change is published staged, synced and renamed at 0600, as boot
  writes it. Socket rows, and the network rows of applications and
  workspaces, which only an edit by hand writes, are kept as they are,
  never listed and not removable through these requests.

A listing, a revoke and a network set to `off` admit nothing and need
no ledger row, so a directory row an image no longer declares, or one
an edit by hand left, and a sandbox's `host` row can still be seen and
removed.

Rows are keyed by the account's kind and name and stay until revoked or
cleared. Deleting a sandbox through root's workspace intake clears every
row of its name through the writer's `clear` verb, which only that
deletion runs and which needs no ledger row, while the ledger row stays.
Root never creates a sandbox over one holding a row or a file in its
home, refusing `exists` instead, so a sandbox created again under a name
inherits no grant or network of an earlier one: a row request `2c` adds
while a deletion runs, which nothing orders with it, leaves the name held
and its creation refused until it is deleted again ("Workspace launch
intake"). An application's rows have no `clear`: its uninstall keeps
them with its row and home.

The answers:

| Answer | Meaning |
| --- | --- |
| `89 TOTAL NETWORK DIGEST (ACCESS LEN_HI LEN_LO PATH)*` | a page of the account's directory rows from the start row, `ACCESS` `00` ro or `01` rw, as many as fit a frame; `NETWORK` is a sandbox's `00` off or `01` host, and `ff` for an application, whose network is its declaration's; `DIGEST` is 8 bytes, FNV-1a over the account's directory rows as the writer printed them; the compositor asks from the next row until it holds `TOTAL`, and reports the listing moved if `TOTAL`, `NETWORK` or `DIGEST` changes between pages |
| `8a OUTCOME` | `00` added, `01` changed access, `02` unchanged, `03` revoked; a network's is `01` changed or `02` unchanged |
| `8b REASON` | the writer's refusal, 1 to 200 printable ASCII bytes |
| `ff 02` | the writer could not run, outran its bound or printed something root cannot read; the table may or may not have changed, and a listing says |
| `ff 03` | the live medium: nothing is granted there |

The compositor ends the generation on an answer its verb cannot have,
and on a listing whose `NETWORK` is not one the account's kind has.
Revocation is not live: the running jail keeps its view until the
account's next launch or shutdown releases it ("Application filesystem
grants"). A sandbox's rows change what root publishes and applies at its
next launch through the workspace intake ("Workspace launch intake").
td-software shows an application's rows and asks for these changes from
its folders panel (td-software/DESIGN.md §4.3); a sandbox's are td-ctl's
here, and td-sandbox's over the workspace intake, which reads and
changes them through the same writer.

## Fixed program launch prerequisite

`terminal-serve --primary --peer-uid UID` is the image's root-configured
consumer of the private channel. It validates the peer UID before resolving
the UID/GID-1000 human through the shared primary-account reader. The
resolved name is retained for this generation's existing ledger check and
credential helper; no name or numeric human UID comes from the peer.
Missing or malformed account data refuses without a fallback name. The
named `--user USER --uid UID --peer-uid UID` interface remains available
for explicit root configuration and diagnostics; the two forms cannot mix.
Neither selector replaces root startup, sender pinning or ledger admission.
Primary resolution precedes the startup audit; its bounded account read
closes the file before the audit and retains no descriptor or child.
The image compositor runs at its reserved identity and uses this channel
for human terminals and the task manager. The configured application card
activates a supervised window; when there is none it asks root to start
the application's unit (`applications/updates.md#flathub-applications`).
No card entry updates an application: that is td-software's, through
request `24`. Direct compositor spawning remains a host-development
mode.

Startup requires all four root uid/gid columns, one thread, and only fd
0/1/2 inherited from the trusted supervisor. It proves each standard
descriptor is open before creating the descriptor-directory iterator, which
must then occupy fd 3. Otherwise a missing standard fd could disguise an
inherited fd 3 as the iterator. Standard log descriptors must not alias the
private endpoint, so a diagnostic cannot inject unframed bytes into it.
Startup also verifies the absence of a controlling terminal in
/proc/self/stat. These are consumer admission requirements, checked even
when launched through td-svc's pair-exec path. The daemon then
completes the Channel sender-pinning greeting before any child is created.
Its first child runs the immutable `/bin/td-firstboot check-launch-session
USER UID COMPOSITOR_UID`. This read-only root check runs once per
generation, requires the persistent ledger to exist, verifies that unioning
the current deployment would change nothing, and checks current account
databases against all retained reservations. The named human must have the
configured uid and primary gid, and that session's compositor must be the
configured peer uid. Neither startup ordering nor a missing ledger can
enroll or authorize a launch. The complete account check rejects human UID
aliases before the tuple check. Account files are immutable deployment
inputs: a trusted root changing them during a generation is outside this
contract. In particular, td-login resolves the named account again on each
launch; startup validation does not pin later account edits.

The validator has a two-second observed completion deadline, measured before
spawn and shorter than the channel frame deadline. Failure kills and reaps
the trusted validator and closes the channel. There is no caller-provided
executable, environment, directory path, account, uid or argument vector,
beyond `22`'s application name, checked in the registry grammar, `36`'s
link, checked in td-mux's, and `38`'s entry name, checked in td-term's. A
typed program kind selects a fixed executable and, for terminals, either
the account home or td's fixed task worktree; the editor, photo tool,
review window, disk usage analyzer and coding agent start in the account
home, and the review window's one argument, the coding agent's three
variables and td-software's control-socket variable are fixed by the
authority. All
authority-spawned credential-helper children replace stdin, stdout and stderr
with `/dev/null`, but the validator's stderr, root's private tail of it ("Root
helpers' stderr"), clear the environment, and start from `/`. The task variant's
eventual td-term child enters only the fixed worktree described below. Replacing
stdin also replaces the original private endpoint on fd 0: relying only on
Channel's CLOEXEC clone would leak authority. All subsequently created channel
descriptors are CLOEXEC. The daemon never passes an inherited root log
descriptor to a user program.

Before validation both ends exchange the framed `TDLA003` protocol greeting
with a final newline. After successful validation the authority sends `80`;
only then may the peer submit requests. The earlier transport greeting in
Channel pins the sender before the protocol greeting or any spawn.
Subsequent payloads are exact byte records:

| Request | Response |
| --- | --- |
| `01` | `81` plus a nonzero big-endian u64 process handle |
| `02` plus that u64 handle | `82 00` running, `82 01` successful exit, or `82 02` failed exit |
| `03` | `83` heartbeat |
| `04` | `81` plus a process handle for a terminal in the fixed task worktree |
| `05` | retired (formerly the Codex agent); refused like any unknown request and never reassigned |
| `06` | retired (formerly Claude Code in the fixed task worktree); refused like any unknown request and never reassigned |
| `07` | `81` plus a process handle for the human task manager |
| `08` | `81` plus a process handle for the human text editor |
| `09` | `81` plus a process handle for the human photo tool |
| `0a` | `81` plus a process handle for the human code review window |
| `0b` | `81` plus a process handle for the human disk usage analyzer |
| `0c` | `81` plus a process handle for the human coding agent |
| `0d` plus an application name | `84` once root has started `/bin/td-svc start NAME` |
| `0e` | retired (formerly Firefox's forced update check); refused like any unknown request and never reassigned |
| `0f` plus an application name | `85` and the `NAME` unit's state as root last read it: `00` idle, `01` starting, `02` running, `03` failed, `04` unknown |
| `22`, optionally with an application name | `81` plus a process handle for the human application manager, td-software, opened at that application |
| `23` | `88` and which of the registry's Flathub declarations are installed ("Application requests") |
| `24` plus a verb byte and an application name | an application cache request ("Application requests"): `86` once an operation started, or for status `87` and the last record |
| `2c` plus a verb, the kind, an application name and a start row or path | a grant request ("Grant requests"): `89` a page of the account's directory rows, `8a` what a change did, or `8b` the writer's refusal |
| `33` plus a big-endian host PID (4 bytes), procfs inode (8 bytes), and optional registered application name | `b3` when root accepted a force quit. An empty name runs the fixed td-taskmgr peer-stop helper through td-login as the human, with the same pinned identity. For a registered application, td-svc checks the member against its current unit instance before stopping it. |
| `30` | `81` plus a process handle for the human sound panel, td-mixer |
| `34` | `81` plus a process handle for Settings |
| `35` | `81` plus a process handle for Sound Recorder |
| `36` plus a link `td-mux://HOST[/SESSION]` | `81` plus a process handle for the human's terminal at that session, or login, on another machine |
| `37` | `b7 00` while the human's program reads their launcher file, then `b7 01` plus its listing, or `ff 02` |
| `38`, optionally with an entry's name | `81` plus a process handle for what that entry of the human's own starts, or without a name for a terminal that shows what their launcher file holds |

`0d` and `0f` name an application: the rest of the frame, one to 64
bytes in the registry grammar (anything else is malformed and ends the
generation). Root answers `ff 04` for a name its registry,
`/etc/td-applications.tsv` read as for `23` ("Application requests"),
does not hold, and `ff 02` while it cannot read the registry. The image
names each application's unit after it, which a recipe test holds:
every shipped application has a unit of its name that starts it, and no
other unit is one a peer can name. `0d` creates no handle. Root
runs the fixed td-svc client itself, with the same cleared environment,
`/` and null standard descriptors, holds at most one per unit in flight,
which another start of that unit joins (`ff 01`), and 16 in all (`ff 05`
for a start beyond them, which is refused), answers `ff 02` if it cannot
start one, reaps each at a later request, logs a client that failed, and
kills one still running after 12 seconds, as revocation bounds its own.
On a live boot, while `/run/td-media` exists, it answers `ff 03`: the
live table skips the application, and td-svc's `start` would run a
skipped unit. There is no rate limit beyond one in flight: `0d` restarts
a unit td-svc holds in backoff each time the last start finished. The
compositor already owns the session's input, so it gains no more than
repeating a click. It sends one for a press on the launcher card and
for a pick on the open-with card the portal asks it for
(td-compositor/DESIGN.md, "Open with"), which is as much the person's
click: the portal can ask for that card, never answer it, and so never
causes a `0d` itself. The peer names an application root's immutable
registry declares, never a unit outside it: no unit grants the human
anything a launch does not, since the application runs as its own
account, and a launch fetches nothing (td-software/DESIGN.md §4.1).

`0f` lets the compositor say what became of a `0d`: it reads
`/bin/td-svc status NAME`, the fixed client with the same cleared
environment, `/`, null stdin and a stderr tail, its standard output a socket
read without blocking, at most 256 bytes within five seconds. Root
follows one application at a time, the last a `0d` or `0f` named, and
what follows is of that application. At most one such client is in
flight, a `0f` starts one at most once a second, a `0d` included, and
only while no `0d` client for the application runs, and every later
launch request or heartbeat reaps a finished one, so a peer asking
faster gets the last read again and no more root work. The answer is
`01` while a `0d` client for it runs; `03` once one failed, timed out or
could not start, until a read sees the unit starting or running;
otherwise the last read since the last `0d`, or `01` until the first
read after one: `02` for `ready` with a live pid, `00` for `ready`
without one, `skipped` or `stopped`, `01` for `down`, `starting` or
`stopping`, and `03` for `failed` or `held`, each only from exactly
td-svc's status line for `NAME` (td-svc/DESIGN.md §8), ` leaf=unproven`
only after `stopping`. `04` is any other line, or, for the application
followed, no `0d` and nothing read yet. A busy, failed or late client
leaves the last read standing. A client that began before a `0d`, or
before a `0f` for another application, is reaped and discarded, so it
cannot answer for what came after it. The states are td-svc's, not the
application's: `02` says td-svc holds a live leader, which a launch
holds before any window maps, `03` includes a crash, or td-jail's
refusal of an application not installed, that td-svc's
`restart=on-failure` will retry after its backoff, and a
`0d` client killed at its bound reads `03` until a read sees the unit it
may still have started. A `0f` for another application than the one
followed starts over on it as a `0d` would, with nothing read and no
start asked but one of that application still in flight, so the
compositor asks about the launch it shows; a failed start counts as `03`
only for the application followed. On a live boot `0f` answers `ff 03`
as `0d` does. It reveals only the supervisor's state word for a unit the
compositor may already start, never the application's output, account or
files; it is generic launch feedback, not a download channel.

For a launch, a full table returns `ff 01`; a spawn failure returns `ff
02`. Every other request, trailing byte beyond a request's operand,
unknown handle, wait error on a launched terminal (a supervised client's
is logged), timeout or transport failure ends this channel generation,
including ordinary peer EOF. td-svc already counts either peer's exit,
even zero, as pair failure and applies its failure backoff. A malformed
request therefore ends the graphical session when this pair is enabled.
There is no retry authorization after a transport error. Successful
terminal creation means the fixed credential helper was spawned; polling
distinguishes a later credential or exec failure. A fresh 128-bit
kernel-random generation nonce avoids PID reuse collisions between
terminals that outlive their authority. It is a readiness-name
identifier, not a secret or authorization token. These dynamically
launched terminals own their readiness sockets for human-session
diagnostics; the compositor observes Wayland surfaces and does not probe
those sockets. The nonce therefore stays private to the launcher and
terminal, and no reverse traversal grant into the human runtime is
required. Each generation holds at most sixteen records, including
completions the peer has not polled. A completion response retires its
handle. Handles increase without reuse; exhaustion fails before spawn.
The peer must send a request or heartbeat within each five-second
receive deadline.

The authority runs `/bin/td-login exec-as USER -- /bin/td-authd
terminal-exec UID GENERATION HANDLE
[task|sandbox [NAME]|session LINK|taskmgr|editor|photo|review|settings|dua|agent|mixer|recorder|software [APP]|entry [NAME]]`
in a new process group. The optional literal selects requests `04`, `07`
through `0c`, `22`, `27`, `30`, `34` to `36` and `38`; it is not a pathname. `APP`
follows `software` for a `22` that names one, and `NAME` follows `sandbox`
for a `27` that carries an offset. `LINK` always follows `session`. `NAME`
follows `entry` for a `38` that carries one.
td-login checks
the human account policy and drops and verifies credentials. For this
UID/GID 1000 wrapper it includes supplementary GID 983 alongside the
normal groups. The shell and its children inherit the same render
access as a directly launched editor. Root starts confined workloads
under separate credentials. The notebook wrapper and boot probes do
not receive this grant (`td-login/threat-model/account-database.md`).
The exact environment is `HOME`, `SHELL`, `USER`, `LOGNAME` from the account and
`PATH=/bin`, with no inherited `LANG`, `XDG_RUNTIME_DIR` or
`WAYLAND_DISPLAY`. The unprivileged terminal-exec entry requires all uid/gid
columns to equal the selected owner and `/proc/self/cgroup` to be exactly
`0::/td-user-1000/session`. Ordinary td-login makes placement failure
nonfatal for console recovery; this wrapper makes it fatal before terminal
code runs. The current launcher supports only uid 1000, the sole delegation
configured by td-login.

For request `07`, after that check it execs `/bin/td-taskmgr` with no
arguments, adding only `WAYLAND_DISPLAY=/run/td-compositor/UID/wayland-0`
to the verified human environment. It keeps the outer PID namespace and
ordinary human credentials, including kernel signal permission checks.
No authority descriptor, extra capability or elevation enters the program.
The program is a source-built system tool, not a jailed application.

Requests `08` and `09` are the same shape for the editor and the photo
tool the image ships: after the same checks they exec `/bin/td-editor` or
`/bin/td-photo` with no arguments and the same single added
`WAYLAND_DISPLAY`. Unlike the task manager, each starts in the verified
account home, derived through the shared primary-account reader as the
task terminal's worktree is, so its file dialogs begin there rather than
at `/`. No request carries a path, file or argument.

Request `0a` is the same shape for td-review. It execs
`/bin/td-review --choose-repo` from the
verified account home. Every repository td-review could open lies under
the human's `src`, and git honours a repository's own configuration
(hooks, fsmonitor, ssh command). This document earlier gave td-review no
request until a repository no application can write, or a git invocation
that ignores repository-configured commands, existed. Claude Code's
`src` view was then the application that could write one; it has left
td, and no shipped application's grant reaches `src` now. The condition
was withdrawn for another, which still holds: the human chooses the
repository each time, and nothing else does. The
request names none, since a fixed one would be opened on every press.
`--choose-repo` opens a chooser over the repositories td-review's window
opened before, kept in `~/.config/td-review/repositories`, outside every
application view, and a folder browser from `~/src` in which Return and
a double press only enter folders; a repository opens only on
Ctrl+Return in it or from the saved list. A folder's `git` mark is
state an application can set, so it never turns a navigation key into a
git run. The folder chosen must be a work tree's top through its own
`.git`, so a repository planted above it is not taken for it. Git then
runs in that repository as under `td-review -C`, and so with the same
exposure to configuration an application planted in it as a terminal
start has: the card adds a way to start, not a new way for planted
configuration to run. It differs from a terminal start in its
environment, td-login's alone: no ssh agent, `LANG` or
`XDG_CONFIG_HOME`, and standard streams on `/dev/null`, so a push that
needs an agent fails from the card where a terminal's may not.

Request `34` opens `/bin/td-settings` in the verified account home.
Its [Optional services](../td-settings/DESIGN.md) section runs
`/bin/td-forge worker settings` as the human. A local action requests
`worker enable` or `worker disable` using the human's existing profile.
After explicit review and trust confirmation, Settings can run
`worker setup-new` for initial local enrollment or `worker refresh`
to replace the tools and cache of a disabled, drained profile.
Both leave the builder disabled. After the operator checks the forge
job log, Settings can request `worker acknowledge` for one explicitly
confirmed local interruption, binding the slot, job and marker snapshot.
The launcher request carries no arguments and cannot itself enable work.

Request `0b` is the same shape as `08` and `09` for td-dua, the disk
usage analyzer: it execs `/bin/td-dua` with no arguments from the
verified account home, which is therefore the directory it scans. It
reads the home and deletes as the human, on the human's keys in its
window, `D` without a question (td-dua/DESIGN.md, "Keys"). The home
holds trees an application view can write, such as `~/Downloads`, and
td-dua's deletion checks are path-based: a directory an application
swaps for a link between a check and its listing is listed through the
link, so the entries deleted can lie outside the tree the human chose
(td-dua/DESIGN.md, "Deletion"). A terminal start of td-dua has the same
exposure; the card adds a way to start, not a new way to delete. What
td-dua finds there is data it lists and measures, never runs.

Request `0c` is the same shape for td-agent, the coding agent's window
(td-agent/DESIGN.md), and the one desktop program with more than
`WAYLAND_DISPLAY` added: it execs `/bin/td-agent` with no arguments from
the verified account home, with `XDG_RUNTIME_DIR=/run/user/UID`, where
the fetch service's and the egress relay's sockets are, and
`TD_AGENT_JAIL=/bin/td-jail` and `TD_AGENT_TXT=/bin/td-txt`, the image's
programs its tools run through, each fixed by the authority; the request
carries none of them. td-agent runs as the human, outside application
confinement, as td-review does: it reads its API key from its own file
in the human's configuration, keeps its conversations in the human's
state directory, sends model requests through the fetch service, and
runs every tool a model asks for inside `td-jail --workspace`, which on
td serves this account alone (`applications/jail.md`), under its approval
policy (td-agent/DESIGN.md §11); a workspace reaches the network only
through the relay, per connection, as its policy, the person, or in
`auto` the classifier allows. What a model writes reaches the human's
files through the directories a workspace grants, which the person
decides, and through td-agent's git worker, which runs outside any jail
as the human. That worker pushes to a local repository the person admitted
as a remote, running that repository's receive hooks as the human
(td-agent/DESIGN.md §7, "Local repositories"): an application whose
grant reached such a repository could plant or swap a hook that runs as
the human at the next push there, the class the `0a` paragraph names for
git's repository configuration. No shipped application's grant reaches
`~/src` now. Its environment is the card's alone, as `0a`'s
is: no ssh agent, so a remote that needs one fails from the card, and
no passphrase prompt, since td-pinentry runs only on a host. A terminal
or ssh start of td-agent's broker has the same reach, as the image's
td-agent supplies those variables where it lacks them
(td-agent/DESIGN.md §8); the card adds a way to start.

Request `22` is the same shape for td-software, the application manager
(td-software/DESIGN.md): it execs `/bin/td-software` with no arguments,
or with the one pair `--select NAME` below, from `/` as the task manager
does, since it has no file dialog, with
`WAYLAND_DISPLAY` and `TD_CONTROL_SOCKET=/run/td-compositor/UID/td-control`,
the compositor's control socket, fixed by the authority. Its requests
reach root only as the compositor's `24` ("Application requests"),
which any program of the human's on that socket can make as well: the
card adds a way to start, not a new reach. A `22` may carry an
application name, the rest of the frame, one to 64 bytes in the
registry grammar (anything else is malformed and ends the generation):
the launcher's Install row opens td-software at that application
(td-software/DESIGN.md §5). Root passes it after the `software`
literal; terminal-exec checks the grammar again, takes a name after
`software`, and execs `/bin/td-software --select NAME`. The name
selects td-software's own entry and nothing else: it names no program,
path or file, and td-software leaves its selection where it was for a
name its registry lacks, so root does not look it up.

Request `30` is the task manager's shape for td-mixer, the sound panel
(`applications/audio.md#the-daemon-and-its-account`): it execs
`/bin/td-mixer` with no arguments from `/`, adding only
`WAYLAND_DISPLAY`. The panel is an ordinary controller of td-audio's
socket, which admits the human's uid as one already, as it does
`td-audio` run from a terminal: the card and the bar's audio field add
ways to start, not a new reach.

Request `35` starts `/bin/td-mixer --recorder` in the verified account
home with the display alone added. The compositor owns the microphone
prompt and releases an approved clip to that window
(td-compositor/DESIGN.md, “Sound Recorder”).

An authority older than one of requests `07` through `0f`, `22`
through `24`, `30` or `34` to `38`, or than `22`'s name form or the named `0d` and `0f`,
closes the entire launch channel on it, as an authority newer than the
compositor closes it on a bare `0d` or `0f`; its paired compositor then
restarts. The image ships both peers atomically. Requests `07` through
`0b` were additive within TDLA002, without negotiation or mixed-version
compatibility. The login requests `1b` and `1c` came with the bump to
TDLA003, because `1c` carries a PIN; `0c` through `0f`, `22` through
`24`, `2c`, `30` and `22`'s name were added within it later, and `0d` and `0f`
took their names within it. Both peers again ship together, without
negotiation.

Request `36` starts a human terminal at a session on another machine, for a
link the person confirmed on the compositor's card (`td-compositor/DESIGN.md`,
"Opening a session from a link"). The rest of the frame is the link,
`td-mux://HOST` or `td-mux://HOST/SESSION`, in the grammar of
`td-mux-core/src/link.rs`, which root compiles by path; anything else is
malformed and ends the generation. terminal-exec checks it again and starts
the terminal with the literal arguments `--command /bin/cttyhack --stdin
/bin/td-mux connect --hold LINK`. td-term gives a command no controlling
terminal, and without one ssh cannot ask for a passphrase or about a host key
it does not know, and Ctrl-C reaches nobody. Root reads nothing of the
person's ssh configuration and does not know the machine: `connect` runs as
the person and refuses a HOST their own configuration does not name
(`td-mux/DESIGN.md`, "A link to a session"). A program of the person's can
run the same command itself, so the request adds a way to start and no reach.

Requests `37` and `38` carry the human's own launcher entries, the lines of a
file of theirs that td-term owns (`td-term/DESIGN.md`, "Own launcher
entries"). Root never reads that file and never sees a command from it. `37`
runs `/bin/td-login exec-as USER -- /bin/td-term entries --names`, one at a
time, and does not wait for it, since a home can be slow: the ask that starts
the reader and each one until it has ended get `b7 00`, and the next takes the
listing. The reader has ten seconds, because nobody waits on it; after that,
after a failure, or for bytes that are not exactly a listing of at most 4094
bytes, the answer is `ff 02`, and a later ask starts a new reader. The listing
is names and the number of a wrong line, in the form
`td-term/src/entry_names.rs` owns, which root compiles by path.

`38` and a name of that file's grammar runs `td-term run` with the literal
arguments `--entry NAME` after the sockets. td-term, as the human, reads the
file again and starts what the line of that name says at that moment, or says
in a terminal that the name is gone. Any other name is malformed and ends the
generation. Without a name the arguments are `--command /bin/td-term entries
--wait`, which shows the person each line that is wrong. A program of the
person's can run any command of the file itself, so these requests add a way
to start and no reach. The process a `38` starts is td-term in either case, so
its end is a terminal's, or that of the program without one that it waited
for; td-term itself tells the person of that program's failure.

Request `31` lists sandbox profiles through `td-login exec-as HUMAN --
/bin/td-sandbox launcher-ids`. The helper reads the human's profile records
and the workload ledger. In at most two seconds it returns up to 1024
big-endian u16 offsets from the first workload UID. Root replies with
`b1` and those offsets, or `ff 02` on failure. Request `27` with one
such offset resolves the sandbox name from the ledger and starts a human
terminal with the literal arguments `--command /bin/td-sandbox shell NAME`.
The operand-free form selects `default`. The workspace intake admits the
selected sandbox and applies its grants at launch.

For terminal requests it execs `/bin/td-term run --socket
/run/td-compositor/UID/wayland-0 --launch-socket
/run/user/UID/td-auth-terminal-GENERATION-HANDLE.ready`. This selects
td-term's dynamic launch deadline so a mapped window can wait for a
sleeping display before starting the child. The task variant adds
`--working-directory /home/NAME/src/td-vm/work`, deriving NAME through the
shared primary-account reader after checking the human credentials and
session cgroup. The ordinary variant keeps the verified account home.
No request carries a directory or account name. No shell command or
consent operation is involved. Directly invoking terminal-exec cannot change
credentials or enter a different session. Its membership check verifies
placement after the trusted credential helper; it is not human
authorization. Opening one's ordinary terminal is session behavior and opens
an ordinary shell with the human account's existing authority; it grants
neither store access nor an elevated shell.

A poll's `82 01` and `82 02` are the launched program's own exit status,
zero or not, uninterpreted; the compositor logs `launched program failed`
on its standard error for the second. What a status means is the
program's: td-term answers zero when its shell logs out, whatever the last
command's status, or when a close is asked for, and fails for a signal, a
shell that exits non-zero before anyone typed, a `--command` child's
failure or its own fault (td-term/DESIGN.md §4).

Launch is not authentication, settings synchronization, or build readiness.

The compositor-owned runtime directory permits human traversal and socket
access, with kernel peer admission before protocol handling. The image uses
the private terminal channel. The PTY module constructs a separate shell
environment from its account and actual Wayland/control paths; it does not
inherit the six-variable helper environment. The CLI contract belongs to
`td-compositor/DESIGN.md` and `td-login/THREAT-MODEL.md`.

Started terminals belong to the human session cgroup and their own process
group. A paired-authority restart therefore does not terminate them through
either group. A placement failure creates no terminal. Their completion
handles expire with the authority generation. The daemon never removes
readiness paths in the human-owned runtime directory; the terminal owns its
publication and cleanup. Separate per-application UIDs, resource migration
and secure attention still precede secret release and elevation.

EOF, malformed requests and unknown handles all fail the paired lifecycle,
including a double poll of a retired handle. There is no clean-success exit
that can leave only one authority peer alive, and no soft recovery from a
caller protocol error. The compositor must serialize requests and discard
handles when that generation ends. Root diagnostics include validator exit
status, its last line of stderr and spawn errors; a terminal child's stderr
remains null. An operator can run the fixed read-only firstboot check
directly to diagnose its refusal.

Host tests execute a real child through the same descriptor/environment
sanitizer and verify its inherited kernel descriptors, bounded records,
terminal argument selection, strict wire records, and completion retirement.
The target producer runs these tests with td's Rust toolchain. No test or
terminal-launch success is evidence of FIDO2 authentication or consent.

`td-authd/tests/launch_vm.rs` is a standalone disposable-VM fixture. Run
its static binary with `--run-vm TD-VMM KERNEL AUTHD FIRSTBOOT LOGIN
TD-INIT NEW-LOG`, using absolute paths. The supplied production binaries
may be source-built target outputs. The fixture itself is a host
diagnostic, built only by the vm-fixture-runners recipe (below) and never
an input to an image or another recipe. It requires td's pidfs-capable
kernel and boots it directly under the named td-vmm (td-vmm/DESIGN.md,
"Direct boot"): one KVM vCPU and 512 MiB, so the host must give td-vmm
`/dev/kvm`. `--run-taskmgr-vm` adds COMPOSITOR TASKMGR and an optional
read-only IMAGE, attached with `--disk-ro` as the guest's `/dev/vda`,
before NEW-LOG. `--run-web-vm` adds COMPOSITOR WEB before NEW-LOG
and exercises saves in a disposable guest (td-web/DESIGN.md §5).
The primary account is `alice`, exercising `--primary`
and a nondefault name through the real
channel-to-validator-to-credential-helper chain. Missing and duplicate UID-1000 records refuse before channel
admission. On a private tmpfs it runs the production portal preparation
and release twice each, checking a mode-0600 document's mapped owner,
read-only access, hidden directory covers, omission of a nested mount
and cleanup while Firefox has no grant. It verifies the
terminal's uid/gid, primary and render groups, empty capabilities,
independent process group, exact session cgroup, six-variable environment and absence of
inherited authority fds. It lists an entry of the human's own and starts it by
name, both through td-login. A wrong sender, missing ledger and failed cgroup
placement all withhold terminal execution. A missing persistent state
directory is also refused without recreating it. The fixture's terminal
stand-in tests the launch boundary; it does not claim a rendered graphical
terminal or a FIDO2 flow.

Cargo type-checks this fixture as the host-only `terminal-launch-vm`
example; the td-authd recipe compiles production and inline tests directly
with rustc and does not build Cargo examples. The `vm-fixture-runners`
recipe builds the runner static with td's target toolchain as
`bin/terminal-vm`; `td-recipe-eval build-run vm-fixture-runners` prints
its output. `cargo test` executes the ordinary suite; its two ignored
exec-only fixtures are invoked by their parent tests with sanitized
descriptors and environment. Running all ignored fixtures directly is not
a supported suite invocation.

The compositor client is specified by td-compositor/DESIGN.md. It
shares this transport, greets before workers exist, then keeps the endpoint
exclusive in one worker. The image activates that client at UID 993.
Linux's `include/net/scm.h::scm_send` supplies `task_tgid(current)`; a worker
thread retains the process pin while a forked descendant does not. The kernel
fixture exercises both cases. The shared module imports its sibling sys
module so each consumer's transport remains private to that consumer.

The terminal helper sets `TD_CONTROL_SOCKET` to the fixed compositor runtime
path before exec. The terminal passes its actual Wayland socket path to its
PTY child, preserving the connection endpoint across the compositor UID
cutover. No root authority operation accepts either path from a requester.

## Fixed application launch prerequisite

The root startup operation `application-start OWNER APP direct --
ARG...` consumes an installed application assignment. OWNER is currently
1000, the image's single graphical session; APP has the canonical registry
name grammar. The presentation and at most 128 literal arguments (32 KiB
including terminators) come from root-owned unit configuration. Direct
presentation has no request listener, caller-selected executable,
credential change in td-authd, or human elevation. Stock application
units use this operation after firstboot and, where needed, mapped-grant
preparation succeed.

Startup requires the same root credentials, single thread, absent controlling
terminal and exclusive standard descriptors as the terminal authority.
The conservative shared audit also requires neither log to alias stdin;
a unit with all three descriptors pointing to /dev/null is refused. A
child runs only `/bin/td-firstboot check-launch-application OWNER APP` with
an empty environment, `/` working directory, null stdin, a stderr
tail quoted in its refusal, and a private stdout socketpair. The
read-only check verifies immutable account files and that the
deployment is already durably enrolled. It selects only an active
current application account, never a retired reservation or caller UID.
Its exact bounded reply carries the canonical UID. One two-second deadline
covers reply reads and observed child completion; failure kills and reaps
the validator. Trusted root must not change the account database, deployment
or mount hierarchy during launch. The check creates no state and does not
substitute for successful firstboot dependency ordering.

td-authd changes no device. `td-seatd watch` gives a browser's security
keys to the browser key group (WORKLOADS.md, "Browser hardware security
keys").

For Firefox alone, the authority first runs `td-login exec-service-as
tdaUID -- /bin/td-jail --probe-firefox-gl` without the render group.
Like the firstboot check this uses a cleared environment, cwd `/`,
null input, a private reply stream and bounded stderr. A two-second
deadline covers the reply, EOF and successful exit. Only the exact
176-byte comparison defined in `applications/jail.md` selects the
render launch. Failure logs the fallback and leaves the mode `direct`.
The public `application-start` request accepts only `direct`.

The authority then execs the fixed td-login helper,
`exec-service-as tdaUID`, which resolves the account from the workload
account ledger and then executes the authority's
own `application-exec` wrapper. Only this private command can replace
`direct` with the comparison in the mode argument. All
standard descriptors become null, the environment is cleared and cwd is `/`.
The supervisor PID is retained across execs. No inherited root endpoint or
log reaches application code. Root startup refusals are diagnosed; after the
handoff, failures appear as the supervised process's exit status. The fixed
firstboot check can be run directly for detailed admission diagnostics.

The unprivileged wrapper requires all four UID/GID columns to equal the
selected execution UID and empty inheritable/permitted/effective/ambient
capabilities. Every application launch requires membership in
`td-app-UID/session`. The supplementary set must contain exactly
the primary group and the applicable launch groups. Both browsers
receive GID 978. The Firefox render launch and direct web launch
also receive GID 983. The Firefox probe receives neither grant.
The built-in td-web driver has no external runtime to probe.
The wrapper forwards the comparison in `TD_FIREFOX_RENDER` only
to td-jail, which checks the grant again before namespace entry.
A diagnostic-only td-login placement failure thus
cannot execute application code. This wrapper gains no privilege and is not
an alternative application-identity authority: an app UID invoking it directly
still has only that UID. Broker and jail activation must independently bind
that identity to its installed application.

The wrapper constructs only `/bin/td-jail` with APP as its argv[0], which is
how td-jail selects the application
(`applications/architecture.md#the-launcher`), so the launch needs no
`/bin/APP` link; td-jail refuses a by-name launch under any UID other
than the one the deployment assigned APP. It supplies the canonical HOME
and USER/LOGNAME for the selected account, its private runtime,
`/bin/false` SHELL and `/bin` PATH, passes literal application arguments
without a shell and sets no compositor control endpoint; td-jail's
product resolver fixes the display endpoint. There is no terminal
presentation: td-term's `--command` cannot set its program's argv[0], so
it could not name an unlinked application. `direct` is the only
presentation word. The bounding capability set is not a held privilege
and is not required empty. No new syscall or unsafe surface is
introduced; confinement pins the complete application controller and
startup.

## Application cache operation

The root operation `application-cache OWNER APP VERB` changes or reads
one Flathub application's cache as that application's account
(td-software/DESIGN.md §3,
`applications/updates.md#flathub-applications`). OWNER is 1000; APP has
the registry name grammar; VERB is exactly `install`, `update`,
`remove`, `delete-data` or `status`. No caller supplies an executable,
UID, path, ref or flag. td-software's requests reach it through the
compositor's private channel ("Application requests" below).

Startup requires root credentials, one thread, no controlling terminal
and only the three standard descriptors. Unlike the launch authority's,
any of them may be the same file, since this operation's stdin is no
channel. An application the image ships has no cache: root runs the
fixed `check-launch-application OWNER APP` admission, which selects the
active application account from the immutable deployment and the
durable ledger, as `application-start` does, and then `status` answers
`format=1`, `name=`, `kind=image`, written by root without td-app, and
every other verb refuses.

A Flathub declaration's account comes from the workload account ledger,
which holds its row only once an install allocated it. `install` first
runs td-firstboot's `allocate-application OWNER APP` ("Workload account
ledger"), which allocates the row or finds the one an earlier install
allocated and is the operation's admission; nothing runs until it
answers. Every other verb first reads the application policy
(`app_policy::load`, strict) for the declared application's row: with
one, root runs the `check-launch-application` admission as above; with
none the application was never installed here, so `status` answers the
record of an empty cache, `kind=flathub` with every field `none` or
`never`, written by root without td-app, and `update`, `remove` and
`delete-data` refuse with `APP is not installed`, running nothing. An
undeclared name, or a policy root cannot read, fails the operation.

Root then runs `/bin/td-login exec-service-as tdaUID -- /bin/td-app
VERB APP`, with td-app's verb `update APP --force` for both `install` and `update` (they differ only in whether a `current`
exists, which td-software shows) and the verb's own name otherwise. An
`install` or `update` first runs the declared runtime's check as the
runtime account, `/bin/td-login exec-service-as td-runtimes --
/bin/td-app runtime update RUNTIME --force` with RUNTIME the declared
runtime's td name, and the application's only once that succeeds, since
td-app validates the application against the runtime store's `current`
(`applications/updates.md#flathub-applications`); a failed runtime check
fails the operation with td-app's diagnostic.

For Firefox alone, after both checks succeed, root runs the same
runtime update command as `td-runtimes` with the compiled GL.default
store name. This applies on every machine. A failure in this last
step leaves both earlier publications in place. The direct boot
service logs the helper cause and then the fixed diagnostic. Software
retains only the last line as the operation failure. It says Firefox
is installed, the graphics driver update failed and Check now retries.
If allocating that line fails the helper cause remains the last line.
The driver has no separate request or status entry. A standalone
runtime operation cannot select it. Removing Firefox or its Platform
leaves the driver store in place.

An application's `remove`
keeps its shared runtime: workspaces may still need it. Only explicit
`runtime-cache remove` removes it, after checking every declared
application that uses it: a registry, policy, admission or status that
cannot be read counts as occupied; one outside the registry or without
an account needs no runtime. A removal leaves the application's ledger
row and home, whose jail state only `delete-data` deletes.

The runtime removal's check and write are separate. Request `24` serializes
mutations of a runtime and all applications that use it within one paired
generation. A root operation outside that dispatcher can still race the
check, so a concurrent external install may fail until retried; runtime
leases keep running launches intact.
Every one of these runs
through one command builder (`td_app_command`), the credential drop into exactly
an admitted or allocated `tdaUID` or the compiled `td-runtimes`, and one
spawn. The environment is cleared, the working directory is `/` and stdin is null;
td-login supplies the account's home, its other identity variables and
its session cgroup, as for an application's launch. For `status`
td-app's stdout is a private socket and its stderr null; root reads at
most 4 KiB, requires EOF and a successful exit, parses the record with
`flathub_app::Status`, requires it to name APP with `kind=flathub`, and
prints its canonical rendering, which is exactly what it parsed. A
record's name has the registry grammar, so root's own `kind=image`
record exists for every registry name. For the other verbs stdout is
null and stderr the socket; root keeps only its last 512 bytes, and on a
failed exit reports the last line as printable ASCII in its own
diagnostic, except for the fixed driver failure above. A failed
`status` reports only td-app's exit. Either failure
exits 1. A verb other than `status` prints no result; an `install` or
`update` writes the lines below on its stderr while it runs.

Each operation is bounded. The runs of a `remove` or `delete-data` share
ten minutes and those of a `status`, which walks a deploy whose size is
not recorded, 60 seconds. An `install` or `update` has no bound on the
whole, since how long it takes is the application's size over the line's
speed: each of its runs, the driver's included, ends when it shows
nothing on its stderr for an hour. td-app writes a line there each
minute in which it got further, whatever it does, or waits for another
operation's lock (`applications/updates.md#flathub-applications`). Root
writes a fixed line on its own stderr as each run begins, and another at
most every 30 seconds in which td-app wrote, with nothing of td-app's in
it; the serving authority begins its own bound again with each ("Application
requests"), so it never ends before that of the run. At the bound root kills and reaps td-app; td-app's cache
lock and generation leases make a killed run safe to repeat. The bound
holds only while the operation lives: root carries no lifetime into
td-app, so a caller that kills the operation early leaves td-app to
finish its run under its own lock, and the caller must not, except as
a paired generation's end does ("Application requests"). td-app's
lock blocks rather than refuses, so a second request for the same
application waits behind a running check: a `remove` or `delete-data`
issued during a long install can reach its ten minutes first and
fail without changing anything. Request `24` therefore runs one
operation per application at a time and starts one only on a recent
`status` that shows no writer. The operation reaps td-app with a
blocking wait, as `application-start`'s admission child does; a serving
authority must run it as its own process rather than in its loop.

None of these is elevation (td-software/DESIGN.md §3): each runs the
application's own account on its own cache or state, or the runtime
account on the runtime store, which holds only runtimes the owner asked
to install or an application's install needed. The
confinement test pins the one program, the two accounts and argument
shapes, the order of parse, startup audit, admission or allocation and
spawn, td-firstboot's two verbs, and no environment beyond the cleared
one.

## Runtime cache operation

The root operation `runtime-cache RUNTIME VERB` changes or reads one
runtime's store as the runtime account (WORKLOADS.md, "Runtimes";
`applications/updates.md#flathub-applications`). RUNTIME is the td name
of a runtime `flathub_app::FLATHUB_RUNTIMES` declares, compiled into
root; VERB is exactly `install`, `update`, `remove` or `status`. The
account is compiled too, `td-runtimes`, UID 998: no caller supplies an
account, UID, path, ref or flag. Startup is audited as for "Application
cache operation", which has no admission step here: the account is no
ledger's. Root runs `/bin/td-login exec-service-as td-runtimes --
/bin/td-app runtime update RUNTIME --force` for `install` and `update`
and `runtime VERB RUNTIME` otherwise, through the same command builder
and spawn as the application operation, with the same cleared
environment, bounds and output handling. For `status` root parses the
record with `flathub_app::RuntimeStatus`, requires it to name RUNTIME
with `kind=runtime`, and prints its canonical rendering. A `remove`
refuses, running nothing, while a declared application naming the
runtime is installed, has a writer, or cannot be read, as above, and
leaves the same window. The confinement test pins both operations'
order: parse, startup audit, admission, then the operation, whose
install runs the runtime's check before the application's and whose
removals ask the applications before removing a runtime; unit tests
drive each operation against a scripted host and check the runs it
makes.

The compositor's existing `status`, `install`, `update` and `remove`
requests name a runtime by its compiled td name and reach this operation
through request `24`. `delete-data` refuses for a runtime. Runtime names
are reserved: an application registry containing one is rejected. Root's
own units may also run it, including the VM status oracles.

## Application requests

Request `24` is how td-software's requests, which it makes on the
compositor's control socket (td-compositor/DESIGN.md §15, "Application
requests"), reach the operation above. Its operands are one verb byte,
`00` status, `01` install, `02` update, `03` remove or `04` delete-data,
and the application name, the rest of the frame: one to 64 bytes in the
registry grammar. Anything else, an empty name included, is a malformed
request and ends the channel generation, as every other one does. The
peer names nothing else: root runs `/bin/td-authd application-cache
OWNER APP VERB`, with OWNER the configured human, through the same
cleared spawn as every authority child (null stdin, `/`, no
environment), and that operation's own admission is what checks the
name against the immutable deployment and selects the account. For a
compiled runtime name it runs `runtime-cache NAME VERB` instead, and
parses the answer with `RuntimeStatus`; runtime `delete-data` is refused
before spawning. A name the deployment does not hold fails there, and
the failure is reported like any other.

Root runs it as a process of its own and never waits on it in the
serving loop, which is the operation's obligation above: the answer
comes at once, and every later launch request or heartbeat reaps what
has ended. For each name root holds at most one operation (install,
update, remove or delete-data) at a time and at most one status read,
so it sends one request per application at a time as the operation
requires. It starts an operation only on its own last read of the
name's status, ended in the last 30 seconds: a second operation while
one runs, or one whose read shows a writer root did not start since
(an oracle's install, td-jail's offline revalidation at a launch or a
previous generation's operation, whose lock the new one would wait on),
is refused with `ff
01`; with no such read it is refused with `ff 05`. Either refusal
starts a read, so the next request finds one; td-software asks a status
far more often than that. A recent read that failed admits the
operation: td-app cannot read a damaged cache's status, `remove` is
what clears one, and the operation's own bound covers a wait on a lock
the read could not show. It never kills an operation early: an
operation is stopped only once it has outlived its own bound, which
each line of an install or update begins again, by a
further minute, which the operation, killing td-app at its bound, never
does, and an unreadable output ends only the reading. One that exits
with its output held open by a process it left is taken as ended two
seconds later, its output then possibly cut: a status is then no
record, and another operation is reported as failed with the tail it
had. A generation keeps at most 16 names, forgetting the least recently
named one with nothing running and no request for two seconds to make
room, and refuses with `ff 04` when none is: so a peer cycling names
starts no more reads than 16 kept names allow. `ff 02` says root could
not start the operation, and on a live boot, while `/run/td-media`
exists, every `24` answers `ff 03`, as `0d` does.

An operation answers `86` once started. A status answers

```text
87 OP LAST RESULT LENGTH REASON STATE [RECORD]
```

`OP` is the operation running now and `LAST` the last one that ended,
each its verb byte (`00` is none, a status never being one); `RESULT` is
`00` when it succeeded or none ended and `01` when it failed, when
`LENGTH` (1 to 200) printable ASCII bytes of `REASON` follow: the
operation's last diagnostic line without its `td-authd: ` prefix, as
`reason_text` makes it printable. `STATE` is `00` while no read has
finished, `01` and the record when the last read began no earlier
than the last operation ended, `02` and the record when it began before
(a new read is then under way), and `03` when the last read failed. The
record is exactly what the operation printed, which root parses again
with `flathub_app::Status` or `RuntimeStatus` according to the requested
name, requiring it to name that application or runtime and to fit the
frame beside the header; one that does not reads as `03`. A status read starts when a status request finds none running and
none begun in the last two seconds, or an operation has ended since the
last began: each read runs two processes and may walk a deploy, so a peer
polling faster is answered from the last read and costs no more of them.

Each record describes its own cache. td-software also polls a runtime's
status while installing an application that needs it, so the application's
details can show the runtime download before the application download.
Runtime records never enter request `23`'s installed application set.
One mutation per shared runtime is admitted through this dispatcher:
an operation on that runtime or any application naming it refuses while
another such operation runs. Status reads remain independent. Outside
operations still serialize through td-app's store locks and bounds.

Request `23`, with no operand, is the installed set the compositor's
launcher follows (td-software/DESIGN.md §5). Root answers at once from
the same entries as `24`'s status; it writes no file and reads only the
registry:

```text
88 COUNT (STATE LENGTH NAME)*
```

one row for each of the registry's Flathub declarations, in its order,
`NAME` its `LENGTH` (1 to 64) bytes. The registry is
`/etc/td-applications.tsv`, the image's immutable table, read once per
generation in the builder's bounds (1 MiB, 256 lines, no name twice);
a registry root cannot read answers `ff 02` and is read again by the
next request. Root keeps only the names in the registry grammar, the
grammar every request names an application in: the builder's identity
grammar is wider (`applications/architecture.md`), and a name outside it
is one no request can name. A declaration is one
`flathub_app::FLATHUB_SOURCES` names, compiled into root; a test holds
them to 8, half the 16 names root follows, so the set never fills what
root follows for td-software and the answer fits a frame. A registry
with more answers `ff 02` rather than leave one out, since leaving one
out would say the image ships it. A registry name the answer leaves out
is one the image ships, always installed. `STATE`'s bit `01` says the
last read of that name's status found a `current` generation, which is
what installed means; bit `02` says that may change soon: no read has
finished, an operation runs on it, or the last read, whether it was read
or failed, began before the last operation ended. A failed read begun
after it is settled and not installed. Each row follows its name as a
status request would, starting a read when one is due and never more
often, so asking costs no more reads than `24`'s status; with no room
among the names root follows, a row is `02` and starts nothing. On a
live boot `23` answers `ff 03`. Each row due starts its own read, so a
`23` asked every interval runs up to one `td-app status` per declaration
each interval, as many as td-software polling each would.

The serving loop's work per request is bounded: it reads the registry
(at most 1 MiB) once per generation, or again on each request while it
cannot, at most 16 KiB from each running child, keeps a status record
only up to the record's 4 KiB bound and an operation's diagnostics only
as their last 512 bytes, and blocks only to reap a child it has just
killed. Its rate is not: a peer can keep 16 names' operations and reads
starting, each a root `application-cache` process, as fast as the
control socket serves it, which costs the human's machine no more than
any program the human runs. A paired generation's end, by either peer's
exit, ends what root ran for it with the pair's cgroup, as a kill would:
td-app, in its account's session cgroup or the runtime account's,
finishes its run under its lock, and td-app's lock and leases make the
run safe to repeat; an install whose runtime half finished that way
never starts its application half. The next
generation knows nothing of it but what td-app's status shows. None of
this is elevation, for the operation's reason above; a human program
reaching the control socket can run these operations, which
td-software/DESIGN.md §3 accepts.

## Application filesystem grants

`application-start` publishes an application account's grant views after
admission and before its first process, when the application runs as an
account of its own rather than as the human, and the workspace intake a
sandbox account's ("Workspace launch intake"), through the same
publication; no caller supplies a path, access, map or execution. It
reads the grant table as root reads it (an absent table refuses: boot
seeds it) and takes the account's directory rows. A workspace account's
views are never the table's: the intake publishes them through the same
reconciliation from the union of its running instances' plans, read
under the account's lock ("Workspace instances"), each admitted by
`workload_grants::validate_view` for its kind, which alone admits
td-agent's own trees, and only for a workspace; the manifest lists them
in the same format, read by td-jail for that kind. What a view of each
row must show is derived from mountinfo by the one function td-jail
admits it by (`engine/src/mount_identity.rs`): the device and root of
the mount covering the human's home (the topmost mount at the home or,
failing one, at its nearest ancestor), joined with the home's path below
that mount's mountpoint and then with the row's path. On the stock
layout the home is a plain directory below the `/var` subvolume's mount,
so a view of `Downloads` shows `/@var/home/NAME/Downloads`.

Views live at `/var/lib/td/grant-views/UID/N`, a root-owned tree outside
every workload-writable home: `grant-views` is root:root 0755 and each
account's directory root:UID exact mode 0710, so the account opens the
names it knows (its manifest and the views it lists) and lists nothing.
The launch first takes the account's lock: a private root file in
`grant-views/.locks`, a root:root 0700 directory no account can enter,
so none can open the lock to hold a launch up; it waits for the lock at
most ten seconds and then fails closed. Its holder lets it go with
td-fs's `HeldLock`, an unlock before the close: workspace intake's
request threads spawn children, and a child forked meanwhile shares
the lock's open file description until it execs, so a close alone would
leave the lock held for that moment. td-svc runs one unit per
application, which already serialises its launches; the lock covers a
launch racing a manual one, and a sandbox's launches, which may run side
by side. Under it the launch reconciles in an order
that keeps the manifest true of what is mounted throughout, and never
removes it:

1. Every view no row accounts for is dropped from the manifest, which is
   rewritten without it, and then unmounted and its mountpoint removed,
   before any source is opened: a revoked row's, a renamed or removed
   source's (whose root then names the new path or `PATH//deleted`), one
   whose access changed either way, one that lost a restriction or its
   idmap, one with a mount stacked on it, and an empty mountpoint a
   failed launch left. A view accounts for a row while it is the one
   mount at its path showing the row's derived device and root, its
   access, nosuid, nodev and `idmapped`, and noexec exactly when the
   account is an application's.
2. Each row's source is opened below the human home, resolved through the
   same primary-account reader as portal preparation and jail admission,
   name by name through a retained parent without following links. Every
   name on the way must be a directory of human UID/GID 1000 writable by
   neither group nor others, and must lie on the home's own mount: a
   descriptor's mount id from `/proc/self/fdinfo` that differs from the
   home's is a mount stacked over the source or over a directory between
   it. A missing name gets no view. A refused source (a link, a file, a
   foreign owner, another writer, a stack) gets no view and one line on
   td-authd's stderr, and the launch goes on with the other rows: one bad
   row costs that row, not the application. Nothing is created. A view
   from step 1 that a stat shows as the source's device and inode, owned
   by the account, is kept; any other row is published at the lowest index
   no present view holds: a detached, nonrecursive `OPEN_TREE_CLONE` of
   the source, idmapped through one namespace per launch from the root
   namespace helper, mapping filesystem UID/GID 1000 to the account, with
   read-only, nosuid, nodev and noexec for an `ro` row and nosuid, nodev
   and noexec for an `rw` one, moved onto its empty mountpoint. A
   sandbox's or workspace's account takes the same words without noexec
   (`unsafe/td-authd.md`): its shell runs what the human shares with it, and
   the account's ledger kind
   alone selects them, never a row, a request or a caller. They clear
   nothing, so a view of a source whose own mount is noexec would be
   noexec too, which td-jail refuses of an executable grant; such a
   source is refused like any other, with no view and one line on
   stderr, and the other rows publish.
   Indices run to 64, twice the rows, so a replacement goes up beside the
   view it replaces.
3. A fresh mount table must show every new view as step 1 would keep it,
   with the source's inode, or the launch refuses with the manifest of
   step 1 in place. The manifest `td-grant-views-v1`, listing
   `INDEX<TAB>ro|rw<TAB>PATH` for each view, root:UID mode 0640, is then
   staged privately, synced and renamed over the old one, and the views it
   no longer lists are released.

Only the account and root read which views it holds. A manifest that
outlives a reboot names unmounted paths; td-jail refuses those, and every
launch rewrites the manifest before the account's first process. The
launch also removes, once, the empty root-owned 0755 `Downloads`
mountpoint the retired boot unit left in Firefox's private home, when no
mount covers it. Firefox's launch also brings the portal's Downloads view
in line with its grant ("Portal file preparation").

td-jail binds only what the manifest lists, at `/home/td/PATH` in an
application's jail and at the human's own path below `/var/home/NAME` in
a sandbox's workspace jail (`applications/jail.md#the-workspace-kind`);
it reads the manifest through the same root-owned directories without
following links, requires each listed view to be exactly the one mount
at its path with the options above and the identity it derives for the
human's directory, noexec for an application's view and not for a
sandbox's or workspace's, and refuses the launch otherwise. A listed
view whose target meets one of the application's own policy grants, or
one td-jail keeps for itself, is left out with one line on td-jail's
stderr. With no manifest an account has no views. Running jails keep
their own copies of a view, since each jail's mount namespace is
private: a revocation or a rename reaches the account at its next
launch, not in a running one, and the root mount stays until that launch
or shutdown releases it. The supervisor's shutdown runs
`release-grant-views` after every service stops and before unmounting
/var: it unmounts every mount below the view tree, deepest first, and
reports any that remains. The portal's separate read-only Downloads view
is unchanged; its writable handoff view maps the other way, Firefox's
identity to the portal's ("Portal handoff").

Preparation is not live repair of a running jail or protection against a
root mount-table editor. A writable view's grantee can change the shared
source's permissions and contents. If it gives the source to group or
others, the next launch of any account granted that directory leaves that
row without a view and names the source on stderr; the human restores the
mode. Root does not silently undo an owner's permission change. Arbitrary
deletion or renaming of the source by its owner removes the account's view
at the next launch. A refused source, and a view td-jail leaves out, shows
only in the service logs: a grant request ("Grant requests") refuses a
source that fails these checks when it is made, but nothing tells the
human in the session when one fails them later.

td-jail runs as the account, which may search its 0710 view directory but
not read it, so it holds each directory on the way to the manifest as an
`O_PATH` descriptor, checks its metadata, and opens only the manifest for
reading, through that descriptor; the views it reaches by path, for
`lstat` and the bind.

Application activation uses the same application policy reader, the
image's declarations joined with the workload account ledger, in the
broker, jail, portal, compositor and audio daemon. Broker registration
requires the assigned application UID. The human UID cannot register
an application, and confined peers cannot register another instance.
The portal validates broker-reported UID plus app name against its loaded
policy for both credential retrieval and FileChooser. Public Wayland admits
the human, the live installer wizard's UID 990 and assigned application
UIDs; audio admits the human, its own service, the assigned Firefox UID
and, for the output's level and mute alone, the compositor's UID. Compositor control and
readiness remain human-only, and the private portal channel remains UID 991.

Mail, news and web each have a fetch daemon running as their own account,
at `/run/user/65537/td-fetch/socket`, `/run/user/65538/td-fetch/socket` and
`/run/user/65540/td-fetch/socket`, respectively (td-web/DESIGN.md §3).
Each runtime directory is mode 0700 and its socket mode 0600; a jail takes
only its own account's service directory. These daemons share neither
connections nor credentials with one another or the human's fetch daemon.
A daemon shares its own application's UID domain, outside that jail.
Production application units use the typed root launcher with null
application stdio.
Bus evidence connects as the human observer and independently checks the
subject application UID against the immutable policy. An unjailed service
UID retains launcher filtering and is not an unrestricted bus observer.

Jail admission permits only the listed views' source identities,
including their roots, through the otherwise reserved home boundary. It
derives each identity by the derivation publication used: the mount
covering the human's home (the topmost mount at the home or, failing one,
at its nearest ancestor), joined with the home's path below that mount's
mountpoint and then with the listed directory's path. Mounts below the
home, between it and the directory or at the directory, do not count:
nothing need be mounted at the source, and a view of a mount stacked
over the source or over a directory between it and the home is refused.
A view root the kernel shows with `//` (`PATH//deleted`, a removed
directory) is refused, and roots are compared byte by byte, so a
`PATH//deleted` root never counts as nested in, or apart from, another.
The maintenance backing-volume ancestor remains read-only and grants no
sibling state. Nested mounts pointing outside
the declared human source and protected mounts at or below it are
refused.

Nothing pins the source's name while its views exist. If the human
renames or removes a granted directory, a running jail keeps showing the
old directory, and the next launch releases the stale view and publishes
the directory the row now names, or none.

## Workspace launch intake

Root runs every sandbox (WORKLOADS.md, "Launch path"; td-sandbox/DESIGN.md)
through `td-authd workspace-serve`, a root daemon td-svc runs on every
desktop boot after firstboot (td-svc/DESIGN.md, `workspace-intake`): it
creates and deletes sandboxes, lists and changes their grants and network,
and starts a shell or a command in one as the sandbox's own account; and
it creates and deletes td-agent's workspace slots and starts a workspace
instance, td-agent's jailed tool host, in one as the slot's own account
("Workspace instances"). Its
socket is `/run/td-authd/1000/workspace` (`WORKSPACE_INTAKE` in
`engine/src/workload_accounts.rs`), beside the other intakes: owned by
the primary human, UID 1000, at mode 0600 in the root-owned 0755
`/run/td-authd/1000`, bound blocking and unlinked by the service that
made it. Each accepted connection's `SO_PEERCRED` uid must be 1000;
another's connection, root's, an application's or a sandbox's own
account's included, is closed unanswered. At most 148 connections are
served at once, over every sandbox and slot: at most 16 of them sandbox
launches and at most 128 workspace instances, 32 of them in one slot,
each holding its thread until its shell, command or instance ends, so
open shells and instances never keep another verb, answered and gone,
from being served, nor fill each other's places; a connection past any
bound is refused. A failed accept never ends the service, which would end every
shell it launched: an interrupted one, or one whose peer gave up, is
retried at once, and any other is logged and retried after a pause of
50 ms, doubled for each failure in a row up to one second.

The peer sends one request, at most 8192 bytes, within two seconds, read
byte by byte to its newline so nothing after it is taken; single spaces,
no control character:

```
start|start-home NAME RUNTIME TERM
run|run-home NAME RUNTIME pty|pipes TERM WORD...
create NAME
delete NAME
status NAME
grants NAME
grant NAME ro|rw PATH
revoke NAME PATH
network NAME off|host
workspace create SLOT
workspace delete SLOT
workspace status SLOT
workspace launch SLOT development|isolated RUNTIME WORD...
```

`start-home` and `run-home` add the fixed spec line
`home-location=personal` after the account's `home` line. The jail derives
the mount destination from the primary account. Both forms use the same
account storage and manifest grants as `start` and `run`.

The primary can prefix a sandbox launch line with `kvm `. This records
`device=kvm` in the root-owned launch spec after `home` and any
`home-location` line. The prefix is accepted only for sandbox launches.
The prefix's four bytes are outside the ordinary 8192-byte request limit.
Root requires the host's character device 10:232 at `/dev/kvm` with
the desktop's root:1000 ownership and mode 0660. It uses the installed
`mknod` applet to create a fresh character device 10:232 next to the
sealed spec, with the spec's decimal filename plus `.kvm`. Its mode is
0600 and it is owned by the sandbox's UID and GID. The spec directory
permits traversal by that account's group and gives root sole write
access. After the launch ends, or on a refusal after creation, root
removes the spec and its backing node. Service startup clears stale
specs and nodes in the same root-owned tree.

A sandbox launch may prefix its request with `mounts N` and N lines
of `SOURCE<TAB>DEST`. N is 1 to 32. Each path is at most 1024 bytes.
The same request deadline applies throughout. Root validates the layout
and appends its `mount=SOURCE<TAB>DEST` lines to the sealed spec. The jail
applies them only to grant views it independently admitted for this account.
The request worker reuses one line buffer for the preamble, command and
plan. Its allowance covers those reads, the retained arguments and mount
rows, and appending the rows to the launch spec. A refusal fits in a
fixed buffer, including when the worker has spent its last attempt.

`NAME` is a ledger name (td-sandbox's old names that begin with a digit
or a hyphen are not), `RUNTIME` `native`, `native-glibc`
(`flathub_app::NATIVE_GLIBC`, td's own trees with td's glibc at `/lib`
and `/lib64`, which nothing installs; td-sandbox's alone, so `workspace
launch` refuses it) or a declared Flathub runtime's td name
(`flathub_app::FLATHUB_RUNTIMES`), `TERM` a terminal type of
td-sandbox's relay grammar (1 to 64 ASCII letters, digits, `-`, `_`, `.`
or `+`). A `run` word is `x` and its argument's UTF-8 bytes in lowercase
hex, no NUL, at most 128 words, the first not empty, so any argument is
one word. `PATH` is the rest of the line, relative to the human's home,
at most the grant table's path bound; the writer validates it. `SLOT` is
one of td-agent's slots, `agent-1` to `agent-960` or `review-1` to
`review-64` (`workload_accounts::workspace_slot`), never a sandbox's
name: the `workspace` verbs name the ledger's workspace rows and the
others its sandbox rows. A `workspace launch` line may be up to 64 KiB
and its plan follows it ("Workspace instances"); every other line stays
within 8192 bytes. Anything else is refused. The socket's read timeout is
cleared before the connection goes on.

Requests on one sandbox or slot are ordered in memory, keyed by kind and
name, so a sandbox and a slot never share an order: a `create` or
`delete` runs only while none of its launches or instances, grant reads
or changes and `status` runs, since either reads or changes its home and
rows, and no other request on it starts while one does. Two launches of
one sandbox or instances of one slot, and a sandbox's grant reads and
changes, may run at once. Request `2c` runs in another root process and
is not ordered with them (below).

### Launches

`start` asks for `/bin/sh -i`. Root resolves the native shell on the
host. With a runtime the relay resolves the fixed path inside the jail.
No caller selects this shell; `run` for the command its words give, on a PTY or on pipes. For an
admitted launch root:

1. reads the ledger as every consumer does and requires the sandbox's
   own row, never an application's or a workspace's of the name; it adds
   none;
2. for a named runtime, requires its store's `current` below
   `/var/lib/td/runtimes`, refusing with a direction to install it in
   td-software; td-jail still holds it at the launch and stays
   the authority, and a collection between the two fails the launch
   after the answer;
3. runs `td-firstboot prepare-workload 1000 sandbox NAME` as it runs
   `allocate-application`, with the same 30-second bound, which finds
   that row under the principal lock, refusing when a deletion took it
   since step 1, restores its home's mode and prepares its
   `td-workload-UID` delegation again, which the volatile hierarchy lost
   at the last shutdown ("Workload account ledger"); the uid it answers
   must be the row's;
4. publishes the account's grant views ("Application filesystem
   grants"), executable by its kind, and reads its network row from the
   same table;
5. writes the launch's spec, root's at mode 0640 with the account's
   group, one new link named by a launch counter in
   `/run/td-authd/workspaces/UID`, root:UID mode 0710 below the root
   0755 `/run/td-authd/workspaces` (`WORKSPACE_SPECS`), which the
   service empties when it starts, since every jail ends with the
   service that launched it:

   ```
   format=1
   profile=development-offline
   runtime=RUNTIME
   entry=/td/store/...-td-sandbox/bin/td-sandbox
   home=/var/lib/td/workloads/UID
   ```

   `profile=development` where the network row is `host` and
   `development-offline` without one; `runtime` only for a declared
   runtime or `native-glibc`, whose launch checks no store and whose
   shell is td's as `native`'s is; the entry `/bin/td-sandbox`
   resolved; the account's home. It
   names no directory of the human's: the account reaches those only
   through its manifest's views. A failure after the spec's creation
   removes it;
6. answers `ok` and a newline, then runs `td-login exec-service-as
   tdwUID -- /bin/td-authd workspace-exec UID PID SPEC MODE TERM --
   PROGRAM [ARG...]`, the connection its standard input and output and a
   private socket pair's end its stderr, in an empty environment at `/`.
   `PID` is the service's own, the jail's launcher. Root keeps no copy of
   the connection, reads what the helper writes on stderr to its end,
   keeping the last 512 bytes, and logs the last line with the exit
   status however the launch ends, then removes the spec.

A refusal at any step before the answer is `refused`, a space and the
reason, one printable line of at most 200 bytes, and the connection
closes. Everything that can fail after the answer reaches only root's
log, `/var/log/svc/workspace-intake.log`: the helper's start, td-login's
switch and placement, `workspace-exec`'s checks, td-jail's refusals (a
view a concurrent launch is replacing among them, below), and the
command's end. The requester sees the connection close; td-sandbox treats
an end before the relay's first frame as a failed start and one before
its exit frame as an unreported end, and names that log for both.

`workspace-exec`, run as the account, takes only a sandbox's or
workspace's uid, a positive launcher pid, that uid's spec below root's
tree, for a sandbox `pty` or `pipes` and a terminal type, and, after
`--`, a command of at most 128 words; checks, as `application-exec` does,
that its credentials are the account's in every column with no other
group and no capability and that it is in its own
`td-workload-UID/session` leaf (by the shared `delegation`), so a failed
placement is fatal; then execs `/bin/td-jail --workspace PID SPEC
--inside MODE TERM PROGRAM [ARG...]`, or for a workspace instance, which
names no relay, `/bin/td-jail --workspace PID SPEC ARG...`, with an empty
environment at `/`. td-sandbox's relay inside the jail
opens the PTY, or the pipes, and runs the command (td-sandbox/DESIGN.md,
"Process and terminal ownership"), and the requester speaks its framed
relay protocol on the connection after the answer.

td-jail's workspace kind admits that caller as a ledger account
(`applications/jail.md#the-workspace-kind`): root's spec, the account's
home, its manifest's views at the human's paths and the intake's
connection as its channel. The account and the jail share one identity:
uid and gid the account's inside and out. The jail's launcher is the
service, whose launch thread waits for it, so stopping or restarting
`workspace-intake` ends every shell it started. Two launches of one
sandbox each run their own jail; their publications take the account's
lock in turn. A jail that has bound its views keeps its own copies,
whatever a later launch releases. One that has not yet bound them,
because its td-jail is still starting while a second launch republishes
after a revocation or a rename, may find a listed view released, or the
manifest replaced, under it: td-jail then refuses that launch, after its
answer, and the command does not start. The race fails closed and is
logged; nothing serialises a launch's binding against another's
publication.

### Workspace instances

A workspace instance is td-agent's jailed tool host (td-agent/DESIGN.md)
run in a slot as the slot's `workspace` ledger account `tdwUID`
(WORKLOADS.md, "A launch"), reaching the human's directories only through
views root publishes for it from the instance's plan. The unconfined
td-agent workspace stays the human's and never comes here. `workspace
launch SLOT PROFILE RUNTIME WORD...` names td-jail's profile,
`development` (the host's network) or `isolated` (its own with loopback
alone), `native` or a declared runtime, which only `development` may
name, and the entry's arguments, words as `run`'s are. Its plan follows,
one line per directory and then a line `end`, all of it within the line's
64 KiB and the request's two seconds:

```
ROLE PATH
end
```

`ROLE` is a td-jail spec key, `worktree`, `checkout`, `repository`,
`read` or `write` (`workload_grants::Role`), and `PATH` the rest of the
line, relative to the human's home. Root admits each by
`workload_grants::validate_role`: a path `validate_path` admits, the
directories every grant refuses refused, or one of td-agent's own trees
below the `.local/share` and `.local/state` it reserves, only in the
listed roles:

- `.local/share/td-agent/ws/W/R.git`, a workspace repository, as
  `repository`;
- `.local/share/td-agent/store/S.git/objects`, the shared object store,
  as `read`;
- `.local/state/td-agent/jail/ID/scratch`, ID 32 lowercase hex digits, a
  conversation's scratch worktree, as `worktree`;
- `.local/state/td-agent/review-runs/review-N/source`, with N from 1
  through 64, as `checkout` for maintenance or `read` for tools;
- that review's `repository.git`, as `repository` for maintenance or
  `read` for tools; and its `scratch`, as `worktree`. No review parent,
  slot lock, private home or descendant is admitted by this exception;
- `.local/state/td-agent/conversations/ID/review/review.git/objects`, ID
  32 lowercase hex digits, the GUI's staged review objects, as `read`.
  No conversation parent, record, repository configuration or object
  descendant is admitted by this exception.

Each name is 1 to 255 ASCII letters, digits, `-`, `_` or `.`, the first a
letter or digit, a `.git` name with a stem. No two entries may be one
directory or nested, and a plan names at most 32. A refused plan is
refused `final: ` and the reason. For an admitted instance root:

1. requires the slot's own `workspace` ledger row, adding none;
2. requires a named runtime's store, as a sandbox launch does;
3. runs `td-firstboot prepare-workload 1000 workspace SLOT` at the
   account's first instance since the service started, and not again
   until a `create` or `delete` of the slot, or an instance of it that
   failed, forgets it: the delegation and the home's mode last the boot,
   a slot deleted and created again is prepared again, and an account
   whose tools changed its own home's or scratch tree's mode has it
   restored at the instance after the one td-jail refused for it. An
   instance fails when its helper or td-jail cannot start or it exits
   unsuccessfully;
4. holds the plan among the plans of the account's running instances,
   kept in the service's memory by launch: one directory is shared only
   in one role, so a plan that names a directory another running
   instance holds in another role (at the other access, or with or
   without a repository's read-only chain over its hooks and config),
   or one nested with it, is refused until that instance ends, and so
   is one that would take the account past 32 directories in all;
5. publishes the account's views from the union of those plans
   ("Application filesystem grants"), under the account's lock, the
   union read under it, so the last publication always lists every
   running instance's directories: a directory two instances name is one
   view, and stays while either runs. It requires each plan entry among
   the published views at its role's access, refusing one that is absent
   or not the human's own, which td-agent may make and ask again. No
   grant table row is read or written, and nothing of the human's moves;
6. writes the instance's spec as a sandbox launch's is written:

   ```
   format=1
   profile=development
   runtime=RUNTIME
   entry=/td/store/...-td-agent/bin/td-agent
   program=/td/store/...-td-txt/bin/td-txt
   home=/var/lib/td/workloads/UID
   scratch=/var/lib/td/workload-scratch/UID/tmp
   scratch=/var/lib/td/workload-scratch/UID/var-tmp
   scratch=/var/lib/td/workload-scratch/UID/shm
   scratch=/var/lib/td/workload-scratch/UID/run
   ROLE=/HOME/PATH
   ```

   `profile` and the four `scratch` lines, the account's own tree
   ("Workload account ledger"), only for `development`; `runtime` only
   for a declared one; `/bin/td-agent` and `/bin/td-txt` resolved, never
   a program the caller names; then a line per plan entry, by role in
   that order, naming the human's directory at its persistent path;
7. answers `ok` and runs the jail as a sandbox launch does, with no
   relay: the entry's arguments follow `--`, and td-agent's tool host
   speaks on the connection itself.

For a workspace instance root retains a monitor clone of the accepted socket
and a completion clone until its teardown finishes.
Every 20 ms it uses the shared raw module's fixed `poll` wrapper with one
borrowed Unix stream, `POLLRDHUP` and timeout zero. A write-half close,
hangup, error or invalid descriptor ends the helper even if tool bytes
remain unread; a poll error fails closed. Root consumes no protocol byte.
It drains stderr nonblocking, at most sixteen 4096-byte reads per turn,
retaining the same bounded tail, so flooding cannot starve the check.
Normal exit is reaped; disconnect, setup failure and unwinding kill and
reap the owned helper through std. The jail's parent-death chain takes
its namespace down. Root finishes its view-release attempt, removes the
spec and returns the active claim before dropping the completion clone.
Remaining jail holders can delay the client's EOF until they too have
exited; EOF never precedes that claim's return. Sandbox
relays retain their own lifetime protocol and root keeps no clone there.
This adds a value-pinned poll caller to the existing instruction, recorded
in `unsafe/td-authd.md`; it adds no instruction or descriptor adoption.

When the instance ends, failed or not, root takes its plan from the
account's and publishes the account's views again from the rest, so a
view only it named is released and one another running instance names
stays; a refusal after step 4, or a panic of its thread, does the same
before its answer. A failed republication is logged and leaves the views
until the account's next instance or shutdown. td-jail examines and
binds, of the views the manifest lists, only those the spec's lines name
(`applications/jail.md#the-workspace-kind`), so an instance never binds
another's directories and a sibling's publication or release never
fails its launch. A view a running instance bound is never released
under its jail, which holds its own bind; a republication may release a
view whose source has gone, which only a later instance would bind.

`workspace-exec` takes its relay-less form only for a uid the ledger's
`workspace` rows hold, and its relay form only for a `sandbox` row's.

### Creation, deletion and grants

A sandbox or slot the ledger holds is **held** when the grant table
holds any row of its name, the account's home holds anything besides
root's deletion mark, or any directory of its scratch tree holds files.
A slot is also held while its delegation's `cgroup.events` says `populated
1`, which a conversation that ended without deleting its slot leaves for
the next to refuse rather than inherit. A home that is absent, or root's,
private and empty, holds nothing and bears no mark: a creation stopped before
firstboot gave it to the account, and the next one completes it. Before firstboot publishes the tree at mode 0710, a missing child or an
empty root-owned staging directory permits creation to resume. A listing
with files counts as held even then. Root reads each top-level
listing alone, through a descriptor that follows no link and must be the
account's, and walks nothing. `status` answers `ok absent`, `ok free UID`
or `ok held UID`.

`create` never goes over a held sandbox or slot: it answers `refused
exists`, a reason td-sandbox and td-agent read by its word, for the human
to adopt it or delete it. Otherwise it runs `td-firstboot
allocate-workload 1000 sandbox NAME`, or `workspace SLOT`, under the same
30-second bound, the one path by which the intake adds a ledger row,
which finds an existing row rather than adding one and prepares its home,
takes a deletion's mark from the home, and answers `ok UID`: a free
sandbox or slot, a deleted one among them, is created again with nothing
lost, and a slot's account is prepared again at its next instance.

`delete` runs only while no launch or instance of the name does (the
order above), and, when the ledger holds the name, first ends every process of
the account's `td-workload-UID` delegation, its own subtree included, by
writing `1` to the delegation's `cgroup.kill`, root's, which no process
of the account can escape since it can move none out of its delegation,
and waits up to ten seconds, by `cgroup.events`, for it to hold none; an
absent or empty delegation is written nothing, and processes still
there at the deadline refuse the deletion before anything else, which
may be asked again. What ends is what its launches and instances left:
a workspace's background jobs. It clears every
grant row of the name, directories, sockets and network, through the
grant table's one writer (`td-firstboot grant-table 1000 clear sandbox
NAME`, or `workspace`, "Workload grant table"); then, when the ledger
holds the name, it prepares the account as a launch does and has it
empty its home as itself: `td-login
exec-service-as tdwUID -- /bin/td-authd workspace-empty UID`, whose
checks are `workspace-exec`'s, opens the home without following a link,
requires it to be the account's, and removes everything below it
iteratively, each directory opened by a handle that follows no link and
given back its owner's mode first, links and files removed without being
followed, refusing past 128 levels, and walking again, at most four
times, until the home lists empty. The account then empties each of its
four scratch directories the same way and restores mode 1777 through
a handle that follows no link. An absent tree has nothing to empty. Root walks no tree a
workload wrote.
Root then marks the home deleted: a new file of root's, `.td-deleted`,
made through the home's descriptor and never through a link. It answers
`ok`. A refused clear stops the deletion before the home, and a home not
emptied is not marked; a name without a ledger row has nothing to end
or empty. A deletion's refusal that came before the emptying began, the
order above's among them, is `no file deleted: ` and the reason. Every
other refusal of a deletion, and an answer that never comes, leaves open
whether files went: td-agent then tells the person that they may be gone
(td-agent/DESIGN.md). The ledger row stays until a new sandbox needs its
place ("Workload account ledger"). A marked
sandbox or slot takes no launch or instance and no `grant`, `revoke` or
`network`, each refused `deleted`, until it is created again; its
listing and `status` still answer. Views an earlier launch published
stay mounted until the account's next launch republishes or shutdown,
and no launch of the deleted sandbox runs to use them; a slot's were
released when its last instance ended.

`grants` answers `ok UID NETWORK COUNT` and COUNT lines of `ACCESS`, a
tab and `PATH`, every directory row of the sandbox, after the account's
ledger row is found. `grant`, `revoke` and `network` run the writer as
request `2c` does ("Grant requests") and answer `ok added`, `ok
changed`, `ok unchanged` or `ok revoked`. Both reach the table through
grant_requests' one spawn path. A writer's refusal is passed on, by its
reason, after `final: ` when asking again cannot change it: every
refusal of root's validation or the writer but the writer's busy table
(`workload_grants::BUSY`). A failure of the writer itself is logged and
the requester told to see the log. No other refusal of the intake's is
final: a claim's, a deleted sandbox's, `exists`, or a failed allocation,
which root cannot tell from a full ledger. Request `2c` changes the same rows from another root
process, which the per-sandbox order above does not reach: a grant it
makes while a deletion runs can leave a row on the deleted name. That
fails closed: the name is held, and creating it again is refused
`exists` rather than inheriting the row.

The service needs no human program's help to be reached, so any program
running as UID 1000 may create a sandbox that is not held, delete and
change any sandbox and start a shell or command in any the ledger holds
that is not deleted, with that sandbox's grants and network; and may
create, delete and start an instance in any workspace slot, with any plan
root admits of the human's home
(`td-login/threat-model/assets-and-adversaries.md`).

The controller is safe std over the shared peer-uid query; its
descriptors are the accepted socket and the stderr pair, handed to the
child through std's `Stdio`, and its kill and population reads are plain
files of the delegation opened through its descriptor (`unsafe/td-authd.md`,
"Workspace launch intake"). Confinement tests pin its source, its fixed
helper, jail and emptier argv, the peer rule, its one allocation per
kind at `create` after the held check and without any deletion, its
instance order, its deletion order with the processes ended first, its
views published only from plans, and its one use of each prior check.

## Immutable consent description prerequisite

`consent.rs` supplies a bounded, immutable public description for the
trusted renderer. The canonical wire value is `TDCONS02`, a nonzero 32-byte
operation nonce, a big-endian u32 human UID, and a one-byte operation.
Enrollment (1) adds platform profile 1 (TPM PCR 7), the recovery policy (1
second token, 0 explicitly unrecoverable, matching TDENROL1) and step (1
create primary, 2 prove primary, 3 create recovery, 4 prove recovery). An
unrecoverable request refuses either recovery-token step. Unlock (2) adds
role 1 primary or 2 recovery. Credential write (4) adds role 1 primary or 2
recovery, then big-endian u32 application and requester UIDs, then a
one-byte length and ASCII bytes for each application and credential name.
The reserved whole-disk description (6; preserve form 38), no longer
issued by td-authd, adds a big-endian u32 requester and u64 capacity
in bytes, then one-byte-length fields for the disk's kernel name (1 to 31
ASCII alphanumerics, hyphen or underscore), its model and serial labels, the
hostname (1 to 63 bytes) and the username (1 to 32), then the first eight
bytes of the deployment ID and one storage byte, 0 unencrypted or 1
device-bound, any other refused. A label's length byte is 0xFF when the
disk reported none, and otherwise its length (at most 32 for the model, 24 for
the serial) with bit 7 set when it was cut. Its bytes are the canonical
escape of what the disk reported: printable ASCII other than space and
backslash as itself, backslash as `\\`, space as `\s`, every other byte as
`\xNN` in lowercase hex, cut before the first escape that would pass the
width; a cut label has no room left for another escape. Hostname and
username are printable ASCII without space or backslash, and the requester
must equal the owner. The widest value is 253 bytes. The whole value is at
most 256 bytes; unknown tags, truncation and trailing bytes refuse. Tag 3,
a retired write form, stays unassigned.

Login-key operations ("Login keys and session lock" below) take tags 7 to
10: session unlock (7), first enrollment (8), key addition (9) and key
removal (10). Each adds a big-endian u32 account, which must equal the
owner, then the key count before and after the operation, one byte each.
Unlock has 1 to 8 keys and the same count after. Enrollment has 0 before
and 1 or 2 after, then one byte naming the new key the step concerns, 1
through the after count. Addition has 1 to 7 before and one more after.
Removal has 1 to 8 before, then a one-byte count of 1 to 8 and that many
slots, and after is before less that count. A slot is its 1-based
position in the record's canonical slot order (one byte, at most the
before count), which the key-management screen's digits name, then its
fingerprint; positions strictly increase. A fingerprint is the first four
bytes of the credential ID's SHA-256, so two slots may share one, and the
position tells them apart: the authorize step's client-data hash binds the
record digest, which fixes the order. Then one step byte and the step's
fields:

| Step | Byte | Fields |
| --- | --- | --- |
| identify | 1 | none |
| authorize | 2 | fingerprint, retries |
| create | 3 | retries |
| prove | 4 | fingerprint, retries |
| repeat | 5 | fingerprint, retries |
| probe | 6 | fingerprint |
| unlock | 7 | fingerprint, retries |
| connect | 8 | none |

Steps 1 to 7 are the client-data phase bytes of `td-login/TOKEN-LOGIN.md`,
which reserves 8 for connect. Connect, in which the person connects the
next new key alone, sends no assertion and has no client-data phase: it is
the presentation root derives before a create step, whose retries only
the connected key can answer. Identify asks nothing of the person; probe
asks no PIN, but its no-PIN assertion asks for a touch, which its rows
say (`KEEP IT CONNECTED AND TOUCH IT`). Retries, on
exactly the PIN steps, are one byte: the key's own getPINRetries answer,
shown as the key's claim; the codec takes any value and admission refuses
zero, since the worker reports a key with none left as PIN blocked instead
of presenting a PIN step. A step's fingerprint names the identified
baseline slot (authorize, unlock) or the credential just created (prove,
repeat, probe). An identified fingerprint is the key's own answer to the
silent identify probe: it shows which enrolled credential the key
claims, not proof that the connected key holds it, which only the
following signed assertion gives. The only orders are
identify, unlock for unlock; identify, authorize for removal; identify,
authorize, connect, create, prove, repeat, probe for addition; and connect,
create, prove, repeat, probe for each new key of an enrollment in turn. A
step outside its operation's list refuses. The widest login value, a
removal of eight keys at its authorize step, is 98 bytes.

Step admission has two parts. The descriptions alone decide a step's
shape, which a reader without the record or the device can check, as
the compositor's private client does (`td-compositor/DESIGN.md`,
"Login-key operations"); root's record and the
worker's report decide its fingerprints. `Request::login_start` is the
first presentation's shape: a login operation's first step (identify, or
connect for an enrollment's first key, never a later key's).
`Request::login_successor` is a next step's: it refuses unless the next
description keeps the nonce, owner, operation, account, counts and
removal slots; its step is the one legal successor, an enrollment's probe
moving to the next key's connect; a repeat or probe names the credential
the step before it named; and a PIN step's retries are not zero. It
answers `Last` when that step is the operation's final one (unlock's
unlock, removal's authorize, the last new key's probe), after which every
step refuses, and `Next` otherwise. A step either admits may still be
one root refuses. Both see one step and its predecessor, so a rule that
spans further is the reader's own: in an addition the new key's prove,
repeat and probe never name the key that authorized it, which root
derives from the baseline and a reader without it must remember from
the authorize step.

`Request::begin_login` builds root's first presentation of a login
operation: `login_start`, then the baseline, as below.
`Request::admit_login_step` is root's pure check on a worker's next step,
amendment 4 below: `login_successor`, then the device data. The baseline
is the presented record's slot fingerprints in canonical order; the
created fingerprint is the credential the worker reported creating in the
current key's ceremony. It refuses unless the baseline holds the before
count (none for enrollment) and each removal slot's fingerprint at its
position; an authorize or unlock fingerprint is in the baseline; a prove,
repeat or probe fingerprint is the reported credential, which no baseline
slot names; and no credential is reported before prove. Its answer is the
successor's; the operation's commit is legal only after `Last`. Root's
supervision (`login.rs`, "Login-key operation supervision") calls
`begin_login` and `admit_login_step`, and the worker
(`td-secret/DESIGN.md`) applies the same admission to each step before
presenting it. `LoginStep::asks_pin` names the PIN steps,
`Request::is_login` and `Request::login_step` read a description, and
`Request::login_ceiling` is the operation's deadline, amendment 6:
`LOGIN_CEREMONY` (120 seconds) per key ceremony, `LOGIN_TWO_CEREMONIES`
(240) for two, plus `LOGIN_READING` (120) for an operation that
discloses; `LOGIN_TWO_KEY_ENROLLMENT` (360) is an ordinary two-key
enrollment's, and `LOGIN_LONGEST` (480), a two-key enrollment by disk
proof (amendment 10), the largest. Root bounds its
operation by these constants until its first step, then by that step's
`login_ceiling`, which the worker takes too, and reads a step and
whether it asks for a PIN through these accessors.

A disk proof's descriptions (amendment 10, tags 13 to 15) carry
`Operation`'s `proof` in every step, `Request::login_proof` reads it, and
three entries admit them. `begin_login` refuses a proof, so root begins
one with `Request::begin_proof`: `begin_login`'s rules, then the proof's
first step one the storage worker's baseline offers (`DiskProofs`: a
`recovery-key` marker for the recovery-key step, a fido2 token for disk
identify). `Request::admit_proof_step` admits the storage worker's next
step as `admit_login_step` does, but against that baseline: a disk
authorize step's key names one of the header's fido2 tokens, never a
login slot, and `admit_login_step` refuses every proof step.
`Request::begin_proven` is the login worker's start rule: the proof's
last step of the first key, its retries not zero, against the worker's
own record, answering `Last` for a removal, whose commit follows it, and
`Next` otherwise. A proof step's key ordinal is always 1, since the
proof is made once, before an enrollment's first key.

The human UID is 1000 through 65533; the external application UID is 65536
through 98303, the account ledger's application range. A write's requester must equal its human owner. Names are
at most 64 ASCII bytes: application names share the launcher predicate,
credential names admit alphanumerics, hyphen and underscore and retain case.
The value contains no credential bytes, file path, executable or arbitrary
instruction text. Rendering shows every human-relevant operation argument, token role or
recovery choice; the nonce is retained but not shown. Enrollment binds the
fixed TPM PCR 7 profile in its canonical encoding and refuses other tags.
This means exactly SHA-256 PCR selection `7` (mask bit 7 alone); the
store's other supported PCR selections are deliberately unencodable in
this prompt profile. The authority must refuse those selections, never
map a different mask onto this label. Spaces and dots are excluded from
credential names, and spaces and backslashes are escaped or excluded in a
disk installation's labels and names: indented continuation text cannot
imitate the fixed labels or token instructions.

A disk installation shows its disk name, size in decimal GB and exact
bytes, model and serial (`NOT REPORTED`, `REPORTED EMPTY` or `(TRUNCATED)`
where they apply; each marker holds a space, which a label always escapes),
that all data on the disk will be lost, the hostname, user and deployment
ID prefix, its storage with automatic login (`UNENCRYPTED STORAGE,
AUTOMATIC LOGIN` or `ENCRYPTED TO THIS COMPUTER, AUTOMATIC LOGIN`, the
latter device-bound storage; login is the v1 plan's fixed policy), and
`ENTER: ERASE AND INSTALL   ESC: CANCEL`. The
widest summary, with its time line, is shown whole on a 1024x768 output; a
smaller output that cannot hold every row refuses, as for any request. The
summary is display only and does not bind the installation plan: the
operation that presents it must bind the plan itself. The plan admits
longer disk names (64 bytes) and backslashes in names, which this summary
refuses, so the producer must narrow those or refuse the plan before
consent; a kernel disk name is at most 31 bytes. "Whole-disk installation
intake" below presents it. All consumers pin the codec source and its
tests assert the complete public argument display.

A login prompt shows the operation with its key count as `(BEFORE ->
AFTER KEYS)`, an enrollment's `NEW KEY K OF N`, the account UID, a
removal's slots as `POSITION:FINGERPRINT`, two to a row under `REMOVE:`
with continuation rows aligned beneath, and `LOGIN WILL NOT NEED A KEY`
when a removal leaves none. Every login row is at most 34 columns
(`PROMPT_COLUMNS`), the renderer's width at its narrowest accepted output
of 320 pixels, so wrapping never splits a fingerprint. Then the step:
which key to connect or remove, or the step's fingerprint in lowercase
hex, and on a PIN step `N PIN ATTEMPTS LEFT ON THIS KEY` and `ENTER ITS
PIN, THEN TOUCH THE KEY`. Unlock alone omits its count, which it does not
change and which its bytes still bind: the lock surface shows the prompt
to whoever is at the machine. A disclosure step's rows end with its
disclosure, whose rows include `LOGIN WILL NOT NEED A KEY` for a removal
leaving none, then the approval rows, which replace the generic Escape
row ("Elevation operations").

These are structural checks, not caller admission or proof of
randomness. The private root unlock and enrollment workers in
`td-secret/DESIGN.md` consume this codec. The paired authority exposes its typed private
session extension; the paired compositor supplies physical enrollment and
unlock choices and their exact presentation receipts. The separate public
credential intake below accepts one queued write without opening a prompt.
The authority must pin the requester and credential input, admit
the application from deployment policy, own an immutable operation under
its fresh nonce, and bind its token challenge to the complete canonical
description. The compositor's presentation receipt is necessary but
insufficient: cancellation, peer loss, deadline or request replacement
must invalidate authority before committing any write or release. The
renderer and its private session client are specified in
`td-compositor/DESIGN.md`.

## Physical console power

The admitted compositor's private session request `21 00` asks for restart;
`21 01` asks for power off. Other lengths or values refuse. The compositor
requires a fresh physical choice on secure attention, then a visible named
confirmation and fresh Enter timestamped after its frame completed; Escape cancels before the request. No public
socket, application request, account password or token enrollment is involved.
This authorizes only physical console power, never a credential operation.

Root requires a prepared, idle session and refuses while revocation is
restarting. It runs only `/bin/td-svc reboot` or `/bin/td-svc poweroff`, with
empty environment, `/` cwd and no inherited channel. The existing bounded
inspection helper caps stdout at 128 bytes and the exchange at two seconds,
then reaps within 50 ms. Only successful exit and the exact supervisor
acceptance for the chosen verb count as success. Reply `a1 00` means accepted,
`a1 01` busy/unprepared, and `a1 02` failed or uncertain. The client claims the same atomic execution decision as other commits before
sending; cancellation that wins first sends nothing. There is no automatic
retry: a lost reply may follow acceptance. The ordinary supervisor performs
ordered service teardown, sync and unmount before the power applet.

### Suspend to idle

Physical secure attention also offers Sleep. Request `25 00` reports that
no login lock was required; `25 01` carries the paired compositor's receipt
that the enrolled/unavailable session's lock frame reached the display.
Only these exact frames start a suspend. Root requires the same prepared,
idle slot as console power and refuses during revocation restart. For `00`,
it reads the login predicate afresh and refuses any enforced state; the
live medium is unenrolled as for `1a`. The compositor is the trusted source
of presentation receipts; no public socket admits this request.

Root starts the fixed `/bin/td-authd suspend-system` helper through the
existing bounded inspection launcher, with empty environment, `/` cwd,
null stdin, a stderr tail and private stdout. The helper requires the
existing root,
single-thread, no-controlling-terminal and standard-descriptor admission.
It holds an exclusive root-only `/run/td-suspend.lock`, requires `mem` and
`s2idle` in the kernel's power interfaces, selects `s2idle`, reads the bounded
`wakeup_count`, writes that same canonical number back and writes `mem` to
`/sys/power/state`. Each sysfs write is one write, with short writes refused;
a wakeup-count failure refuses entry without retry. No caller supplies a
path, mode or command. Hibernation remains disabled.

Reply `a5 00` means pending, `a5 01` busy/unprepared and `a5 02` refused or
failed. Exact request `26` polls, returning `a5 00` until the helper is reaped,
then `a5 03` only for successful exit with exactly `suspend returned\n`, or
`a5 02` otherwise. Polling with no pending helper fails. Completion releases
the slot; until then no other slot-taking request is admitted, and revocation
waits. The helper has 60 seconds of monotonic time (Linux excludes time
asleep); timeout kills it and the slot stays held until it is reaped. Peer
teardown kills and reaps it before generation cleanup, as for inspection.
The client polls through ordinary bounded channel exchanges and never
resubmits an uncertain request. Successful return says the kernel's entry
write returned, not that hardware reached its deepest sleep state.

## Private token child supervision

`unlock.rs` owns one root-private `td-secret unlock-operation --uid
1000`, `td-secret enroll-operation --uid 1000`, or
`td-secret write-operation --uid 1000` child. The paired service calls this controller through the
private session extension below. The paired compositor enforces physical
selection, exact immutable step presentation and cancellation before commit.
This private controller exposes no public listener and performs no automatic
release. Its paired root caller enforces startup and session admission before
constructing the production controller; queued writes arrive through the
separate credential intake and require physical selection.
The child independently requires root; this controller adds no
credential switch. It generates a fresh kernel-random nonce for a typed
Unlock role, an Enroll request starting at CreatePrimary with one explicit
recovery policy and the fixed SHA-256 PCR 7 profile, or a Set request with
the admitted target, requester and selected token role. It
accepts no caller-selected nonce, executable, path, account or argument
vector.

The fixed child starts from `/`, with an empty environment, private
stdin socketpair, and null stdout/stderr. Its peer endpoint is
exclusively owned by the controller and is CLOEXEC. The child inherits
the authority process group; it does not create a detached lifetime. The
supervisor's endpoint is nonblocking. Each poll performs at most four
socket calls and reads no more than the current bounded frame. A partial
frame or pending write has a five-second deadline; waiting for token
work has the overall 120-second operation deadline. A received
presentation/commit invitation expires after three seconds, leaving
margin against the child's five-second window. Delayed delivery can
still exhaust the child's own deadline and fail the operation. Each
canonical description must exactly match the root-owned request. The
child-generated round stays private to this controller. The caller
receives only the immutable public description.

Presentation and commit acknowledgements are separate state transitions.
The caller must validate the actual completed compositor presentation
receipt before invoking `presented`, and serialize physical cancellation
and peer loss against `commit`. These are distinct methods: repeating a
presentation acknowledgement cannot approve the later commit round. A
matching public Request is structural evidence, not proof that pixels
were presented. Receipt validation remains a duty of the authenticated
paired caller; this controller cannot observe the compositor output. The
root controller validates the retained request and deadline again before
queuing either acknowledgement. Each controller owns exactly one
operation nonce and its current immutable step description. The caller must own at most one controller per admitted session
and must not construct a replacement while the old child remains owned.
Publication is complete only after the final success frame and observed
successful child exit. A final frame followed by a failed exit is a
failed operation and requires relocking.

Cancellation closes the endpoint, kills the exact unreaped child, and
polls for its exit before spawning the fixed root-only `td-secret
lock-session --uid 1000` cleanup. That helper clears volatile release
state without opening the persistent store or accessing hardware.
Cleanup runs with empty environment, `/` cwd, null stdin and stdout,
and a stderr tail quoted when it fails. Its observed deadline is two
seconds; expiry kills the helper. Polling waits for reaping even after a kill, so a blocked kernel
task cannot be abandoned and later publish into a subsequent operation.
Normal cancellation and cleanup never block the caller in `wait`; the
caller continues heartbeats while polling. A successfully relocked
failed or cancelled operation returns the typed `Event::Failed` result.
Failed helper spawn, exit or deadline produces a stable terminal `Err`,
which must end the authority generation. Callers must not classify
policy by parsing diagnostic strings. Repeated polling returns the same
terminal outcome; no failure becomes permission to retry an uncertain
token operation.

Dropping an unfinished controller is emergency teardown: it kills and
waits for its retained direct child, and does not claim runtime-key
cleanup. The live caller must cancel and poll through completed
relocking before dropping it. The paired supervisor must kill/reap the
prior process group and successfully clear its session runtime before
admitting a replacement generation. SIGKILL after publication still
requires that generation cleanup. These caller duties remain mandatory
for activation; the controller alone does not establish them.

Tests run actual exec children through the same sanitizer and socket
controller. They cover both round acknowledgements, failed exit after
the success frame, stale request/receipt refusal, partial-frame
deadlines, prompt polling during a stalled child, cancellation and
subsequent cleanup. They also cover missing, failed and stalled cleanup
helpers and stable fatal results. The target recipe stages and compiles
the same tests. No test substitutes a protocol acknowledgement for
physical token presence.

The ignored root fixture
`unlock::tests::root_supervisor_relocks_after_the_production_worker_refuses`
requires the marked disposable VM and production `/bin/td-secret`. It
starts the actual controller against a missing persistent store and
proves the child refusal is followed by successful real cleanup, no
presentation or release event, and removal of a seeded portal-owned
runtime key.

## Paired secret session extension

After root startup, sender-pidfd greeting and the existing immutable
account/ledger admission, the paired authority owns exactly one Session
for the configured human UID 1000. Its TDLA003 protocol has the exact
requests below.
No new socket or public listener is created. Only the pinned compositor
process may send these records. None but `1c` contains a credential,
and none contains a token assertion, private worker round,
caller-selected executable or path. The login requests `1b` and `1c`
("Login-key operation supervision" below) share this Session, and `1c`
carries one PIN.

| Request | Response |
| --- | --- |
| `10` prepare this generation | `90` cleanup started |
| `11` poll session | `91` plus status and, for operation statuses, the full canonical description |
| `12 01` primary unlock, `12 02` recovery unlock | `92` plus the root-generated canonical description |
| `16 00` unrecoverable enrollment, `16 01` enrollment with a second token | `92` plus the root-generated CreatePrimary description |
| `13` plus canonical description | `93` presentation acknowledged |
| `14` plus canonical description | `94` commit queued |
| `15` plus the nonzero 32-byte operation nonce | `95 00` stopping, `95 01` already completed, or `95 02` already failed/relocked |

Session status is 0 unprepared, 1 preparing, 2 idle, 3 operation waiting,
4 presentation required, 5 commit required, 6 completed, or 7 failed
and successfully relocked; `0b` to `0e` are a login operation's. Idle does not assert locked state: a
completed unlock leaves its released key until generation cleanup.
Statuses 3 through 7 include exactly the retained public description.
Polling a terminal status retires that one operation; a lost response
ends the generation, never permits retry. Terminal heartbeats also poll
the child and enforce watchdogs but do not consume its result. The
compositor must continue ordinary heartbeats or requests within the
transport deadline, including throughout a token wait. During preparation
and an outstanding operation it must additionally poll secret status at
least every 250 ms; terminal heartbeats alone do not deliver invitations.
A heartbeat may start the supervisor's three-second acknowledgement
window while retaining its invitation for the next secret poll. Neither
polling nor heartbeat traffic renews that window. All helper deadlines
bound observed completion, not an unobservable earlier exit time; a peer
that delays observation beyond them fails the generation even if the
helper has already exited.

Prepare is single use. It runs only the fixed root `td-secret
lock-session --uid 1000` helper with an empty environment, root cwd,
null stdin and stdout, and a stderr tail that root's log quotes when the
cleanup fails. Polling requires successful observed
exit within two seconds before admitting any secret operation. Expiry kills and
retains the child until reaping; failed cleanup ends the generation.
This does not open a persistent store or access hardware. A new operation
requires completed preparation and no retained predecessor, including
an unpolled completion. Root generates its nonce and fixes its owner;
the peer selects only the unlock role or explicit enrollment recovery
policy. Unlock refuses a store that is not token protected; enrollment
refuses token replacement. Enrollment success leaves the store locked.

Acknowledgements must exactly match the immutable description and the
supervisor phase/deadline. Cancellation must match the active nonce and
is applied before any further child poll. Queueing commit is the root
execution decision: cancellation after the worker receives it cannot
undo an already completed release or enrollment publication. A presentation or commit
acknowledgement reports the queued transition,
not token success. Cancellation against a retained terminal result
reports that result explicitly and preserves it. A stopping response
requires subsequent polling for final cleanup; it is not proof that the
worker has already stopped. Only status 6 follows the
final worker response and successful observed exit. Repeated or stale
acknowledgements, unknown cancellation, malformed records and overlapping
operations end the paired generation, as terminal protocol errors do.

On any channel or dispatch failure after preparation was attempted,
the authority closes the private worker endpoint, kills and waits for
its retained direct child, then runs explicit runtime-key cleanup,
including after a completed unlock or the operation's own cleanup error.
It does not replay that internal error instead of attempting final
cleanup. Successful wait proves death even when the earlier kill failed;
an unreapable child refuses cleanup rather than permitting a late
publication. It accepts no more requests during teardown. Blocking wait
is confined to this already-failed peer path. Cleanup polls are bounded
but may retain a killed task indefinitely in kernel sleep; td-svc owns
the enclosing service containment and refuses a replacement while it is
populated. Root authority workers remain in that containment, unlike
terminals intentionally handed to the human session. SIGKILL cannot run
this cleanup, so the next compositor generation must complete Prepare
before device/input admission or any secret request. That activation
ordering is enforced before graphical input or client admission.

The compositor's private client binds one physical attention lifetime to one
operation and each required immutable presentation receipt. It serializes
cancellation against commit atomically before channel I/O, never renews its
overall deadline, and withholds graphical input admission until generation
preparation succeeds. Enrollment uses read-only inspection before beginning
and after failure; a lost completion reply cannot authorize a retry. An
already-enrolled store requires a separate fresh unlock. Typed credential
writes use the descriptor intake and their own fresh presented token
operation; an existing release cannot authorize a write.
The root verifies the authenticated peer and exact public description;
it cannot independently observe the peer's framebuffer. A matching
public byte string alone is not evidence of presentation or token touch.

Host exec tests cover preparation before admission, failed/missing/stalled
cleanup, one retained operation, bound presentation and commit records,
and nonconsuming heartbeat polls. The ignored root fixture
`session::tests::root_session_preparation_failure_and_generation_exit_relock`
requires the marked disposable VM and production `/bin/td-secret`. It
proves preparation removes a seeded runtime key, a missing persistent
store never reaches presentation, failed-operation cleanup completes,
and generation teardown removes a newly seeded key. This fixture calls
the actual session controller; the separate channel fixtures prove
sender authentication. It does not claim physical token presence or a
compositor presentation.


Enrollment progression is fixed by `Request::following_enrollment_step`
in the shared canonical codec. It retains nonce, owner, platform and
recovery policy, advancing CreatePrimary to ProvePrimary and, only when
SecondToken was selected, to CreateRecovery and ProveRecovery. A final
proof has no following presentation. The canonical wire format is
unchanged. All three consumers pin the updated source; literal sequence
tests distinguish the two policies.

After acknowledging one step's presentation, the root supervisor accepts
only the next exact private worker `10` invitation. Only after the selected final proof
may it accept a private worker `12` commit invitation for that same final description.
Initial invitations still match CreatePrimary exactly. A skipped,
repeated, changed or early-commit invitation cancels the child and requires
reaping and successful relocking before failure can be reported. The
current public description changes only after this strict validation;
stale earlier receipts cannot acknowledge a later step. Neither an
accepted step nor its presentation renews the 120-second operation
deadline. Each new invitation receives only the existing three-second
acknowledgement window.

The paired Session exposes each current description through the existing
poll records and requires it in acknowledgement requests. Responses
contain only their acknowledgement tag. Cancellation retains the same nonce
throughout every step. Enrollment and unlock share the single concurrent
operation slot, generation preparation, terminal-result retention and
teardown. The compositor fully presents each exact next step and invalidates
its earlier receipt, without arbitrary prompt replacement or resetting
physical attention after cancellation. Queued writes use the same operation
slot and acknowledgement progression.

Host child fixtures exercise both complete enrollment sequences through
the supervisor and paired Session, with literal expected steps and a
fixed operation deadline. They reject changed nonce, owner or recovery
policy, skipped/repeated steps, early commit and a stale previous receipt.
The root lifecycle fixture additionally runs both enrollment policies
against the production missing-store refusal and verifies runtime cleanup.
These checks establish protocol sequencing and ownership, not physical
presentation or token presence.


The fixed 120-second operation ceiling covers every enrollment step,
including four touches and any second-token connection time. It is a
conservative refusal boundary shared with the private worker and HID
transport, not a measured usability budget. The UI must instruct the user
to have both tokens ready before starting and show the remaining overall
time. Physical timing validation remains an activation check; this API
neither certifies that budget for hardware nor renews it after a step.

The authenticated paired root API trusts the dedicated compositor to
enforce physical selection and complete presentation before acknowledging.
A trusted compositor that violates those duties could invoke the root API. The
root cannot observe its framebuffer and trusts that admitted peer to
supply receipts honestly. The compositor consumer enforces these duties. Presentation acknowledgements carry descriptions in the request;
responses are the bare 93/94 tags, while poll results carry descriptions.

## Paired read-only store inspection

The admitted paired peer may send exact request `17` only after Prepare
has completed and while neither an operation nor an unconsumed inspection
is retained. Root fixes owner 1000 and starts `/bin/td-secret inspect-store
--uid 1000` with an empty environment, `/` cwd, null stdout, a stderr
tail, and a private stdin socketpair. The immediate response is `97` (started).
The peer continues polling at least every 250 ms. Poll `11` returns `91
08` while pending, `91 09 STATE` for a completed structural snapshot, or
`91 0a` for unavailable state. STATE is 0 file master, 1 TPM-only, 2 token
unrecoverable, or 3 token with recovery. Only a terminal poll consumes
the result; heartbeats advance the helper without retiring its state.
An unconsumed result excludes another inspection and every secret operation.

The nonblocking parent performs at most one read of three bytes per tick.
It requires exactly the helper's two-byte result, EOF, and a successful
exit observed within one two-second deadline. Partial, trailing or malformed
output, failed exit and deadline expiry become Unavailable only after the
child is reaped. Expiry or read failure closes the endpoint and kills the
owned child, retaining it through kernel sleep. Failure to kill or reap
ends the generation rather than losing ownership. Missing helper/spawn
failure also ends the generation. No uncertain result is retried by the
controller. A later explicit inspection can observe newer state.

Generation teardown drops the inspection, closes its endpoint, kills and
waits for its owned child before final runtime cleanup. This blocking wait
is confined to the already-failed peer path, with td-svc's containment and
replacement refusal still applying. The read-only helper cannot publish a
key or store; nevertheless a retained child is never abandoned to admit
another operation. It adds no listener, descriptor transfer to the peer,
raw syscall, authentication mechanism or compositor activation.

The result is structural metadata, not a claim that the last enrollment
succeeded, a token exists, or credentials are released. After an uncertain
enrollment outcome the UI must issue a new inspection, then offer fresh
unlock for a token store or a new explicit enrollment for an unenrolled
store. Unavailable state cannot select a fallback. An unlock/enrollment
independently revalidates the current store; no snapshot grants authority.

An inspection request before preparation, overlapping requests, or an
operation started before consuming the inspection result is a protocol
error that ends the authority generation. It is not a soft busy response.
The helper applies the same private root/stdin startup admission as the
token workers and writes directly to the socket, with no buffered stdout.

## Queued credential write

Prepare creates the sole configured session's named intake at
`/run/td-authd/1000/set`. The runtime and both parents must be root-owned
directories without unprivileged writers or special mode bits. Root owns
this paired generation's lifecycle; a replacement may remove its stale
socket, and teardown removes only the inode this generation created. The
socket belongs to human UID/GID 1000 with mode 0600. Incoming connections
require that owner in SO_PEERCRED and every fragment's SCM_CREDENTIALS;
the first live SCM_PIDFD is retained and each later sender must match its
credentials and pidfs device/inode identity. Root or service UIDs do not
acquire public submission authority. The named raw module is separate from
`sys.rs` and never weakens the paired channel's refusal of rights.

The versioned greeting, exact typed frame, single sealed descriptor and
bounded deadlines follow `td-secret/DESIGN.md`. There is no unsolicited
prompt and no public consent verb. Root sends the public `02` admission
receipt only after sender, target and descriptor validation; it is not
consent or completion. The request is unselectable until that receipt is
sent. Backpressure remains under the original admission deadline; a
successful send starts the queue lifetime. One accept and at most four
nonblocking I/O attempts run per terminal heartbeat. Extra connections are
closed while one pending client exists. Only the private peer's exact `18`
request selects a ready write. Busy, absent, expired or refused intake
returns `98 00`; a started write returns `92 DESCRIPTION`, like unlock.
Root resolves the installed application, captures its immutable bytes,
generates the nonce and spawns only `/bin/td-secret write-operation --uid
1000` with empty environment, `/` cwd, private stdin and null log fds.
The worker independently repeats installed-account and store admission.

The parent first sends the canonical description, then a separate bounded
credential frame before accepting any child presentation invitation. Its
private wire clears credential output before reuse or destruction. Public
prompt frames remain bounded by the existing 289-byte limit. The child
uses the unchanged fresh presentation and commit rounds, and the paired
peer uses the existing exact-description acknowledgements. Peer loss or
expiry is checked again before accepting a write commit. Completion is
reported to the public client only after the child exits successfully;
missing success is never authority to retry. Credential bytes do not pass
through the compositor or its channel.

A cancelled write kills and reaps its worker without invoking lock-session,
so an unrelated prior release survives. Failed-generation teardown still
reaps every worker before invoking lock-session. The named listener adds
no process launch choice, path argument, remembered consent, shell, token
fallback or automatic write retry. Root, the deployment identity table and
the paired compositor remain trusted. The intake bounds resource use, but
a malicious human process can occupy the single queue slot until expiry;
this does not authorize its request or force a prompt.

## Focused credential authority VM checks

`td-recipe-eval native-secret /absolute/path/to/td-vmm`, a step of
`td-builder check integration`, builds the target kernel, production
`td-secret` and `td-init`, and the separate `td-secret-vm-test` artifact.
That artifact contains the source-built authority test executable and a
Rust fixture init; it is not an input to the distribution image. td-vmm,
built from the checkout, is the execution oracle, on KVM. This command
runs outside the host-free recipe-check sandbox.

Five fresh, diskless guests exercise the existing root-only cases:
public `td-secret set` descriptor intake for both token roles, refusal of
nonhuman callers, preparation and generation-exit relocking, read-only
store inspection, cleanup after the production worker refuses, and the
login worker's supervision (`supervise-login`, "Login-key operation
supervision" below). Each
guest has private account files and tmpfs runtime state, no network, TPM,
token, or persistent disk, and a 180-second host deadline. The fixture
selects exactly one named ignored test, requires its successful exit and
one-test passing summary, then powers off. The host requires the fixture
marker and a clean guest exit without a kernel panic.

These checks prove the kernel-facing authority and client boundaries;
they do not claim token presence, a presented compositor prompt, TPM
unseal, or a credential-store write. The public intake fixture explicitly
stands in for the completion reply. td-vtpm oracle tests in
`td-secret/DESIGN.md` cover the separate cryptographic store operations.

The same command then runs eleven fresh, diskless, TPM-free guests of
td-secret's login-key worker over UHID virtual keys, every non-power-cut
worker case TOKEN-LOGIN.md's "Evidence" lists, with the same bound,
selection and passing summary (`td-secret/DESIGN.md`, "Login-key worker
guests"), and one more booted twelve times on a disposable disk, ten of
them killed by the host inside or just after a record write
(`td-secret/DESIGN.md`, "Login power-cut guests"). They play root
themselves. Another TPM-free login guest, `login-desktop`, runs this
authority's `terminal-serve` paired with the production compositor
over a record such a worker enrolled. It exercises the authority's `1a`
answers, its supervision of the worker through an unlock, and its
starting no worker when the chord on a damaged directory's lock surface
sends nothing (`td-secret/DESIGN.md`, "Login desktop guest").

The same command adds four TPM device cases and the eleven HID guests
`td-secret/DESIGN.md` describes to those checks, fifteen more guests.
They use td's own TPM, which td-vmm presents, and private raw fixture
disks, with cold reopen and changed PCR/different-TPM refusals
specified there. These additional
tests do not replace the authority's token-consent boundary.

## Consent for a locally built system

`deployment.rs` owns the stock update intake at
`/run/td-authd/1000/install`. On an installed system Prepare creates it
after the credential intake has checked the root-owned runtime parents; a
live boot binds "Whole-disk installation intake" instead. It has the same
protected-parent, mode-0600 human socket, per-fragment UID and live
sender-pidfd policy, but refuses every incoming SCM_RIGHTS descriptor. It
uses the unchanged named transport in `unsafe/td-authd.md`. No public
message grants consent.

The client `td-authd request-update SOURCE DEPLOYMENT-ID` requires a root
peer and the exact eight-byte `TDUPD01` newline greeting. Its u16 big-endian
body length covers exactly 64 lowercase hexadecimal ID bytes followed by a
UTF-8 absolute path of at most 4096 bytes. NUL and parent traversal refuse.
Root pins the final directory without following a symlink, requires its
owner to be UID 1000, and checks a bounded requester-owned regular manifest
through that descriptor against the ID. The queue has the
hostname intake's durable backoff ("Elevation operations", Backoff):
before the source is read a running backoff refuses; after the checks
the principal table must grant the requester, the owner,
`deploy-publish`, as the hostname intake's must grant `set-hostname`;
then root writes the queue's count before sending admission byte 02.
A refused whole frame is answered as the hostname intake's is: 03 while
the backoff refuses, 04 for any other reason (a source or manifest that
does not check, a table that does not grant the requester or cannot be
read, or a backoff root cannot read or write); a malformed
frame is closed without one. The client prints which, or that the update
is ready and how to review it.
Intermediate path lookup and regular-file reads are synchronous filesystem
operations; the byte/deadline bounds do not promise latency on a stalled
filesystem. This queue cannot execute the source or open an arbitrary root
command. One client, one accept and four nonblocking attempts per heartbeat
bound socket work. Admission expires in five seconds; a sent admission
receipt starts a sixty-second selection window. Extra traffic, foreign
senders, descriptors, disconnect or expiry retire the pending request.

Only private request 19 selects a queued installation, the operation
`deploy-publish` (`applications/privilege-separation.md#elevation`). A
busy operation slot answers 99 00 first. Root then reads the principal
table again, as admission did, and answers 99 02 unless its
`deploy-publish` row grants the session owner, the only requester the
intake admits ("Elevation operations"), leaving the request queued; then
no ready request answers 99 00. On an enrolled or unavailable machine, a
queued deployment that cannot read the login record answers 99 01 and is
retired with completion byte 00 ("Login keys and session lock",
amendment 8). A selection holds the directory File, draws a fresh
32-byte nonce from `/dev/urandom` and answers 92 DESCRIPTION. The
description is consent tag 5: owner, nonce, requester UID and full
deployment ID. It shares one operation slot with secret operations and
read-only inspection. The root installation controller accepts exact
presentation (13) and then one exact commit (14), within 120 seconds of
selection, each carrying the description. The compositor sends commit
only after Enter approves the fully presented prompt
(td-compositor/DESIGN.md, "Elevation consent"). Root rechecks the
submitting process immediately beforehand. Keyboard confirmation
authorizes this installation only; it cannot release secrets or
authorize protector changes.

At commit root consumes the confirmation, then clears the queue's
backoff; a backoff it cannot clear fails the installation before
anything starts. It then spawns only `/bin/td-update apply-operation
ID`, with an empty environment, cwd `/`, the held directory File on
stdin, null stdout and authority stderr; a backoff it cannot clear is
said there. The helper's independent admission and transaction are
specified in td-install/DESIGN.md. No key, command, device or mountpoint is
selected by a requester. The confirmation is consumed even if spawn fails.
Closing the screen or losing the public client after commit cannot revoke
an installation that may already have published. The controller retains its
single operation slot until the helper exits; it does not impose the consent
deadline on filesystem publication. The public client waits at most an hour
for its completion read. Only a successful helper exit permits public byte 01
and private completion; failure returns byte 00. Missing completion is an
uncertain result and never causes automatic retry. Restart is explicit.

Before commit, Escape, a press that ends the prompt, requester loss or
expiry cancels
without launching, and the request has counted.
On failed-generation teardown, the controller kills and reaps its direct
helper before secret-session cleanup. This alone cannot prove that the
helper's boot-transaction descendant is gone. td-svc's existing authority
cgroup owns every descendant and forbids a replacement generation until the
entire previous cgroup is empty; helpers never detach from that containment.
The boot transaction owns recovery of interrupted publication. No privileged
shell, setuid entry, remembered consent or new credential switch is added.

Host tests drive the queue's backoff (a request admitted only once
counted, 03 within the backoff with nothing written, 04 for a manifest
that does not check or a table that does not grant the requester,
uncounted, or for a backoff root cannot read or write, until a write
succeeds), each description's fresh nonce, request 19's 99 02
for a table without the owner's `deploy-publish` row or none at all,
before the queue is touched, and only a commit clearing the count,
before the helper starts or instead of it. Confinement pins hold the
queue's backoff row and table, the grant and then the write ending
admission, the reply byte, the clear before the spawn, and the table
before the queue in request 19. `native-update` (td-update/DESIGN.md)
reads a booted system's prompt, shows a cancelled request refusing the
next inside its window, and approves with Enter.

## Whole-disk installation intake

The server profile launches `td-authd server-setup` after rootcheck.
Only a live boot opens the console. The broker creates a private Unix
socket pair for a single fixed `td-install serve-server` and a single
`td-login exec-service-as tdi1000 -- /bin/td-setup --server-console`.
The wizard inherits its service socket and an open console. It confirms
the service's review locally. The broker uses the same distinct consent
channel, message order and child supervision as the desktop intake.
There is no listening setup endpoint on the server.

On a live boot td-authd installs disks and never updates itself. Prepare
reads `/proc/cmdline` (a longer one than 4096 bytes fails Prepare): exactly
one `td.live=` token, `td.live=1`, marks a live boot; none marks an
installed system; any other spelling or a repeated token is ambiguous and
fails Prepare. A live boot binds `disk_install.rs`'s setup intake at
`/run/td-authd/1000/setup` in place of the update intake; an installed
system binds only the update intake. Both use one binder: protected
root-owned parents, a stale socket of root or of the socket's owner
replaced, mode 0600, owned by that owner, nonblocking, and on failure or
teardown the inode this generation created removed and no other. The update
socket's owner is the session owner, UID 1000; the setup socket's is the
live wizard's service identity, `tdi1000` (UID/GID 990).

The setup intake accepts one connection per heartbeat. While no service runs
or awaits reaping and no installation has completed this generation, a peer
of UID 990, the wizard's (the fixed peer-UID query), gets a service; any
other connection is closed unanswered. A peer of the session owner cannot
connect at all, the socket being mode 0600 and the wizard's. The service is
`/bin/td-install serve /bin/td-boot
/run/td-media / /bin/td-firstboot`, with an
empty environment, cwd `/`, the accepted socket as stdin, one end of a new
socketpair as stdout and authority stderr: td-install/INSTALLER.md
"Installation service core" says what it admits, including the supervisor's
orderly reboot or power-off while its installation is complete. td-authd
keeps the other end, nonblocking, and speaks td-install/INSTALLER.md
"Installation consent channel" on it, compiling the service's own codec,
with at most four reads and four writes per heartbeat. It sends its
greeting, requires the service's, and holds at most one open review from its
review report to the service's ended or finished report, admitting started
only after it sent consent, finished only after started, and ended only
before started. Reports read before the channel ends count. A report out of
that order or a malformed frame breaks the channel, as does a failed write
(owed bytes mean the service has not started), and td-authd kills the
service. The service closing the channel, or having exited, once everything
it sent before exiting is read, retires it unsignalled, so a started
installation is not interrupted. Either way its open review ends then (a
started one fails, its outcome unknown), and nonblocking polls reap the
retired child; a hung one keeps the intake busy until teardown. A
finished-complete report marks the generation complete and its intake starts
no further service. A later generation's intake starts afresh: each
installation still needs its own review and wizard confirmation.

The trusted live wizard owns the final human confirmation, for both erase
and preserve modes. Its exact Execute request causes the fixed root service
to send Review over its private channel; td-authd acknowledges that nonce
immediately. This acknowledgement admits execution and supervises lifecycle;
it is not a second human consent or evidence of secure physical input. Root
retains source authentication, plan equality, disk exclusion and its exclusive
disk claim. The trust boundary includes the live wizard and its ordinary input.
Installed-session clients cannot use this intake. On a live boot private
request 19 always answers 99 00; no disk installation occupies the attention
operation slot. A later generation requires a new review and confirmation.

On failed-generation teardown td-authd kills the service and any retired one
and waits for each, before secret-session cleanup, and removes its socket;
unlike an update helper's, a wait error goes unreported. A service stopped
while writing leaves the disk incomplete; td-install's failure semantics and
td-svc's authority cgroup containment apply as for an update. td-install
opens the channel only for a validated execution from the live wizard.

The host-only launch VM fixture also accepts `--run-taskmgr-vm`, followed
by the ordinary td-vmm/kernel/authd/firstboot/login/td-init inputs, compositor,
task manager, optional deployment EROFS, and a new absolute log path.
With EROFS it mounts the deployment read-only and resolves every program
under test through its shipped /bin link and /td/store output. It drives
request 07 through the real root private channel, verifies all four human
UID/GID columns, zero capabilities, outer PID view, human session cgroup
and null standard descriptors. Real compositor keyboard input and
correlated captures check live repaint, default Cancel, and confirmed
suspend/resume of a child owned by the driver. Host fixture source is not
staged into the target authority recipe.

## Elevation operations

Implemented and live: `deploy-rollback`, from the principal table and
request `1d` through its commit and td-boot's checked pair;
`set-hostname`, from its intake and backoff through request `1e`'s
commit and the canonical write; and `deploy-publish`, tag 5, the
table's row for request 19 and the update queue's backoff ("Consent for
a locally built system"). The login tags' disclosure steps await the same
approval. `applications/privilege-separation.md#the-v1-operations`
says what `deploy-rollback`, `set-hostname` and `deploy-publish` are
and why; `td-compositor/DESIGN.md`, "Elevation consent", says which
presses confirm. At `10` and above the private channel routes requests
`10` to `21`, `25`, `26`, `28` to `2b`, `2d` and `2e` to the secret
session, and `22` to `24`, `27`, `2c`, `30`, `31` and `33` to `38` to their own handlers,
and refuses the rest; `20` is the storage operations' ("Login keys and
session lock", amendment 10).

**Consent tags.** Tags 11 (`deploy-rollback`) and 12 (`set-hostname`)
follow the login tags. No consent description carries an approval key:
the prompt approves with Enter (`td-compositor/DESIGN.md`, "Elevation
consent").

- Tag 11 carries, right after its tag byte, the current and the previous
  deployment ID, each 64 lowercase hexadecimal bytes as tag 5 carries
  one, and the two differ: 173 bytes in all.
- Tag 12 carries a big-endian u32 requester, which must equal the owner,
  then the old and the new name, each a one-byte length and 1 to 63
  bytes that `Hostname::parse` (`td-firstboot/src/hostname.rs`) admits,
  and the two differ: at most 177 bytes.

Both stay under the 256-byte bound. Each renders its operation, both IDs
or the requester and both names, and that a restart completes it, then
ends its description with the approval rows, `ENTER: APPROVE` and `ESC:
CANCEL`, in place of the generic Escape row. Tag 5 carries its
requester and ID after its tag byte, 113 bytes in all, and its rows end
with the same approval rows. Tag 6, the live disk installation, keeps
its own `ENTER:` row.

`consent::Request::awaits_approval` names the requests and steps whose
prompt takes that approval, the one predicate root, the compositor, the
workers and td-install ask: tags 5, 11, 12, 16, 18, 39, 40, 42, 43, 46, 47
and 48, tag 17's review, tag 21's identify step, tag 41's step zero and a
login description that carries a disclosure. Those are the first step
of a first enrollment (8), its first `connect`, of either count, and the
first step of a removal (10), its `identify`, when the removal leaves at
most one key. Each such step is presented before any token I/O, and its
disclosure is the whole operation's, so one approval confirms the
operation and no later step awaits one; consent's
`Login::discloses` marks root's own first step exactly when that
step discloses, and the worker receives that description and must repeat
it exactly. The step's rows end with the disclosure,
`TOKEN-LOGIN.md`'s ("Enrollment, addition and removal") in rows that fit
the narrowest prompt, then the approval rows in place of the generic
Escape row. The compositor sends that step's presentation receipt,
which carries the exact description, only once Enter approves it.

**Requests.** `1d` asks for a rollback and `1e` selects the queued
hostname request; neither takes an operand. Each answers `92` and the
root-generated description, holding the one operation slot that secret
operations, inspection and request 19 share, or `9d` (for `1d`) or `9e`
(for `1e`) and one refusal byte: `00` when there is nothing to approve
or the slot is busy, `01` when the principal table refuses or cannot be
read, and for `1d` `02` when the selectors cannot be read or name one
deployment. Root reads `/etc/td-elevation.tsv` here, before any
description exists, and for `1d` the table before the selectors, so a
refused owner reads no volume; request 19 on an installed system
consults its `deploy-publish` row the same way and answers a miss with
`99 02`, beside `99 00` (nothing ready or busy) and `99 01` (cannot read
the login record). Presentation (`13`), then one commit (`14`), each with the
exact description, follow within 120 seconds of selection and are
answered `93` and `94`, as for request 19. The compositor sends commit
only after Enter approves the fully presented prompt. Root
cannot observe those presses: it trusts the paired compositor for them,
as it trusts that compositor's Enter for a live boot's disk review. Root
rechecks the
submitting process immediately before acting and consumes the nonce
first, so a consumed nonce is never reused, even when the operation then
fails. Escape, expiry or, for a hostname, requester loss before commit
cancels without acting.

`1f` takes no operand and holds no slot. Its five-byte answer combines
the settings prefix `9f QUEUE COUNT` and the row suffix `af FLAGS`.
The compositor validates both before publishing either. Each request
advances launch housekeeping and runs one session tick before reading
the menu state. This is the idle heartbeat. Explicit `03` remains
available during suspend preparation. The paired image ships both
ends together under TDLA003. The standalone `2f` is refused.

The hostname intake's queue byte is `00` when nothing
waits and `01` when an admitted request does, each followed by the count
of consecutive requests that ended unapproved, 255 when it is larger,
which leaves out the one admitted and not yet ended; or `02 00` while
root cannot read the backoff or its last write failed, so the intake
refuses. Root reads an unreadable backoff again at each `1f`. A session
without the intake, a live boot's, answers `00 00`. This is how root
tells the compositor that a request waits: the compositor asks `1f` on
each turn of its authority worker and the attention menu's `H` row shows
the answer it holds when the menu opens. The answer grants nothing; `1e`
selects the request and checks the table again.

`2e 00` is the attention menu's `U`: trusted main's update with no
reboot and no prompt, principle 7's fourth exception (`AGENTS.md`;
`td-update/ADMIN.md`, "The attention menu's U"). It takes no slot and no
description. Like every slot request it is refused while a failed
revocation restarts the machine or a suspend is pending. Root answers
`ae 01` while the generation is unprepared, is being cleaned up, or has
an operation, inspection or earlier `U` submission running; `ae 02` on a
live boot, which has no installed system to update, or unless the table
grants the owner `admin-update`, read here before anything starts; `ae
03` if the helper cannot start; and otherwise `ae 00`, having started
`/bin/td-admin submit update-from-source --no-reboot` through Inspection
under the fifteen-second bound tag 46's commit uses ("Local admin
updates"). `2e 01` answers `ae 00` while it runs, then once `ae 04` when
it succeeded or `ae 03` when it failed or timed out, which does not
prove the service started nothing, and `ae 03` when none was started;
each `2e 01` runs the session's tick first, as `1f` does. The tick also
polls a running submission, so its deadline holds while nobody asks; a
finished one nobody asked after is dropped at the next `2e 00`, and
generation teardown reaps one still running. Root cannot observe the
`U` press: it trusts the paired compositor for it, as for Enter.

The `af` suffix carries a flag byte for the attention menu's
conditional rows. Bit 0 is set while an
acknowledged installation waits for `I`, its requester alive; bit 1
while an acknowledged, complete credential write waits for `W`; bit 2
while the selectors name two deployments, read as rollback's admission
reads them. No bit consults the principal table, the login state or a
setup in progress, so a row can show for a request its key will see
refused. Reading the flags leaves the intakes unchanged and grants
nothing. Each selection checks again.

**Principal table.** `elevation.rs` reads it at each `1d`, `1e` and
`2e 00`, at each request 19 on an installed system, and at each hostname
and update admission. `/etc` is opened as a directory without following a link and
must be root's and writable by neither group nor other; the table is
opened through that descriptor's `/proc/self/fd` path with `O_NOFOLLOW |
O_NONBLOCK` and admitted only as a regular root-owned file of mode
exactly 0444, with one link and at most 4096 bytes, before a byte is
read. Its text is the line `td-elevation-v1`, then at most 64 rows in
strictly increasing UID order, each a canonical decimal UID from 1000 to
65533 and one or more operations, each after a tab, from
`deploy-rollback`, `set-hostname`, `deploy-publish`, `manage-time`,
`enroll-admin-key`, `manage-volumes`, `replace-publisher`,
`admin-update`, `signal-processes` and `replace-media` in that order
without a repeat; every line ends in a newline, and nothing else is
admitted. The system recipe ships the v1 row, `1000`, then all ten
operations (`build_elevation_table`), as regular immutable `/etc`
content its shape check holds at 0444. Any departure refuses as the
table's `01`; the table grants and never denies.

**`deploy-rollback`.** At `1d`, after the table, `rollback.rs` opens
`/run/td-volume/td` and reads `boot/current` and `boot/previous` through
that held descriptor with `login_tier.rs`'s selector reader, each exactly
`../deployments/` and 64 lowercase hexadecimal digits; a missing,
malformed or equal pair is `02`. It then draws the 32-byte nonce
from `/dev/urandom` (a failed draw ends the generation)
and describes the pair under tag 11. Its commit first consumes the
confirmation, then reads both selectors again through the same
descriptor: a pair moved since selection fails the request without
starting anything.

**`deploy-rollback` after commit.** Root spawns only `/bin/td-boot
on-volume rollback /run/td-update CURRENT PREVIOUS`, the two IDs the
person approved. Under its transaction lock and before any mutation, a
selector temporary's reaping included, td-boot requires `current` to
name CURRENT and `previous` to name PREVIOUS, and refuses otherwise
(td-install/DESIGN.md, "Full-system volume consumers"). Both are needed:
when `current` is still pending, an update replaces `current` and keeps
`previous` (td-boot's `install_deployment` and `activate_install`), so
after approving `current` B over `previous` A, publishing C leaves
`previous` A, and a check of `previous` alone would let the rollback
silently undo C. Root's own second read narrows the window; td-boot's
check under the lock closes it. The rollback makes `previous` current
and leaves `previous` naming it. The spawn reuses request 19's rules:
an empty environment, cwd `/`, null stdin and stdout and authority
stderr; the confirmation consumed even if spawn fails; the slot held
until the helper exits, with no automatic retry; and on
failed-generation teardown the direct helper killed and reaped before
secret-session cleanup, inside td-svc's authority cgroup. Only a
successful exit permits the success screen, which asks for a restart;
td-authd never reboots.

Host tests drive the table's grammar and file checks, the table's
refusal before the selectors, both before a description, each `9d`
answer, exact presentation before one commit, a pair
moved after selection starting no helper, the helper's argv and its
reaping; confinement pins hold the fixed argv, the empty environment,
the second read and the selector reader's one use. `native-deploy-rollback`
(an integration-tier oracle) boots the system image on a volume whose
`current` and `previous` differ, reads the prompt off the screen, shows
that a key other than Enter pressed first commits nothing and leaves
both selectors, and that the control socket refuses key requests
outright (input automation is off in production; the compositor's
source pins hold that no injected press reaches the prompt when it is
on), approves with Enter, and boots `previous` next.

**`set-hostname` intake.** On an installed system Prepare binds
`/run/td-authd/1000/hostname` beside the update intake, with the same
binder, owner UID 1000, mode 0600, per-fragment UID and live
sender-pidfd policy, and every SCM_RIGHTS descriptor refused; a live
boot binds none. The client `td-authd request-hostname NAME` requires a
root peer and the exact eight-byte `TDHST01` newline greeting, then
sends one length byte and 1 to 63 name bytes. Root parses the name with
`Hostname::parse`, refuses the current name and a requester the
principal table does not grant, writes the backoff's increment and only
then sends admission byte 02. As for the update intake, one client, one
accept and four nonblocking attempts per heartbeat bound socket work;
admission expires in five seconds, and a sent receipt starts a
sixty-second selection window. Admission also refuses while the backoff
refuses, cannot be read or cannot be written, and while
`/var/lib/td/hostname` is missing or unreadable. A refused whole frame
is answered with one byte before the connection closes: 03 while the
backoff refuses, 04 for any other reason; a malformed frame is closed
without one. The client prints which, or that the change waits and how
to review it, then waits for one completion byte: 01 when the name is
saved, 00 otherwise. `set_hostname.rs` holds the intake;
its socket work is `deployment.rs`'s `bind_intake` and the shared
`secret_sys.rs` transport, which refuses every descriptor.

At `1e`, after the table grants the owner, root takes the waiting
request and answers `9e 01` unless the table grants its requester, the
sender's UID. It then reads the old name from `/var/lib/td/hostname`
with `td-firstboot hostname`'s bounds, draws the nonce, and
describes tag 12; a failure of any of these ends the request as
`9e 00`, and the client reads 00. The request counted at admission, so
one that fails here has counted though no prompt was shown.

**Backoff.** The hostname intake and the update queue each queue one
request at a time and keep a backoff of their own.
Every admitted request counts until an approval: the intake refuses new
requests until 30 seconds after the latest an admitted request can end,
doubling with each consecutive unapproved request to at most 960
seconds; an approval resets it. Each intake's count and wall-clock
refusal deadline live in one root-owned mode-0600 file,
`/var/lib/td/authd/backoff`, in a root-owned mode-0700 directory on
`@var`, so neither a new authority generation nor a reboot clears them.
Root writes the increment, synced, at admission, before the admission
byte, with a deadline 180 seconds on, the request's selection and
consent windows, plus the delay, and clears it only on approval. The
bound is approximate: sending the admission byte, within the five-second
admission, can start the selection window up to five seconds after the
write. So however a request ends, declined, expired, ended by a key,
requester loss, a failure before its prompt, or a teardown or crash of
the authority before or after selection, it has counted; a crash between
the write and the admission byte counts a request the client never heard
admitted. Any process of UID 1000 can spend an intake's shared count:
each request it gets admitted delays the person's own renames or updates
by up to 180 plus 960 seconds, and one that asks again as each deadline
passes can keep them waiting indefinitely; that is the accepted trade
`applications/privilege-separation.md#elevation`'s prompt-spam row
names. The file is the line `td-authd-backoff-v1`, then a row for each
intake whose count is not zero, `hostname` before `update`: its name,
the count and the deadline in seconds since the epoch, each after a tab
in canonical decimal; every line ends in a newline. Each intake writes
its own row and keeps the other's as read, so a file root cannot read is
never replaced. It is written through `td-firstboot/src/saved.rs`'s
synced temporary and rename, and admitted only as one link of root's,
mode 0600, at most 256 bytes, opened without following a link or waiting
on a FIFO; a missing directory is created by std, mode 0700, beneath a
parent of root's that no other may write. A missing directory or file
reads as zero; a malformed file, or one root cannot read, refuses both
intakes with a named diagnostic on root's standard error, and the
hostname intake's `1f` answers `02`. A failed write does the same and
stays until a later write succeeds, whatever is read in between:
admission retries the write, so the first one that succeeds admits
again. The standing failure is the generation's: a new authority
generation starts without it, and its first admission refuses again by
failing the same write. The deadline is wall-clock. One set forward
shortens the refusal; one set back cannot lengthen it past 180 plus 960
seconds from when admission reads it, since admission cuts a later
deadline to that bound and writes the cut one back.

Recovery from an unusable backoff is outside td's operations, since
nothing td offers the person writes `/var/lib/td/authd`: a file root
cannot read blocks every update and every rename until it is repaired
or removed, which a missing file then reads as zero, from physical
access as `td-login/TOKEN-LOGIN.md`'s "Recovery" describes it.
`deploy-rollback` does not help, since it selects a deployment and
leaves `@var`, the file included, as it is. A full or read-only `@var`
fails the write, and so blocks updates and renames, until space is freed
or the volume is writable again; the next admission then writes.

**Process signals.** The installed settings intake also accepts a binary
frame beginning with ff, a big-endian two-byte size and up to 9000 ASCII
bytes. The words are the named signal, selected or subtree scope, selected
host PID, and up to 256 PID.inode pairs in delivery order. Every fragment
uses the same kernel-authenticated, live sender. Root pins each directory,
checks the workload ledger, account credentials, PID namespace and session
delegation, and verifies parent links between pinned members. Ordinary
selected-process delivery excludes every namespace init. For a subtree
SIGSTOP and SIGCONT take parents first and other signals take children first.

The `signal-processes` principal grant allows the owner to present the
immutable set as consent operation 47 through secure attention's H item.
Its nonce binds that set, requesting process, signal and scope for one
approval. A workspace process must be in the workload session leaf.
A sandbox process may be in that leaf or the direct `builders` sibling.
A packaged app must be in its named instance leaf below the app delegation.
Every member must be in the same leaf. After confirmation root passes
each retained process directory as standard input to a fixed td-taskmgr
helper through td-login as the workload account. Only one helper runs at
a time under a 90-second overall deadline. Each member's result byte is S
for sent, X for exited, P for denied, E for error or ? for unknown. The requester reads
the ordered results from its original connection. The final settings
completion byte closes the request. Lost results have unknown outcome.

**`set-hostname` after commit.** Root consumes the confirmation, then
clears the backoff, then re-reads `/var/lib/td/hostname` with
`td-firstboot hostname`'s bounds, refuses unless it holds the old name,
and writes the new name with the provisioner's synced temporary-file and
rename protocol, root-owned, mode 0644 and newline-terminated, from
`td-firstboot/src/saved.rs`, which td-authd compiles by `#[path]` rather
than copying and which runs no `td-firstboot` command. The public client
then reads byte 01, and 00 on failure, as for an update. Root changes
neither the kernel name nor `/etc/hosts`;
`applications/privilege-separation.md#elevation` says what reads which
name until the next boot.

Host tests drive the intake's UID, greeting, name and sender rules, one
request at a time, the refusal bytes, the backoff's grammar, file
checks, doubling, persistence and clearing, the count written at
admission and kept across a teardown before selection, a failed write
refusing until one succeeds, a deadline cut to its bound, a malformed
backoff refusing the intake and answering `1f`'s `02`, the table before
any description and the
requester before the old name is read, a cancelled or uncommitted
request writing nothing, one commit writing once, and a saved name
changed since selection left alone; confinement pins hold the socket,
greeting, write path and order, and that the intake spawns nothing and
names no kernel hostname interface. `native-deploy-rollback` then, as UID
1000, sees a malformed name refused, requests a name and sees a second
request turned away while it waits, reads tag 12's old and new names
off the screen, presses a key other than Enter first and sees the
request end unwritten with the menu's count at 1 and a new request refused with
`03`, reboots and sees the count survive. By the guest's clock it
requires `03` for every request made before the 210 seconds from the
first admission end, less a margin, and admission only after; when the
reboot itself outlasts that window it fails as a slow boot, naming both
times, rather than as a refusal missing. It approves the admitted
request with Enter, sees
`/etc/hostname` read the new name while
the kernel keeps the old one and the count cleared, and reboots to
`TD-HOSTNAME-READY` with the new name.

## Login keys and session lock

[`td-login/TOKEN-LOGIN.md`](../td-login/TOKEN-LOGIN.md) owns the
login-key tier. "Session lock" there is the compositor's display and
input lock; it is unrelated to this document's secret-session statuses
(idle, a released key, relocking), and unlocking the session neither
releases nor clears an application-store key.

The paired compositor sends `1b` for a first enrollment, an addition and a
removal from its `K` screen, and an unlock's `1b` only from its lock
surface while the state is enrolled (`td-compositor/DESIGN.md`, "The lock
surface"). Its PIN field sends `1c` only after this supervisor's `91 0c`
for a presented PIN step (`td-compositor/DESIGN.md`, "The PIN field"). It
asks for the login state at connect, and uses the answer for `D`'s key
list, to lock at every generation's start where the state is enrolled or
unavailable, for the lock surface's names, and to decide whether `Super+l`
and the attention menu's `L` lock or, unenrolled, do nothing (`L` shows
`NO LOGIN KEYS ENROLLED`). Every generation's first `1a` and every login
operation's end check the cutover record (`revocation.rs`). On a stock
boot firstboot's record names the unenrolled state, so the check changes
nothing until the owner enrolls a key or removes the last one, which cuts
over.

td-authd's part amends the contracts above as follows.

1. **Login state.** Once Prepare has completed, and before the
   compositor admits any client or input, the compositor sends request
   `1a` and the authority answers with the human's login state:
   unenrolled, enrolled, or unavailable with its typed cause, as
   TOKEN-LOGIN.md defines them ("Login-key operation supervision" below
   gives the bytes). The answer also carries the revocation status of
   amendment 7: `00` settled, `01` pending, `02` failed and restarting
   and `03` held. Only td-authd
   decides that a session unlocks: on a login unlock's observed success.

   An enrolled answer also carries the record's slot count and each
   slot's four-byte fingerprint in canonical slot order, as
   `inspect-login` reports them: the key list whose positions the
   key-management screen's removal digits name, and the shape of the
   worker's baseline (`18 01`, `td-secret/DESIGN.md`). Every answer, in
   every state, carries the primary username that `terminal-serve`
   resolved and validated at start, and the hostname, both of which the
   lock surface shows. Root re-reads `/proc/sys/kernel/hostname` for every
   answer, cached or not, through a 65-byte bound, drops one trailing
   newline and sends the name only when it passes td-firstboot's
   `Hostname::parse` rules; an unreadable, longer or invalid one is sent
   empty. `login_status.rs` implements all of this ("Login-key operations" in
   `td-compositor/DESIGN.md` shows the key list).

   On a live boot (Prepare's `td.live=1`, "Whole-disk installation
   intake") root answers every `1a` unenrolled without the predicate or
   the helper below, so the live medium never locks; firstboot's
   directory step still runs there.

   Root first applies the same predicate firstboot and td-login use:
   `/var/lib/td/login` opens as a valid root:root mode-0700 directory and
   the record name is absent. That alone, with no helper, is
   unenrolled, unless the protected marker is there too or the boot's
   `/run/td-admit` exists, which is unavailable with cause `0d`
   (amendment 9); an invalid directory is unavailable (damaged
   directory). Only when the
   record name exists does root run a fixed read-only `td-secret
   inspect-login --uid 1000` child to tell enrolled from a damaged record.
   It shares store inspection's fixed helper launch (empty environment,
   `/` cwd, null stdout, a stderr tail, private stdin socketpair), its exact
   bounded result (here at most 36 bytes, the parent reading at most
   one past them) and its two-second observed deadline, but not its
   protocol (`td-secret/DESIGN.md`, "Read-only enrollment-state
   inspection", gives its result): it is not request `17`, it runs
   synchronously inside the `1a` that needs it, it never occupies the
   operation slot, and a missing helper, failed spawn, malformed result,
   failed exit, failure to reap or expired deadline answers unavailable
   (state could not be read) rather than ending the generation. Root
   drops the result's version byte, which `9a` does not carry. A name
   that exists is therefore always the enforced state, whatever the
   helper does, and a helper failure on an unenrolled machine cannot
   arise. The username is the one `terminal-serve` resolved, and a
   session whose name fails `primary_account`'s rule refuses to start,
   before it admits the compositor, so every answer's name is one the
   compositor admits.

   Root caches the last state, with an enrolled state's key list, and
   serializes `1a`, so requests never overlap; the cache holds nothing
   else. A generation's first `1a` fills it, and a later one returns it,
   refreshing it first only after a login operation (once its terminal
   status has been polled) or while it reads could-not-be-read. While it
   reads could-not-be-read, root pauses the helper after its last run
   ended: two seconds, doubled for each consecutive run its deadline
   ended beyond the first (2, 4, 8, then 16 s at most), and back to two
   once a run ends by the helper's own exit or the state reads anything
   else. A `1a` inside the pause answers the cached could-not-be-read at
   once. The run itself never waits past its deadline: root kills a
   helper at the deadline and answers at once, keeps the killed child,
   reaps it with nonblocking polls at every later tick and every `1a`
   that reads the record, and runs no other helper until it is reaped,
   so a child the kill has not yet stopped costs nothing more. One `1a` therefore delays the requests
   behind it on the serialized channel by at most one helper deadline,
   two seconds, and a persistently stuck helper by that at most once in
   sixteen seconds. Ending the generation never waits for this child:
   td-authd exits after teardown, and the read-only child, if still
   unreaped, is reparented and reaped outside it. Store inspection
   shares this launch and its nonblocking polls but not this end: its
   result stays pending until its child is reaped, and teardown still
   kills and waits for it before cleanup, as "Paired read-only store
   inspection" states. The predicate is not
   paused, so a name that disappears resolves at the next `1a`. Request
   19's fresh read (amendment 8) also updates the cache. The compositor sends `1a` again
   after every completed, failed or uncertain login operation, and every
   250 ms while a revocation is pending or the state could not be read,
   so a first enrollment, the removal of the last key or a transient
   helper failure resolves without a reboot.
2. **Worker.** One fixed root `td-secret login-operation --uid 1000`
   child per login operation, with the unlock worker's launch, framing,
   presentation and commit rounds, cancellation, reaping and generation
   teardown. It shares the single operation slot. Its baseline (`18`),
   PIN (`16`) and typed failure (`15`) frames, and the commit round an
   unlock also runs, are `td-secret/DESIGN.md`'s, "Login-key worker"; the
   worker's unlock, first enrollment, addition and removal are
   implemented in `login_operation.rs`. The slot is what
   serializes the worker's writes to the login store: each of the
   worker's token sessions holds `/run/td-fido/operation.lock` only for
   that session. Across td-authd processes the worker depends on td-svc:
   it stays in the `wayland` unit's leaf, and td-svc kills that leaf
   when td-authd exits and starts no new generation until it is empty.
   Root's acknowledgement of a write's commit round (`13`) is where the
   write may begin: from then on any outcome but `14` with a successful
   exit, whether a typed failure, a lost channel, a failed exit or root's
   own deadline, is UNCERTAIN, not failed, and root re-reads the login
   state before showing a result. An unlock writes nothing, so its
   non-success after `13` is a failure. The re-read is amendment 1's: root
   reports the uncertain end (`91 0e`), and the compositor's `1a` after
   every login operation refreshes root's cached state.
3. **Consent operations.** Implemented: `consent.rs` has tags
   7 to 10, login unlock, first enrollment, key addition and key removal.
   Each carries its step, the key count before and after and the
   fingerprints involved, and every PIN step of every one of them carries
   the key's reported PIN retries. "Immutable consent description
   prerequisite" above gives the bytes, which literal tests pin.
4. **Step admission with device data.** `following_enrollment_step`
   derives the whole successor and requires the worker's invitation to equal
   it. A login step instead names data only the token supplies. Root still
   derives nonce, owner, operation, counts, removal slots and the next
   step. The baseline is the slot fingerprints of the worker's `18` frame,
   which it sends before any presentation. Root accepts the worker's
   fingerprint only when it names a slot of the baseline record (the
   authorize or unlock step after identify) or the credential the worker
   reports creating (prove, repeat, probe), which no baseline slot names,
   and a retry count only as one nonzero byte displayed as a device
   claim. Any other difference cancels the
   child. A commit frame is accepted only after the operation's final
   step. `begin_login` and `admit_login_step` are those checks, and
   `login.rs` applies them; `login_start` and `login_successor` are the
   parts that need neither the record nor the worker's report.
5. **Requests and version.** The paired protocol becomes `TDLA003`,
   because TDLA002 states that no record contains a credential. Request
   `1b` selects a login operation (unlock, one-key or two-key first
   enrollment, addition, or removal with its slots), and `1c` carries the
   exact current description followed by one PIN. Root forwards that PIN to
   the worker as one bounded frame in a clearing owner and keeps no copy.
   Both peers ship atomically, without negotiation, as earlier additions
   did: the compositor's private client sends `1b` and its PIN field `1c`.
   Every `1b` starts its worker, and an unlock ends as NO RECORD while no
   record exists. Host
   child fixtures and the ignored root session fixture drive both requests
   through the real paired Session, as they do for secret operations.
   Request `1a` too is
   `TDLA003` and without negotiation. The worker's baseline, not root, tells
   it that no record exists: an unlock against an unenrolled baseline ends
   as NO RECORD before any description.
6. **Deadlines.** The fixed 120-second ceiling becomes 120 seconds per
   key ceremony, fixed when the operation starts and never renewed: unlock,
   removal and one-key enrollment 120 seconds, addition and two-key
   enrollment 240. An operation that shows a disclosure (TOKEN-LOGIN.md,
   "Enrollment, addition and removal"), every first enrollment and a removal leaving at
   most one key, adds a 120-second reading allowance, so reading it and
   approving it take nothing from the ceremonies: a one-key enrollment
   and such a removal 240 seconds, a two-key enrollment 360. The
   allowance is shared slack rather than reserved: an approval at once
   leaves the ceremonies the whole ceiling, and the slot may be held
   that long, while each token session keeps its own bound.
   The ceiling is consent's `login_ceiling`, so root, the worker and the
   compositor's attempt lifetime agree. Root does not know a removal's
   remaining count until the baseline, so until its first step it bounds
   a removal by the allowance too and then narrows to that step's
   ceiling; the worker is bounded by the longest, 480, until the
   description names its operation. Each token transaction keeps the
   transport's own two-minute bound. Physical timing is activation
   evidence. Root's deadline counts from just before it spawns the
   worker, so it ends a moment before the worker's, which counts from
   the worker's startup. The worker's commit margin makes it likely, not
   certain, that a write and its success frame land within it; a success
   root has not seen by its deadline is uncertain (below).
7. **Revocation.** Root performs TOKEN-LOGIN.md's "Cutover" whenever
   the reduced login state is not the one the volatile record
   `/run/td-login-cutover` names for this boot. That record names the
   state the console was last brought to.

   **The reduced state** is `unenrolled` or `enforced`, decided by the
   shared predicate's directory-and-name check alone, the one firstboot,
   td-login and `console-login-state` apply (TOKEN-LOGIN.md, "SSH"). It is
   not the `1a` answer, whose helper may also report the record
   unreadable. So root and the verb always reduce alike: a valid
   directory without the record name is unenrolled, and anything else is
   enforced. A later state that enforces without a record extends that
   shared check, never root's reduction alone:
   the protected tier's marker (`td-install/ENCRYPTION.md`) and the
   boot's `/run/td-admit` do (amendment 9), so a valid directory without
   the record name is enforced while either exists.

   **The record.** It is exactly three lines, each ending in a newline:
   - `td-login-cutover-v1`;
   - the boot ID, the 36 bytes of `/proc/sys/kernel/random/boot_id`
     without its newline;
   - `unenrolled` or `enforced`.

   It is root:root mode 0600, published by renaming a temporary
   `/run/td-login-cutover.tmp`, which the writer opens with
   `O_CREAT|O_EXCL|O_NOFOLLOW` after removing a stale one. Every writer
   holds the exclusive lock on the persistent `/run/td-login-cutover.lock`
   from before that removal to after the rename, a lock file it opens
   only as a single-link root:root mode-0600 regular file, so writers
   never interleave. Both writers run one source for the bytes and this
   publication, `td-firstboot/src/cutover.rs`, which td-authd compiles
   by its reviewed path.
   - Firstboot writes it in stage 1, under `/sysroot`, right after
     publishing its boot-time render, naming the reduced console state. A
     failure to write it fails that step, which stops boot as a failed
     render does.
   - Root removes it, under the same lock, as every cutover's first
     step, and writes it only after a cutover is observed complete,
     naming the state `console-login-state` reported. So a
     cutover interrupted at any point, or whose record cannot be
     written, leaves no record: a stale one could otherwise name the
     very state the login state returned to while the console
     was brought to another, and the next check would skip the
     revocation. A record that cannot be removed fails the revocation.
   - Root reads it with `O_NOFOLLOW|O_NONBLOCK` and requires a regular
     file, one link, root:root, mode 0600, at most 128 bytes and that
     exact grammar. Anything else, an absent record included, reads as
     naming no state, as does a record naming another boot ID.
   - A record that names no state for this boot needs a cutover to the
     current reduced state, whichever it is. On a stock boot firstboot
     has written it, so the check changes nothing.
   - An unavailable state never renders the ordinary policy: it reduces
     to enforced.

   **When it runs.**
   - Root begins the generation's check inside the first `1a` after
     Prepare: it computes the state, begins the check, then answers, so
     that answer already reads `01` if a cutover began. That first check
     is the authority-start check, since root learns only from Prepare
     whether the boot is live.
   - After every login operation, including one whose worker failed or
     whose outcome is uncertain, the check begins when the operation
     ends, before its terminal status is delivered. The compositor's `1a`
     after that status therefore already sees it.
   - A live boot (`td.live=1`) runs none, since root answers `1a`
     unenrolled there by fiat.

   **Beside the slot.** A cutover does not take the one operation slot,
   so no request meets it as busy, and a login operation, an inspection
   or an elevation may run beside it. A check that falls due while a
   cutover runs is taken in the same `tick` that settles or holds it, so
   no `00` or `03` is reported between the two, and a state that changed
   meanwhile converges to the newer state; a failure that owes a reboot
   drops it, since the reboot enforces whatever state it would find. The
   cutover is a nonblocking state machine that `tick` advances; `1a`
   reports it pending (`01`) until it settles. Generation teardown
   abandons a cutover in flight without writing the record, killing its
   render or td-svc client, so the next generation's check repeats it.

   **The cutover:**
   - It removes the record (**The record**), before anything else.
   - It reads the effective console state through the root subcommand
     `td-firstboot console-login-state`. The command inspects the same
     UID-1000 login record as the boot check. Root
     launches it as it launches its helpers, with an empty environment
     and `/` as its working directory, and reaps it without blocking.
     Its output must be exactly `unenrolled` or `enforced` and a newline,
     read through a 16-byte bound, and its exit successful; anything
     else is a failed render. At ten seconds, and at generation teardown,
     root kills and reaps it, so no stale render can land after a newer
     cutover's.
   - It returns the greeter's line to root:root with the pinned terminal
     mode, so no descriptor opened after the state change and before the
     restart outlives it (`td-login/TOKEN-LOGIN.md`, "Cutover").
     - The line is `/dev/ttyS0`, the greeter unit's `tty=`, which a
       recipe test pins.
     - Root takes the line only once `symlink_metadata` shows a
       character device: `lchown` to 0:0 first, then mode 0600, then it
       reads both back.
     - An absent node is skipped, since no session can hold it.
     - A node of any other type, or a failed change or read-back, is a
       failed revocation.
   - It asks td-svc to restart the serial `greeter`.
   - Each control exchange, `restart NAME` or `status NAME`, is a
     `/bin/td-svc` client child launched as the render is: empty
     environment, `/` as its working directory, its reply read through a
     256-byte bound, reaped without blocking, and killed at its bound.
     td-svc serves one connection at a time, and its client and server
     each wait 10 seconds for an answer (`td-svc/src/control.rs`,
     `REPLY_TIMEOUT`), so a busy supervisor says so only after 10
     seconds, which a shorter bound would never see. The bound is 12
     seconds: past those 10, by which the client's own timeout or the
     server's busy reply is reached and the client exits, with two
     seconds for its start and its reply.
   - It polls `status` for each unit every 250 milliseconds until the
     unit has left `stopping` and runs a new leader. Leaving `stopping`
     means that the greeter’s controlling terminal containment is empty. A new leader is a pid different from the leader
     recorded before the request, whose `/proc` start time is later than
     the request. The greeter is `restart=always`, so after the request
     `failed` with a retry pending and `held` are td-svc's restart
     backoff, and `down` a start still to come: each is polled until a
     new leader runs or the deadline passes. Only `stopped`, an
     operator's standing stop, fails the revocation at once.
   - Each unit must finish within 30 seconds of its request: longer
     than one exchange and its retry (24 seconds), and than the default
     10-second `stop-timeout` plus KILL observation even under
     emulation. The deadline is checked before any reply is accepted,
     so a reply readable only after it fails the unit.
   - Only then does it write the record and settle (`00`).

   One transient td-svc failure, a busy reply or a client that exits
   having printed nothing (its own timeout, or no supervisor to
   connect to), is retried once. A failed revocation, never only a
   warning, is any of:
   - a refusal after that retry;
   - a failed render;
   - a failed hand-back;
   - a record that cannot be removed;
   - a unit `stopped` after its request;
   - a client still running at its 12-second bound;
   - a teardown still pending at its deadline.

   On a failed revocation:
   - The `1a` revocation status reads failed (`02`).
   - The compositor shows `A CONSOLE SESSION COULD NOT BE CLOSED:
     RESTARTING` on its lock surface and attention screen.
   - Root asks td-svc for an orderly `reboot` through `/bin/td-svc
     reboot`, as td-install requests one: a client child bounded and
     retried once after a transient failure exactly as a control
     exchange is.
     The reboot's boot ordering then enforces the boundary: firstboot
     records the local login state before the greeter starts.
   - Root makes that request only once no operation holds the slot, so a
     reboot never interrupts an update, an elevation or a login commit.
     The slot operation's own deadline bounds the wait. While `02`
     reads, the compositor sends no request that takes the slot, and
     one that arrives is a protocol violation that ends the generation.
   - If that request fails too, the authority ends its generation, and
     the next generation's check repeats the cutover.
   - If td-authd ends the generation while the reboot is owed and td-svc
     has not accepted it, teardown requests it once the slot, its
     operation and its inspection, is reaped, or waits for a request
     already made, no longer than the request's bound and its one
     retry's; a refusal is logged, and the next generation's check
     repeats the cutover. A slot that could not be reaped requests no
     reboot: the guard stands, and the next failure in that boot holds.
     This covers only the generations td-authd itself ends: if the
     compositor dies first, pair-run SIGKILLs td-authd, no teardown
     runs, the guard stands, and a second failure in that boot holds
     likewise.

   **Reboot guard.** Before requesting an automatic reboot, root writes the
   current boot ID to the durable root-owned mode-0600
   `/var/lib/td/login/cutover-reboot`; readers of the record ignore it, and
   the first successful check of any later boot removes it. A failed
   revocation while that file exists requests no further reboot: the
   machine stays in its boot-time state, where firstboot's render and
   td-login's refusal already enforce the boundary, and the `1a` status
   reads held (`03`), which the compositor shows on its lock surface and
   attention screen as `SESSION REVOCATION FAILED AFTER A RESTART`. If the
   guard itself cannot be written, for example because the directory is
   damaged, root likewise holds without rebooting and shows the same
   notice; it never reboots unguarded. Root walks the guard's directory
   without following a link, holds it, and creates the guard through it
   only when the shared predicate's directory check passes on the held
   descriptor (root:root, mode 0700, its rule for the login directory);
   a directory that fails it is unwritable. At
   most one automatic reboot therefore separates two successful checks.

   **As implemented.** `revocation.rs` holds the state machine;
   `session.rs` begins checks and ticks it from every request's `tick`,
   `1a`'s included, and refuses a request that takes the slot (`17`,
   `18`, `19`, `12`, `16`, `1b`, `1d`, `1e`, `20`, `21`, `25`, `2e 00`)
   while `02` reads. The
   render, each control exchange and the reboot request are the bounded
   helper launch of amendment 1's helper, reading standard output
   instead; a control client's output is read whatever its exit, since
   td-svc's client prints a refusal and then exits unsuccessfully.
   Where the text above leaves a choice:
   - Each unit's leader is read with `status` before either restart is
     requested. A new leader's start time, `/proc/PID/stat` field 22, is
     compared with `/proc/uptime` read just before its request, both in
     USER_HZ (100) ticks on the boot clock, so "later" is at tick
     granularity: a start in the request's own tick counts.
   - A transient failure is td-svc's two busy replies (its loop did not
     answer in time, or is not accepting requests), or a client that
     exits unsuccessfully having printed nothing: its own reply timeout,
     or a connection it could not make, which its standard error alone
     tells apart. Each exchange, and the reboot request, retries once.
     Any other `error:` reply, a reply past 256 bytes, a client root
     killed at its bound, or a reply that is not exactly a status line,
     a `NAME: ...` acknowledgement or one of `reboot`'s two acceptances,
     is a refusal: a client still running past the bound is not a busy
     supervisor.
   - A record that cannot be written after a completed cutover is logged
     and the status still settles: the sessions are already closed, and
     the next check repeats the cutover.
   - Teardown kills a render or control client in flight and reaps it
     within one second, then leaves it to the launch's nonblocking drop,
     for the drop's reason: a child the kernel cannot kill must not wedge
     td-authd. An owed reboot's request is awaited to its bound and its
     retry's instead, since killing it could lose the reboot.
   - The guard is created directly with `O_CREAT|O_EXCL|O_NOFOLLOW`, so
     any existing entry under its name, of any type, holds. A successful
     check removes a guard whose contents are not exactly this boot's ID
     and a newline, and keeps every guard while the boot ID cannot be
     read.
8. **Update consent.** On an enrolled or unavailable machine, request
   19 refuses, before any presentation, a queued deployment that does not
   carry the login-key tier marker or, when the record on disk is
   readable, whose marker does not list that record's version. The marker
   is a member of the deployment's `initramfs.cpio`, not a manifest line;
   TOKEN-LOGIN.md, "Deployments", owns its bytes and how a reader checks
   them, here through the held directory File, against the ID the update
   was admitted with, opening `initramfs.cpio` as that section requires
   of a requester-owned file. The state, and an enrolled record's
   version, the helper's version byte, are read afresh for the
   selection: amendment 1's predicate, then its helper, whose answer
   updates amendment 1's cache. A refusal sends no description, retires
   the queued request as one whose installation cannot start (its public
   client's completion byte is `00`) and answers `99 01`; the compositor
   shows `UPDATE CANNOT READ LOGIN KEYS` on the attention screen, where
   `99 00` shows its no-installation notice. An unenrolled machine, a
   live boot's whole-disk installation and every `99 00` case are
   unchanged. TOKEN-LOGIN.md cites this as the update-consent rule. No
   key is required; consent is otherwise unchanged.

   td-authd compiles td-secret's
   `login_tier.rs` through one reviewed `#[path]` in `main.rs`, which
   request `1d`'s selector reader shares, and `Ready::reads`
   reads the marker afresh at selection, through the held directory, as
   the requester's files, against the admitted ID; the selection is
   already taken, so a refusal is `Intake::finish(false)`. The status's
   `admits` is amendment 1's `refresh`, which also returns an enrolled
   record's version, and reads no marker on an unenrolled machine. The
   read is synchronous inside the request, on the serialized channel
   whose compositor end waits five seconds for an answer, so it gives up
   after two seconds (`MARKER_GIVE_UP`), reading no version: with
   amendment 1's two-second helper before it, a requester's archive too
   large or slow to hash in time is refused with `99 01` inside that
   receive rather than ending the paired generation (TOKEN-LOGIN.md,
   "Deployments"). The worker's own reads keep ten seconds each.

   The system recipe writes the marker into every deployment (TOKEN-LOGIN.md,
   "Deployments"). On an enrolled or unavailable machine, request 19 admits a
   queued deployment whose marker lists the enrolled record's version, or any
   marked one while the record cannot be read, and refuses every other with
   `99 01`. An unenrolled machine reads no marker. The full-system refusal
   is `native-login-system`'s, which depends on the recipe's marked
   deployments.
9. **Session admission.** `td-install/ENCRYPTION.md`'s
   "Verified account handoff" owns the admission record and the rules
   td-authd applies to it. At an installed boot's Prepare, before the
   compositor's first `1a`, root reads, unlinks and judges
   `/run/td-admit/v1` after creating `/run/td-admit/consumed`
   exclusively, and creates `/var/lib/td/login/protected` whenever
   `/run/td-admit` exists, which only a protected release leaves
   (`handoff.rs`, compiling td-boot's `admission.rs` for the record's
   bytes). A live boot consumes nothing. With that marker or
   `/run/td-admit` present an unenrolled login state is answered as
   unavailable with the new cause `0d`, so it locks as every unavailable
   answer does; the lock surface says no login key is enrolled and that
   a boot with the disk PIN or a primary disk key unlocks. The shared
   predicate reports either without the record name as its own protected
   state, which firstboot, td-login and the revocation's reduction
   enforce, and request 19 treats as it treats unavailable. The `9a`
   answer gains one final byte after the revocation byte: `01` in the
   first answer of a generation the record admitted, `00` in every other
   answer. The
   compositor then paints the session rather than the lock surface for
   that generation's first frame (`td-compositor/DESIGN.md`, "The lock
   surface"), and ends the generation on a `01` in any later answer. The
   admission authorizes no login-key operation; with the marker or
   `/run/td-admit` present root and the worker apply TOKEN-LOGIN.md's
   protected-volume rule
   ("Enrollment, addition and removal"): the last key's removal is
   refused (`85`), and so is a first enrollment without a disk proof
   (`84`), the operation only that proof can authorize; until
   the protected tier's activation no production build decodes the proof
   (amendment 10), so there every first enrollment is.
   The disk proof's keyslot test runs through amendment 10's
   `storage-operation`, never in the login worker. Both peers ship the
   byte atomically, still `TDLA003`, as request `1a` did.

   Choices the handoff left open, each the fail-closed reading: the
   record directory must itself be a root:root mode-0700 directory, or
   nothing in it is touched; the record must share its device with that
   directory and with the topmost mount at `/run` in
   `/proc/self/mountinfo`, which must be tmpfs; a name at `v1` of any
   kind is unlinked before the consumed marker is made; whatever
   `/run/td-admit` holds, a refused record, a record of method 0, an
   untrustworthy directory or nothing, the boot is protected, so the
   persistent marker is made, and one that cannot be made is retried at
   every later Prepare while the predicate enforces through
   `/run/td-admit` alone; `td-boot admit` leaves the directory, empty,
   after a failure where it can; the age is `/proc/uptime`'s first
   field, `CLOCK_BOOTTIME`, to the hundredth; a record admits only when
   the protected marker was made or found; and the admission byte goes
   with the generation's first `1a` answer whatever that answer's
   state.
10. **Storage operations.** ENCRYPTION.md fixes each one ("Selector
    update", "Re-encrypting upgrade", "Protector management"). The
    selector update is implemented (`storage.rs`, `20 01`); like the
    login worker's writes it starts no worker outside test builds
    (`OPERATIONS`) until the protected tier's activation
    (`td-install/encryption/increments.md`), so a production build
    answers every `20` `a0 00`. The disk proofs are implemented too
    (`proof.rs`, `1b 0b`) and decoded only where `OPERATIONS` is set,
    so a production build reads `1b 0b` as a malformed selection, a
    protocol violation, until that activation lifts both together. The
    upgrade and its cancellation are implemented (`20 02`, `20 03`)
    behind the same `OPERATIONS`. Protector management (`20 04` to
    `20 09`): its consent tags 19 to 24 and the choose step are
    implemented. So are the addition, the removal and the recovery-key
    removal (`20 04` to `20 06`), behind the same `OPERATIONS`, and the
    compositor selects
    them. So are the three requests (`20 07` to `20 09`), behind the
    same `OPERATIONS`, and the compositor selects them. Secure Boot
    enrollment (`20 0a`) is not yet fixed.
    One fixed root `/bin/td-install storage-operation --uid 1000` child
    per operation, the storage worker (`td-install/DESIGN.md`, "Storage
    operation worker"), launched and supervised as the login worker is
    ("Login-key operation supervision" below: empty environment, `/`
    cwd, null stdout and stderr, a private stdin socketpair, the
    authority's process group, the nonblocking framed endpoint), with
    the same presentation and commit rounds, cancellation, deadlines and
    teardown, and holding the same single operation slot, carries
    the protected tier's selector update, upgrade and its
    cancellation, protector management (token addition and removal,
    recovery-key removal, the PIN-change, TPM-clear and re-enrollment
    requests), optional Secure Boot enrollment, and the keyslot test of
    TOKEN-LOGIN.md's login-key disk proof. Physical selection alone
    starts one, from the attention menu's storage screen
    (`td-compositor/DESIGN.md`, "Storage operations") or, for a disk
    proof, from the key-management screen. Each presented step's
    description names the operation, its tokens' fingerprints and, for a
    PIN or recovery-key step, which secret it asks for; secrets reach
    the worker through `1c` and its `16` frame.

    **Selection.** Request `20` and one operation byte selects a storage
    operation: `01` selector update, `02` upgrade, followed by its shape
    and key count ("The upgrade" below), `03` upgrade cancellation, and
    protector management ("Protector management" below): `04` FIDO2
    token addition, followed by its proof byte and its role byte, `05`
    FIDO2 token removal, `07` PIN-change request, `08` TPM-clear request
    and `09` TPM re-enrollment request, each followed by its proof byte,
    and `06` recovery-key removal, which takes no operand. A proof byte
    is `01` for the volume's recovery key or `02` for a disk security
    key, and a role byte `01` fido2-primary or `02` fido2-recovery. `0a`
    Secure Boot enrollment is assigned here, and its operands and steps
    are fixed by its own increment's documentation commit, before its
    code, under this framing; until then it decodes and is refused as
    this build's. Every build decodes the operand bytes of `20 02` and
    of `20 04` to `20 09` first: an operand outside its range, a missing
    operand or a trailing byte after any selection is a protocol
    violation that ends the generation, as a malformed `1b` is, before
    the rule below answers a well-formed one. `20` needs completed
    preparation and an empty slot, as `1b` does, or ends the generation;
    it answers `a0 01` and the operation's 32-byte nonce, started, or
    `a0 00`, refused in this build. `a0 00` comes first: an operation
    this build refuses, and every well-formed `20` in a production
    build, is answered `a0 00` before preparation or the slot is
    checked, so such a `20` ends the generation only while a failed
    revocation restarts the machine or a suspend is pending. The private
    channel routes `20` to the paired session beside `10` to `1f`, and
    routes `21`, the console power choice ("Physical console power"),
    there too; `22` to `24` are the program
    authority's ("Application requests"). Polls `11`, cancellation `15`,
    presentation `13`, commit `14` and the secret request `1c` are a
    login operation's, with the same answers (`91 0b` while root waits
    for the worker's baseline, `91 03` to `91 06`, `91 0c`, `91 0d` and
    `91 0e`; `9c`; `95`).

    **Disk proofs.** Request `1b 0b P` followed by a first enrollment
    (`08 01`, `08 02`), an addition (`09`) or a removal (`0a`, the count
    and slots), each as `1b` spells it, selects that login operation
    authorized by a disk proof instead of an enrolled key: `P` is `01`
    for the volume's recovery key and `02` for a disk security key, any
    other refused. An unlock has no such form. It is a login operation
    in every other respect: the `9b` answers, the slot, the polls and
    the ends. Root reads the protected marker at the start, as for `84`
    and `85`, a read failure counting as present, and without it ends
    the operation with `86`, a disk proof on a machine that is not
    protected, before any worker starts. Otherwise root starts the login
    worker, which sends its baseline (`18`), then the storage worker,
    which sends its own; root builds the first description (consent
    tags 13 to 15, the proof's first step, with the disclosure
    where the operation discloses) from both and sends it to the
    storage worker alone. The storage worker presents the proof's
    steps, takes the recovery key or the disk key's PIN, verifies the
    proof and tests the keyslot it opens, then sends `14` and exits; it
    writes nothing and has no commit round. Only after observing that
    success and that exit does root send the login worker its first
    frame, the description of the proof's last step, which the worker
    admits without presenting it (`td-secret/DESIGN.md`, "Login-key
    worker"); the operation then continues in the login worker, whose
    next step is a new key's connect or, for a removal, the commit round
    over that proof step. The login worker's first-frame wait is
    therefore bounded by its operation deadline rather than a frame
    time. A failure, cancellation or deadline at any point stops and
    reaps both children before the end is reported: the login worker is
    killed, and the storage worker's channel is closed first, which its
    keyslot test's child reads as cancellation, then the worker is given
    up to one second (`GRACE`) to remove its header copy and exit
    before it is killed; teardown and drop do the same. Root reads the
    volume from the storage worker's baseline: no encrypted td volume,
    or one the worker refused, ends the operation `20`, an upgrading
    one, or one whose baseline does not offer the chosen proof (no
    `recovery-key` marker, or no fido2 token), `21`. `proof.rs` holds
    the two workers in order: the login worker until its baseline, the
    storage worker through the proof, then the login worker resumed. Root admits each
    step the storage worker presents against both baselines: a disk
    key's fingerprint must name a fido2 token of the volume's baseline
    and no key of the login baseline, and its retries be one nonzero
    byte, as an authorize step's are; the
    recovery-key step needs a `recovery-key` marker in that baseline. A
    `1c` for the recovery-key step must hold exactly 48 ASCII digits,
    which root forwards unparsed; anything else is a protocol violation
    that ends the generation, since the compositor's field admits
    nothing else. The ceilings (amendment 6) count the proof as one key
    ceremony: a removal by disk proof 120 seconds, an addition 240, a
    first enrollment 240 for one key and 360 for two, each plus the
    reading allowance where it discloses, so `LOGIN_LONGEST` becomes
    480. Only a build with `storage::OPERATIONS`, a test build until
    the protected tier's activation, decodes a disk-proof selection;
    elsewhere one is a protocol violation, and the protected-volume
    refusals (`84`, `85`) stand. In a test build a first enrollment on a
    protected machine without a proof still ends with `84`.

    **Consent tags.** Tags 13, 14 and 15 are a first enrollment, an
    addition and a removal authorized by a disk proof: each is tag 8's,
    9's or 10's value with one proof byte after the account, `1` the
    recovery key or `2` a disk security key, any other refused. Three
    steps join the table above: recovery key (9, no fields), disk
    identify (10, no fields) and disk authorize (11, fingerprint and
    retries), the fingerprint being the first four bytes of SHA-256 over
    the credential ID a fido2 token of the header names. The proof steps
    replace identify and authorize: recovery key alone, or disk identify
    then disk authorize, as `P` chose, followed for an enrollment by
    each new key's connect, create, prove, repeat and probe, for an
    addition by the new key's, and for a removal by nothing, its last
    proof step being `Last`. An enrollment's first step is its proof's
    first, which then carries the disclosure and awaits approval, and
    no connect does; a removal leaving one key discloses on its proof's
    first step. Tags 8 to 10 never carry a proof step, and 13 to 15
    never identify or authorize. Recovery key and disk authorize ask for
    a secret (`asks_pin`), the first the recovery key, the second the
    disk key's PIN. The rows name the operation as tags 8 to 10 do, then
    `AUTHORIZED BY DISK RECOVERY KEY` or `AUTHORIZED BY A DISK SECURITY
    KEY`, each within `PROMPT_COLUMNS`; the recovery-key step shows
    `TYPE THE DISK RECOVERY KEY`, disk identify `CONNECT ONE DISK
    SECURITY KEY ONLY`, and disk authorize `DISK SECURITY KEY` with its
    fingerprint, then a PIN
    step's two rows. The widest such value, a removal of eight keys at
    its disk authorize step, is 99 bytes.

    Tag 16 is the selector update: right after its tag byte one form
    byte, `1` direct on a device-bound volume, `2` direct on a
    FIDO2-primary volume or `3` staged on a TPM-primary volume, any
    other refused, then the 64 lowercase hexadecimal bytes of the running
    deployment's manifest ID, which is `current`'s: 110 bytes in all. It
    has one step and no step byte: its description is presented once,
    Enter approving that presentation, and it is `Last`. Its rows are `UPDATE
    THE BOOT SELECTOR ON DISK`, `FROM THE RUNNING SYSTEM` and the ID's
    rows as tag 5 shows them, then the form's two: `THE NEXT BOOT ASKS
    FOR THE DISK PIN` and `AND COMPLETES THE UPDATE` (3), `THE NEXT BOOT
    NEEDS THE RECOVERY KEY` and `AND A CONFIRMED RESEAL` (1), or `EVERY
    BOOT ASKS FOR A SECURITY KEY` and `AS IT DOES NOW` (2); then the
    approval rows.

    Tag 17 is the upgrade. Right after its tag byte come the big-endian
    u32 account, which must equal the owner; the shape byte, `1` TPM
    primary or `2` FIDO2 primary; the new key count, 0 to 2 for the TPM
    shape and 1 to 2 for the FIDO2 shape; and the 64 lowercase
    hexadecimal bytes of the running deployment's manifest ID, as tag 16
    carries it. Then the step: one key byte, `0` for the review and 1
    through the count for that new key's ceremony, the step byte and
    the step's fields. A new step joins the table above, review (12, no
    fields), which awaits approval; the key steps
    are connect, create, prove, repeat and probe with their login
    fields. The only order is the review, then for each new key in turn
    its connect, create, prove, repeat and probe; the last step is the
    review when the count is 0 and the last key's probe otherwise, and a
    repeat or probe names the credential its prove named. The widest
    value, a prove or repeat step, is 122 bytes, and the review 117. The
    rows are `PROTECT THE DISK: TPM AND PIN` or `PROTECT THE DISK:
    SECURITY KEYS`, then `NEW RECOVERY KEYS: N` (TPM) or `NEW PRIMARY
    KEYS: N` (FIDO2), then the step's. The review's are the ID's rows
    as tag 5 shows them and the disclosure ENCRYPTION.md's phase 1
    requires before consent, `THE NEXT BOOT REWRITES THE DISK`, `ONE
    READ AND ONE OR TWO WRITES`, `OF THE WHOLE VOLUME`, `IT NEEDS MAINS
    POWER`, `THE MACHINE IS UNUSABLE UNTIL DONE`, `IT ASKS FOR THE
    RECOVERY KEY` and `WHICH STAYS THE RECOVERY PROTECTOR`, then `AND
    FOR A NEW PIN` (TPM, no new keys), `AND FOR THESE KEYS AND A NEW
    PIN` (TPM) or `AND FOR THESE KEYS` (FIDO2), then for the FIDO2 shape
    its trade-offs, `AN ALTERED BOOT CAN TAKE THE DISK`, `FROM ONE USE
    OF A KEY AND PIN`, `WHILE A FIRMWARE TPM GUESS COUNT` and `CAN ROLL
    BACK WITH ITS FLASH`, and last the approval rows. A key
    step's are a first enrollment's, `NEW KEY K OF N` and the step's own
    rows, but for the create step's `CREATE A DISK CREDENTIAL`, without
    the ID, which its bytes still bind and the review showed. Every row
    but the ID's, which wraps as tag 5's does, is within
    `PROMPT_COLUMNS`, and none uses an apostrophe or a parenthesis.
    Create, prove and repeat ask for the new key's PIN (`asks_pin`).

    Tag 18 is the upgrade's cancellation: nothing after its tag byte, 45
    bytes in all, one step and no step byte, `Last`, as tag 16's. Its rows are `CANCEL PROTECTING THE DISK`, `THE
    NEXT BOOT MAY NEED` and `THE RECOVERY KEY AND A RESEAL`, since the
    selector phase 1 wrote may no longer match the device-bound seal,
    then the approval rows.

    **Tags 19 to 24** are protector management's, one per operation
    byte:

    | Tag | Operation | Its own fields |
    | --- | --- | --- |
    | 19 | `04` addition | role byte: `1` fido2-primary, `2` fido2-recovery |
    | 20 | `05` removal | the volume's tokens and the chosen position (below) |
    | 21 | `06` recovery-key removal | none, and no proof byte |
    | 22 | `07` PIN-change request | pending byte (below) |
    | 23 | `08` TPM-clear request | pending byte |
    | 24 | `09` re-enrollment request | pending byte |

    Each value starts, right after the tag byte, with the big-endian u32
    account, which must equal the owner. Then comes the proof byte, `1`
    the recovery key or `2` a disk security key, as in tags 13 to 15;
    tag 21 has none. Then come the tag's own fields, the step byte and
    the step's fields. A later step repeats every field before its step
    byte.

    Tag 20's own fields, in order:

    1. shape: `1` TPM primary, `2` FIDO2 primary;
    2. marker: `1` when a `recovery-key` marker names a keyslot, else
       `0`;
    3. tpm-pin: `1` when a tpm-pin token naming a keyslot is on the
       header, else `0`;
    4. the count of FIDO2 protectors, the fido2 tokens naming a
       keyslot, 1 to 4;
    5. that many protectors in token-number order, each its role byte
       and fingerprint;
    6. the chosen position: `0` at the choose step, 1 through the count
       at every later step.

    In the TPM shape every listed token is fido2-recovery. In the FIDO2
    shape the tpm-pin byte is `0`. Other values refuse.

    The pending byte of tags 22 to 24 is `0` when the header holds no
    `td-request` token, or `1` to `3` for the pending request's
    operation in tag order: PIN change, TPM clear, re-enrollment. The
    new request replaces it.

    **The choose step.** A new step joins the step table above, beside
    tags 13 to 15's: choose (13, no fields). It asks for an entry
    (`asks_pin`), one digit naming the token to remove. Its successor
    sets the chosen position, which no later step changes. The chosen
    position must name a removable token (`Removal::removable`):

    - in the TPM shape, any token while the tpm-pin byte is `1`, and
      otherwise only one whose removal leaves another FIDO2 token, so
      the recovery key is never left alone;
    - in the FIDO2 shape, one whose removal leaves a fido2-primary token
      and either two FIDO2 tokens or the marker.

    Tag 20's disk authorize step must name a token other than the chosen
    one.

    **Step orders.** The proof steps are tags 13 to 15's: the recovery
    key alone, or disk identify then disk authorize, as the proof byte
    chose. Tag 21 always uses the second.

    | Tag | Steps, in order | `Last` |
    | --- | --- | --- |
    | 19 | the proof steps, then the new key's connect, create, prove, repeat and probe | probe |
    | 20 | choose, then the proof steps | the last proof step |
    | 21 | disk identify, which carries the disclosure and awaits approval, as a login disclosure step does; then disk authorize | disk authorize |
    | 22 to 24 | the proof steps | the last proof step |

    **Widest values.**

    | Tag | Widest step | Bytes |
    | --- | --- | --- |
    | 19 | prove, repeat or disk authorize | 57 |
    | 20 | disk authorize, with four tokens | 81 |
    | 20 | choose, with four tokens | 76 |
    | 21 | disk authorize | 55 |
    | 21 | disk identify | 50 |
    | 22 to 24 | disk authorize | 57 |

    **Rows.** A description shows, in order: the operation's rows below;
    for tags 22 to 24, the pending row; the proof's row, `AUTHORIZED BY
    DISK RECOVERY KEY` or `AUTHORIZED BY A DISK SECURITY KEY`, tag 21
    always the second; then the step's rows, as tags 13 to 15 show a
    proof step and tag 17 a new key's step, with `CREATE A DISK
    CREDENTIAL` at create; tag 19's connect step after a disk key's
    proof first shows `REMOVE THE AUTHORIZING KEY`, as tag 14's does.
    Last, tag 21's identify step shows the approval rows. Every
    row is within `PROMPT_COLUMNS` and uses no apostrophe, comma or
    parenthesis. The one exception is a PIN step's fixed row `ENTER ITS
    PIN, THEN TOUCH THE KEY`.

    | Tag | The operation's rows |
    | --- | --- |
    | 19 | `ADD A DISK SECURITY KEY`; `AS A PRIMARY KEY` or `AS A RECOVERY KEY` |
    | 20 | `REMOVE A DISK SECURITY KEY`; at the choose step, the list below; at every later step, the chosen token as `REMOVES 2: RECOVERY KEY 1a2b3c4d` (its position, role and fingerprint, since two tokens may share a fingerprint) |
    | 21 | `REMOVE THE DISK RECOVERY KEY`; at its identify step, the disclosure `AFTER THIS ONLY THE SECURITY KEYS`, `ON THE DISK CAN OPEN IT` and `LOSING THEM ALL LOSES THE DATA`; the approval rows come last, after the step's |
    | 22 | `REQUEST A DISK PIN CHANGE`, `THE NEXT BOOT BY THE PIN`, `ASKS FOR A NEW PIN` |
    | 23 | `REQUEST A TPM CLEAR`, `THE NEXT BOOT ASKS TO CLEAR`, `THE TPM AND ALL ITS KEYS`, `BOOTS AFTER NEED A SECURITY KEY`, `OR THE RECOVERY KEY` (the two boots that take the lockout and offer the reseal) |
    | 24 | `REQUEST TPM RE-ENROLLMENT`, `THE NEXT BOOT BY A SECURITY KEY`, `OR RECOVERY KEY ASKS TO RE-ENROLL` |

    The choose step's list is `CHOOSE THE KEY TO REMOVE`, one row per
    token, then `TYPE ITS NUMBER`. A token's row is its position,
    `PRIMARY KEY` or `RECOVERY KEY`, and its fingerprint (`2: RECOVERY
    KEY 1a2b3c4d`), followed by ` - NEEDED` when the token is not
    removable. The pending row, shown when the pending byte is not `0`,
    is `REPLACES THE PENDING PIN CHANGE`, `REPLACES THE PENDING TPM
    CLEAR` or `REPLACES THE PENDING RE-ENROLLMENT`, the last exactly 34
    columns.

    Tag 25 is reserved for operation byte `0a`, and decodes as unknown
    until its increment fixes it.

    **The selector update.** At `20 01` root starts the storage worker,
    which sends its baseline: the volume's state, its tokens and the
    running deployment's standing. Root derives the form from that state
    (device-bound 1, FIDO2 primary 2, TPM primary 3) and, before any
    description, ends the operation with the storage worker's own kinds
    from its baseline: `20` for no encrypted td volume or a header td's
    reader refuses, `21` for an upgrading volume, whose upgrade writes
    the direct form itself, and `22` for a running deployment that is
    not an acknowledged `current` with no pending attempt. An
    unencrypted volume takes no selector update: none of ENCRYPTION.md's
    forms names one. Otherwise it sends tag 16's description; the worker
    repeats it as its one step, which root presents (`91 04`) and
    acknowledges once the compositor's receipt arrives, sent only after
    Enter approves it; then
    the commit round, in which the worker stages or writes the pair
    (ENCRYPTION.md, "Selector update"). Its ceiling is 240 seconds,
    fixed at the selection: 120 for the worker's reads and the approval, which
    the worker presents only once its reads are done, and 120 for the
    writes, which the worker begins only with 120 seconds of its
    deadline left (its commit margin). Root enforces only the whole 240
    seconds, accepting the approved receipt until then; the split is
    the worker's, which answers a receipt with under 120 seconds left
    with `08` before its commit invitation. After root's `13` an outcome
    other than `14` and a successful exit is uncertain (`91 0e`), as a
    login write's is, but for the worker's `28` CHANGED with its
    successful exit: the worker sends it only from its checks after
    `13` and before its first write, so it is definite and root reports
    it as `91 0d 28 00`. Success shows the form's result
    (`td-compositor/DESIGN.md`, "Storage operations").

    **The upgrade.** ENCRYPTION.md's phase 1 ("Re-encrypting upgrade").
    `20 02 S N` chooses the shape `S`, `01` TPM primary or `02` FIDO2
    primary, and the new key count `N`, 0 to 2 for the TPM shape, each a
    fido2-recovery token, or 1 to 2 for the FIDO2 shape, each a
    fido2-primary token; a volume takes more by token addition (`04`)
    once protected. Root reads the login state at the start, as it reads
    the protected marker for a disk proof, and ends the operation with
    `87` unless it reads enrolled, before any worker starts: an upgrade
    makes login-key consent the volume's, which an unenrolled or
    unavailable state cannot give. Otherwise it starts the storage
    worker, whose baseline must show a device-bound volume (`20` for no
    encrypted td volume or a refused header, `21` for any other state)
    and an acknowledged `current` with no pending attempt (`22`); root
    ends the operation with that kind before any description. It then
    sends tag 17's review; the worker repeats it, after its reads, as its
    first `10`, which root presents (`91 04`) and acknowledges once the
    compositor's receipt arrives, sent only after Enter approves it.
    The worker's reads may end it first,
    with `20`, `21`, `23`, `24`, `28` for a header that is not the one
    its baseline read, definite since nothing is written, or, for the
    TPM shape, `27`, which root forwards as it forwards a selector
    update's `23` and `24`. Each
    later step is a first enrollment's key ceremony, which the worker
    presents and root admits as `admit_login_step` admits one
    (`Request::admit_upgrade_step`: tag 17's successor rule, a created
    fingerprint no fido2 token of the baseline names, nor an earlier new
    key's created credential, and no credential reported before prove),
    taking a PIN step's `1c` as a login step's.
    After the last step's acknowledgement comes the commit round, in
    which the worker writes phase 1's header commits and the selector
    (`td-install/DESIGN.md`, "Storage operation worker"). The ceiling is
    fixed at the selection: 240 seconds and 120 more for each new key,
    240, 360 or 480, the reads and the review taking the first 120, each
    key ceremony its 120 and the writes the last 120 behind the worker's
    commit margin, as for the selector update; `LOGIN_LONGEST` (480)
    remains the largest operation. The outcome rules after `13` are the
    selector update's: anything but `14` and a successful exit is
    uncertain (`91 0e`), but for `28` with a successful exit (`91 0d 28
    00`).

    **The cancellation.** `20 03` takes no operand. Root starts the
    storage worker, whose baseline must show an upgrading volume (`20`
    as above, `21` for any other state), and sends tag 18; the worker repeats it once its read of the header
    finds the upgrade cancellable, still in state U0 (`21` otherwise,
    `20` for a header gone or refused, or `28`, definite, for one that
    is not the baseline's), which root forwards, and the presentation,
    receipt and commit round are the selector update's. Its writes
    remove the `td-upgrade` token, then the pending fido2 tokens, each a
    key-less header commit. Its ceiling is 240 seconds, split as the
    selector update's, and its outcome rules are the same.

    **Protector management.** ENCRYPTION.md's "Protector management".
    At `20 04` to `20 09` root starts the storage worker. Its baseline
    must show a protected volume, `03` or `04`; otherwise root ends the
    operation with `20` (no encrypted td volume, or a refused header) or
    `21` (any other state). Root also ends it, before any description,
    with `21` and a detail when the baseline cannot take the operation:

    | Detail | Meaning |
    | --- | --- |
    | `00` | The proof is not offered: the recovery key without a marker, a disk key without a FIDO2 protector, or a removal by disk key without two |
    | `01` | An addition the shape cannot take: a role it does not take (the TPM shape takes fido2-recovery only), or no room (four fido2 tokens, or in the FIDO2 shape three of that role; every fido2 token counts, an orphan too, as td-protector's reader counts them) |
    | `02` | A removal with no removable protector (`Removal::removable`), or a recovery-key removal outside the FIDO2 shape, without the marker, or without two FIDO2 protectors, one of them fido2-primary |
    | `03` | A request without the protector it acts on: a PIN change without the TPM shape, a tpm-pin token naming a keyslot and a lockout token, which anchors the new seal; a TPM clear without a lockout token; a re-enrollment outside the TPM shape, or with neither a tpm-pin token naming a keyslot nor a lockout token, since it would find nothing stale |

    A FIDO2 protector is a fido2 token naming a keyslot: an orphan opens
    nothing. When the operation's own detail also applies, root sends
    that one, not `00`.

    Otherwise root builds the first description from the baseline: the
    proof's first step, the choose step for a removal, or tag 21's
    identify step, awaiting approval as a login disclosure does.
    Consent's `Protected` holds the baseline's protected
    volume:
    `refusal` gives the detail, `first` the description, and `admits`
    is the worker's check that root's description is that one. The
    worker repeats it as its first `10`, before any token I/O.

    Root admits each later step as a disk proof's
    (`Request::admit_protector_step`):

    - by the tag's successor rule;
    - a disk key's fingerprint must name a FIDO2 protector of the
      baseline, for a removal one other than the chosen token (the
      worker ends with `04` detail `01` otherwise), with retries of one
      nonzero byte, and a removal's list must be the baseline's
      protectors in order;
    - a recovery-key step only where the baseline has the marker;
    - for an addition's new key, what `admit_upgrade_step` admits of a
      new key, its fingerprint no FIDO2 protector's.

    A choose step's `1c` must hold exactly one ASCII digit naming a
    removable token (`Removal::entry`). Root parses it, forwards it to
    the worker as a one-byte `16` frame, and requires it as the next
    step's chosen position (`admit_protector_step`'s `chosen`); the
    compositor and the worker check the same. Anything
    else is a protocol violation that ends the generation, since the
    compositor's field admits nothing else. A recovery-key step's `1c`
    is a disk proof's.

    After the last step's acknowledgement comes the commit round, in
    which the worker writes (`td-install/DESIGN.md`, "Storage operation
    worker"). The outcome rules after `13` are the selector update's.
    The ceilings are fixed at the selection:

    | Operation | Ceiling | Split, in seconds |
    | --- | --- | --- |
    | Addition | 360 | proof 120, the new key's ceremony 120, writes 120 |
    | Removal | 360 | the choose step's reading 120, proof 120, writes 120 |
    | Recovery-key removal | 360 | the disclosure's reading 120, proof 120, writes 120 |
    | Each request | 240 | proof 120, writes 120 |

    The writes run behind the worker's commit margin, as for the
    selector update, and `LOGIN_LONGEST` (480) remains the largest
    operation. As for a disk proof, a stop closes the worker's channel
    and kills it only after `GRACE`. Its proof's keyslot test holds a
    header copy.

    **Kinds.** An end carries the worker's `15` kind, from the storage
    worker's table in `td-install/DESIGN.md` for its own, or root's:
    `80` cancelled, `86` above, `87` an upgrade without an enrolled
    login state, and `08` and `10` as for a login operation. Root admits
    an upgrade's and a cancellation's worker kinds only where they
    stand: the reads' while root's description awaits the worker's first
    `10`, a new key's while a key step is current before the commit, and
    `0e` and `28` after it; any other ends the operation as `10`.
    Protector management's kinds stand where a disk proof's do: `20`
    before the commit and a definite `28` anywhere; the proof's `01` to
    `07`, `25` and `26` from its first presented step to the commit,
    never at a choose step; a removal's `04` detail `01` there too; a
    new key's `11` while its step is current; and `0e` after the
    commit. The compositor accepts exactly the kinds each selection can
    produce where it stands, as for a login operation, and anything
    else ends the generation.

    **The login state.** The `9a` answer gains one byte after the
    admission byte: `01` when root read the protected marker for this
    answer, or could not read it, and `00` when it is absent. The
    compositor offers the disk-proof choices only while the last answer
    reads `01`; root decides from its own read at the operation's start,
    so the byte is a display choice and authorizes nothing. A live boot
    answers `00`, having no installed volume, and a compositor built
    without disk proofs ignores the byte. Both peers ship it
    atomically, still `TDLA003`, with the disk proofs.

    Until the protected tier's activation a production build answers
    every `20` with `a0 00` before starting anything
    (`storage::OPERATIONS`, false there as `login::WRITES` was before
    activation), so nothing in
    production starts the storage worker; test builds set it, so host
    fixtures drive every implemented operation.

TOKEN-LOGIN.md, "Placement", owns the rule that only physical input starts
a login operation.

### Login-key operation supervision

`login.rs` is root's side of the worker's frames (`td-secret/DESIGN.md`,
"Login-key worker"). It owns one fixed `/bin/td-secret login-operation
--uid 1000` child, launched as the token workers are (empty environment,
`/` cwd, null stdout and stderr, a private stdin socketpair, the
authority's process group), over their nonblocking framed endpoint and
its five-second partial-frame deadline. It generates the operation's
nonce and accepts no caller-selected executable, path, account or
argument. The paired requests are:

| Request | Response |
| --- | --- |
| `1a` | `9a`, then the state: `00` unenrolled; `01`, a slot count of 1 to 8 and that many four-byte fingerprints in canonical slot order; or `02` and the cause `0a`, `0b` or `0c`, TOKEN-LOGIN.md's failure kinds, or `0d`, an unenrolled protected machine; then a length byte of 1 to 32 and the primary username, a length byte of 0 to 63 and the hostname, the revocation byte, `00` to `03`, the admission byte, `00` or `01`, and the protected byte, `00` or `01` (amendments 1, 7, 9 and 10) |
| `1b 07` unlock; `1b 08 01` or `1b 08 02` one- or two-key first enrollment; `1b 09` addition; `1b 0a N` and N slots, each a position and a four-byte fingerprint, positions strictly increasing within 1 to 8 | `9b 01` and the 32-byte nonce: started |
| `1c`, one length byte, the current step's canonical description, then the secret: 1 to 63 printable ASCII bytes, a PIN step's at least 4 (amendment 10's secrets below) | `9c 00` PIN queued; `9c 01` the operation had already ended, or root's deadline has passed, which ends it as TIMEOUT: the PIN is dropped |

Amendment 10 extends these rows: `1b 0b P` and an enrollment, addition
or removal selects a login operation authorized by a disk proof, with
the `9b` answers; `20` and an operation byte selects a storage
operation, answered `a0`; a recovery-key step's `1c` carries the 48
digits; and a choose step's `1c` carries one digit. So `1c` decodes 1
to 63 printable ASCII bytes, and the supervisor holds them to the
current step's profile: shorter than four bytes on a PIN step ends the
generation, as a malformed `1c` does. A `1c` for an operation that has
already ended is dropped first, as any secret for it is.

`1a` needs completed preparation, or it ends the generation, but neither
needs nor takes the operation slot. The compositor admits only an answer
of exactly that shape, with a username under `primary_account`'s rules
and a hostname empty or under `Hostname::parse`'s; anything else, a
revocation byte past `03`, an admission byte past `01` or a `01` in any
answer but the generation's first included, is a protocol violation
that ends the paired generation.

`1b` needs completed preparation and an empty operation slot, as `12`
does, or it ends the generation. The login operation then holds the
single slot until its terminal status is polled: no unlock, enrollment,
write, installation, inspection or second login begins beside it, and it
begins beside none of them. Poll `11` answers:

- `91 0b`: waiting for the worker's baseline, with no description yet;
- `91 03`, `91 04` or `91 05` and the current description: the worker at
  work, a presentation required, a commit required;
- `91 0c` and the description: the presented PIN step waits for `1c`;
- `91 06` and the final description: the worker sent `14` and root
  observed its successful exit;
- `91 0d KIND DETAIL`, then the current description if one exists: the
  operation ended and wrote nothing;
- `91 0e KIND DETAIL` and the description: uncertain (amendment 2).

KIND is the worker's failure kind with its detail byte, zero when the
kind has none, or root's own: `08` TIMEOUT for root's deadline or an
expired acknowledgement window; `09` NO RECORD when an unlock, addition
or removal meets an unenrolled baseline; `10` INTERNAL for a malformed,
unexpected or out-of-order frame, a stale acknowledgement or PIN, a lost
channel or a failed exit; and six kinds the worker never sends, `80`
cancelled, `81` an addition to a record that already holds eight keys,
`82` a first enrollment over an enrolled record, `83` removal slots
that are not the record's, and on a protected machine (amendment 9; the
marker and `/run/td-admit` read at the operation's start, a read
failure counting as present) `84` a first enrollment, which needs the
disk proof this build does not offer, and `85` a removal of every key.
A terminal status is delivered once and retires the operation. `15` with
the operation's nonce cancels it as it does a secret operation (`95 00`,
or `95 01` completed, `95 02` already ended); a stale acknowledgement or
PIN, as for secret operations, also ends the generation.

Root reads the baseline (`18`) first, and the baseline, not the request,
fixes the counts. An unlock, addition or removal against an unenrolled
baseline, an enrollment against an enrolled one, an addition at eight
keys, which consent cannot encode, and a removal set `begin_login`
refuses each end before root sends a description, so the worker reaches
no presentation or token I/O. Otherwise root sends `begin_login`'s first
step and requires the worker's first `10` to repeat it exactly; it admits
each later `10` with `admit_login_step` against the baseline, taking a
prove step's fingerprint as the created credential and keeping it through
repeat and probe. A `12` is accepted only after a step admitted `Last`
and only for that exact description, and `14` only after root's `13`.
Any other frame, a malformed baseline or failure frame, a second
baseline, a frame while root waits for the compositor, a frame before
root has written a PIN it accepted, an UNCERTAIN failure before a
write's `13` or in an unlock, or any byte after `14` included, ends the operation as INTERNAL;
the worker's typed `15` ends it with its kind at any point before `14`.
Success needs `14`, then the worker's successful exit and the clean end
of its channel. The end may lag the exit. Another process may hold a
copy of the worker's side: a descendant of the worker, or, in a
multi-threaded host such as the test harness, a process a sibling
thread forked while root still held that side, until it execs. So after
a successful exit root waits up to one second (`GRACE`) for the end. A
channel still open then ends the operation as INTERNAL. Root answers
the compositor's `13` and `14` with `11` and `13` as for secret
operations, within three seconds of the invitation against the
worker's five. A disclosure step (TOKEN-LOGIN.md, "Enrollment, addition
and removal") is the exception: root waits for the compositor's `13`, and the
worker for root's `11`, until the operation's deadline, since no token
I/O is open while the person reads and approves. A disclosure
step's `13` that arrives at or after root's deadline ends the operation
as TIMEOUT, and the generation continues, as a late `1c` does; one for
an operation that has already ended is answered and dropped, as such a
`1c` is. Both are defence in depth: the compositor's attempt lifetime is
the same ceiling and counts from before root's `1b` started, so it
normally ends first, cancelling with `15` and showing TIMED OUT. Root
reads the clock once per receipt, so one that crosses the deadline while
root handles it is either acknowledged or TIMEOUT, never a stale
acknowledgement. After a
PIN step's `11`, root sends one `16`
frame from the `1c` that names that step. The PIN stays in a clearing
owner from decoding to the queued frame; root zeroes the received
request and the written frame and never formats it, `Debug` included.
The shared channel reads every request into a buffer it zeroes when the
receive fails, partway or after the whole frame, so a refused `1c` leaves
no PIN behind either. A `1c` that arrives at or after root's deadline is
answered `9c 01`: the operation ends as TIMEOUT and the generation
continues, since a person may submit just after root's last poll.

A cancel, and every refusal or violation, kills and reaps the worker and
runs no `lock-session`: a login operation releases nothing, so nothing
relocks and an application-store release is untouched. Generation
teardown reaps a live login worker before its own cleanup, as it does
every worker. Root's deadline is the selected operation's ceiling,
amendment 6, fixed when it spawns the worker; waiting for a PIN spends
that deadline, not the acknowledgement window. The first poll that finds
the deadline passed makes one last look. It first zeroes and discards
every frame root still has queued, a PIN included, so nothing more
reaches the worker; it then reads what the worker has already written,
without blocking, and checks once for the worker's exit. Only a `14`,
successful exit and clean end all seen by then complete the operation,
and a worker's typed `15` seen then keeps its kind; anything else,
including a malformed frame or an expired frame window in that look,
ends it as TIMEOUT, uncertain after a write's `13`.
The worker starts a commit round only with five seconds of its own
deadline left and refuses a late acknowledgement, which makes a late
`14` unlikely but cannot exclude one.

Every production build starts the worker for each `1b`: an enrollment, addition or
removal as the `K` screen selects it, and an unlock, which ends as NO
RECORD while no record exists and which the production compositor sends
only from its lock surface while the state is enrolled. `9b 00`, the
refusal before activation, is gone with `login::WRITES`; the compositor
takes any `9b` but `9b 01` and a nonce as a protocol violation. Only
this supervisor's `91 06` for an unlock's committed last step leaves the
lock surface.

Host tests drive the controller and the paired Session against scripted
exec children playing the worker's frames: each operation's exact step
sequence, the PIN relay, success only with `14` and a successful exit,
each refusal from the baseline with the worker killed before any step,
uncertainty after a write's `13` for a typed failure, a lost channel, a
failed exit, root's deadline and a cancel, an unlock's failure after `13`
staying a failure, malformed and out-of-order frames, stale
acknowledgements and PINs, the slot, teardown and production's
admission of every operation to its worker; approval awaited on exactly the
disclosure steps, a disclosure's receipt after ten seconds still
proceeding, the ceilings with and without the reading allowance and
their narrowing at the first step, a receipt judged at one reading of
the clock, and the defensive late receipt ending as TIMEOUT through the
Session with the generation going on. The ignored root fixture
`session::tests::root_login_supervision_meets_the_production_worker`,
native-secret's `supervise-login` authority case, runs the production
worker through the real Session in the disposable root VM: a missing
login directory's typed refusal before any baseline, NO RECORD from an
unenrolled baseline for an unlock and an addition, and a one-key
enrollment whose first step reaches the worker, which refuses it as
VERSION since the guest has no `/run/td-volume` and so no retained
deployment's marker reads. No token takes part; the worker's own guests
cover token I/O with simulated root acknowledgements. The same case
reads `1a` between those operations: the missing directory's damage,
unenrolled once it exists, and a record name the production
`inspect-login` helper reads as a damaged record, held by the cache
until the next operation ends.

Request `1a`'s host tests (`tests/login_status.rs`, and the paired
Session's in `tests/session.rs`) run the predicate over a temporary root
owned by the test and play the helper with child fixtures: an unenrolled
or damaged directory that never runs it, a missing, failing, malformed,
oversized and two-second-stalled helper, each unreadable, one and eight
keys and a damaged record with their exact `9a` bytes, the cache and its
refresh after a login operation's end, the helper's pause while
unreadable, the live boot, every hostname rule and the username rule;
and through the Session, `1a` refused before preparation, answered beside
a login operation without its slot, and refreshed only by a login
operation's end or request 19.

Request 19's host tests (`tests/session.rs`, `tests/deployment.rs`) drive
a real admitted intake over a deployment directory whose archive the
test builds with `login_tier.rs`'s fixtures, not the system recipe's
(whose marker a recipe test pins): a marker-less
deployment, one whose marker lists another version, and one listing the
record's, each under an unenrolled machine (always selectable), an
enrolled record of version 1 or 2, and a damaged record, a damaged
directory and an unreadable helper (any marker selectable); a refusal's
exact `99 01`, no description, no operation, the requester's completion
byte `00` and nothing left to select; the cache refreshed by the read;
a deployment whose marker admits the record, refused with `99 01` when
its read's budget is spent and admitted with it unspent, through the
selected update's `give_up` field, which production sets only from
`MARKER_GIVE_UP`, whose two seconds beside the helper's keep the
request inside the receive; and the marker read afresh through the
held directory, never a link, a FIFO, another owner's file or one past
its bound.

## Time settings through the protected settings intake

`td-time` shares the existing hostname intake, greeting, pidfd-bound sender,
queue and backoff. The length byte now admits at most 79 payload bytes.
Ordinary hostname requests retain their grammar. A `time ` prefix selects
only the bounded canonical codec in `td-time/src/request.rs`: exact UTC,
a timezone identifier, or automatic on/off. Both admission and selection
require the distinct `manage-time` principal grant. Selection checks the
owner's grant before consuming the queued request. The H attention row
reviews either kind; there is no new public root execution endpoint.

Tag 39 carries a requester u32 equal to the owner and one length-prefixed
canonical setting. It stays below the existing description bound and awaits
ordinary Enter approval. No request can change clocks before both matching
presentation and commit. Commitment is consumed first, clears the common
backoff, and starts only `/bin/td-time apply ACTION VALUE`, with a cleared
environment, cwd `/`, null stdin and a bounded stdout pipe. Inspection owns
its ten-second monotonic deadline and teardown. Helper failure or a lost
receipt never retries the change. The system-clock and RTC outcomes remain
separate in `td-time status`; `td-time/DESIGN.md` owns persistence and sync.
The static image table grants the primary owner `manage-time` after its
three existing operations. The public client is `td-authd time ACTION VALUE`.

## Extra volumes through the protected settings intake

A `volume ` prefix on the same intake selects the bounded canonical
codec in `td-disks/src/setting.rs`: `add NAME UUID btrfs|ext4
data|exec` or `remove NAME`, a name of 1–16 bytes of `[a-z0-9-]` and a
lowercase non-nil UUID, so the longest request fits the 79-byte payload.
Admission and selection require the distinct `manage-volumes` grant for
the owner and the requester, as `manage-time` does; there is no saved
value to compare, and H reviews it beside hostname and time changes.

Tag 42 carries a requester u32 equal to the owner and one length-prefixed
canonical change. Its description shows the name and UUID as argument
rows and states the filesystem kind, that the volume mounts under `/mnt`
at every boot (or no longer does), whether programs on it may run, that
setuid bits and device nodes are ignored, that files keep their on-disk
owners and that any disk carrying the UUID mounts; a remove states that
a busy volume is refused. Commitment is consumed first, clears the
common backoff, and starts only `/bin/td-disks apply add|remove ...` with the change's
own words, under the same cleared environment and bounded stdout as the
time helper but a sixty-second Inspection deadline. The helper answers
within forty-five seconds: with success once the change is saved, also
while a large filesystem still mounts, which then goes on by itself. It
starts nothing after that time, so a helper ended by the deadline changed
nothing. A failed or timed-out helper never retries;
`td-disks/DESIGN.md` owns the table, the recheck against attached
devices and the mount. The
attention screen's lifetime still runs from selection, so a review that
took most of it can end before the helper does: the change completes,
but its completion notice may not be shown, and `td-disks status` says
what happened. The static image table grants
the primary owner `manage-volumes`. The public client is `td-authd
volume add|remove ...`, which `td-disks add` and `remove` run.

## Raw disk writes through the protected settings intake

`disk-write ID` on the same intake asks for the one raw write of a
removable disk that a root child of `media-serve` holds ready under that
ID, 32 lowercase hexadecimal digits (`td-disks/DESIGN.md`, "Raw
writing"). It needs the distinct `replace-media` grant for the owner and
the requester. The requester says nothing else: at selection root reads
`/run/td-disks/writes/write-ID`, a regular file of root's with mode 0600
that is opened with `O_NOFOLLOW | O_NONBLOCK`, and refuses if it is
absent, malformed or names another ID, or if the directory is not root's
with mode exactly 0700. The record's one canonical line is
`setting::Write` in `td-disks/src/setting.rs`, at most 1024 bytes.

Tag 48 carries a requester u32 equal to the owner, the 16-byte ID, the
disk's sequence number and size as u64s, its name, its model and serial
number as the labels tag 6 uses, and what is on it, at most 64 bytes of
`[A-Za-z0-9 ._;-]` that root composed: at most 236 bytes in all. Model and
serial number are the disk's own bytes and go through the label rule:
controls and spaces are escaped, and what is too long is cut and marked.
The prompt shows every field but the ID and the sequence number, and that
all data on the disk will be lost.

Commitment is consumed first, clears the common backoff and starts only
`/bin/td-disks approve-write ID` under a fifteen-second Inspection
deadline. It hands the approval to the waiting child, which compares the
disk's sequence number and answers before it writes; success is that
answer. The write itself runs on under `media-serve` with no deadline
here, and its command tells its end. The public client is `td-authd
disk-write ID`, which `td-disks write` runs.

Power helper failures report launch errors, monotonic deadline expiry, or
helper failure/disconnection on the authority's diagnostic stream. Wall-clock
correction does not alter that two-second Instant deadline. A timeout leaves
the power outcome unknown; it is not evidence that the request was rejected.

## Initial remote-administrator enrollment

The settings intake also accepts `admin-key BLOB`, exactly one canonical
68-character Ed25519 SSH blob. The `enroll-admin-key` elevation-table
operation, granted to the primary account, selects consent tag 40 carrying
requester UID and that blob. H presents the full key and explicitly states
that it can install configured signed releases or build trusted main, and
reboot without further physical approval. The ordinary fresh, presented Enter confirmation, cancellation,
requester liveness, backoff and immutable-description rules apply.

After commit the fixed bounded helper is `/bin/td-admin accept-key BLOB`.
It requires root, validates the key with installed ssh-keygen, and creates
the root-owned key file only if none exists. No key can be replaced through
this intake. This is a separate authorization from `deploy-publish`; the
remote policy, private build identity and durable job service are specified
in `td-update/ADMIN.md`. Tag 40 does not authorize a credential-store or
disk-protector operation.

## Local admin updates

The settings intake also accepts `admin-update WORDS`, where WORDS is
exactly `update`, `update --no-reboot`, `update-from-source` or
`update-from-source --no-reboot`, the four requests `td-admin` sends from
an account that cannot reach its control socket (`td-update/ADMIN.md`,
"Local consent"). The distinct `admin-update` elevation-table operation, granted
to the primary account, is required at admission and selection as
for `manage-time`. There is no saved value to compare.

Tag 46 carries a requester u32 equal to the owner, then a flag byte that
is `1` for a trusted-main source build and `0` for a signed release, then
a flag byte that is `1` when it restarts; any other flag value refuses.
Tags 44 and 45 and paired request 2d are reserved. H presents
which update it is, the requester, that main or the release is chosen
when the job runs, and whether it restarts after installing. The
ordinary fresh, presented Enter confirmation, cancellation, requester
liveness, backoff and immutable-description rules apply.

Commitment is consumed first, clears the common backoff, and starts only
`/bin/td-admin submit` with the four words' canonical form for those two
flags, through Inspection with its cleared environment, cwd `/`, null
stdin and bounded stdout, under a fifteen-second deadline that contains
the client's own two-second send and ten-second answer bounds. The
helper prints nothing and succeeds only when the admin service answers
with a queued job of exactly that kind and reboot choice, normally the
one it just started; the job's own outcome is the service's. A failed or
timed-out helper never retries, and its failure does not prove the
service started nothing. Tag 46 authorizes no
other admin verb, no key or publisher change, and no credential-store or
disk-protector operation.

The same `admin-update` grant also admits request `2e 00`, the
attention menu's `U`, which starts the same helper with
`update-from-source --no-reboot` and no tag, prompt or backoff
("Elevation operations", "Requests").

## Root helpers' stderr

Root's log is its own stderr, which the `[wayland]` unit keeps in
`/var/log/svc/wayland.log` (td-svc/DESIGN.md §8). Three root workers
inherit it, as their sections say ("authority stderr"): td-update's
apply operation, td-boot's rollback and td-install's serve, whose
progress is root's own account. Every other helper's stderr is null, or
a tail: a private socketpair whose nonblocking root end keeps the
helper's last 512 bytes (`stderr_tail.rs`).

Root gives a tail to the fixed root helpers whose failure it reports,
and quotes it there as `, saying "..."`, the last line as printable
ASCII, a quotation mark as `?`: the session-reservation validator, the
application admission check, both `lock-session` cleanups (the
generation's and a cancelled unlock's), every `umount` run,
and, through the bounded inspection launcher, the power request, the
revocation's `console-login-state` and its `td-svc` clients. td-app's
cache operations and td-software's requests give their last line
unquoted, as the refusal's reason, a quotation mark kept. The final
Firefox driver check uses the fixed reason above instead. A last line
that is Rust's panic note says only that it panicked, since the message
above it may quote what the process held. The launcher's other helpers
keep a tail that no text quotes yet, since root reports their outcome
as a state or their own printed result: store and login inspection,
`td-svc status`, `suspend-system`, `td-admin accept-key`, `td-admin
accept-publisher`, `td-admin submit`, `td-time apply`, `td-disks apply`,
`td-disks approve-write`.
The notebook's two processes have their own
rule ("Notebook token descriptions").

Root drains a tail on every poll or wait step of its helper, `umount`'s
wait without a deadline included, so no helper blocks on a full channel.
A holder that drops a running helper kills it first, so the helper
cannot write into the closed channel; the inspection launcher's drop
then only tries to reap it, so as not to wedge on a helper the kernel
cannot kill. td-software's runs are the exception: a run dropped while
its child still runs leaves it to its own bound, as before. Null
stderr is kept by the terminal launches, the programs the person runs;
`0d`'s `td-svc start`, whose exit status root logs; the portal mapping
helper, which only waits on its endpoint; and the token (`unlock.rs`),
login-key and storage workers, whose framed endpoint carries their
failure. A helper that prints its usage after a refusal (td-firstboot)
has the usage's last line quoted, not the refusal: an operator runs the
check by hand to read the whole of it.

## Notebook token descriptions

Consent tag 41 describes a private notebook token exchange. After the
common nonce and owner it carries method, action, purpose, role and step bytes,
then two SHA-256 digests: the complete admitted notebook operation and the
exact service token request. Actions 1 and 2 create without or with a
backup, 3 unlocks, 4 imports, 5 adds a key, and 6 replaces keys. Purposes
are td-secret/PORTABLE.md's lifecycle purposes (1, 2, 3, 5–9); the codec
rejects mismatched action/purpose pairs. Roles are primary 1 and backup 2.
Methods are enrollment 0x30 and assertion 0x31, and for a key of this
computer's TPM (td-secret/PORTABLE.md, "This computer's TPM as a key")
sealing 0x32, for enrollment purposes only, and unsealing 0x33.
Enrollment purposes also permit assertion or unsealing, for the
lifecycle’s independent repeatability proof. Step zero requires the
window's explicit approval; assertion or unsealing step 1, creation step
2 and proof step 3, or sealing step 2 take the PIN the window sends. All
immutable arguments must remain identical between steps, and no step
repeats or skips. A computer method's step zero is the binding root
acknowledges itself, with no prompt: its PIN step is the window's one
question and the person's approval. The description renders a sealing's
key as THIS COMPUTER'S TPM and an unsealing's as A COMPUTER'S TPM, since
an imported copy's slot may be another's, and its PIN lines name
neither a touch nor a credential: CHOOSE A PIN FOR THIS COMPUTER'S TPM,
ENTER THE NEW PIN AGAIN for the repeat, ENTER THIS COMPUTER'S NOTEBOOK
PIN otherwise.

The description binds the notebook, the operation, key role, and whether
it authorizes with an existing key or enrolls a new one; the attention
screen renders none, and the window words each step from its purpose,
role and step (td-pass/DESIGN.md, "Trusted td backend"). The digests bind
the operation without rendering notebook content. They are not
authentication. Only root's admitted notebook operation may create this
description or supply its token result. No public listener or standalone
fallback supplies notebook credentials.

The paired session's request 28, the compositor's launcher entry, opens
the notebook, replying `a8 00` or `a8 01`; the attention screen has no
notebook request. Request 28 takes no slot, so it opens a window beside
another operation, and it polls the bridge first, so a window that has
just closed is not taken for an open one. It answers `a8 01` before the
session is prepared, during cleanup or a pending suspend, and while a
failed revocation restarts the machine. With a window already open it
starts nothing and answers `a8 00`. A start root cannot make answers
`a8 01`, and root logs its own reason, as `notebook not opened: REASON`.

The window's hardware operation (actions 1 to 6) waits for the token
slot: no attention operation, inspection, cleanup, pending suspend,
or restarting revocation. Its ten-minute ceiling runs from root's
receipt of the request, the wait included; one that waits it out is
dropped, and the window answered `01` and td-secret's words for an
expired step, without the service seeing it. When it takes the slot, each token request the service makes starts
root's worker. Physical attention outranks it: an attention
operation, once admitted, takes the slot from a running step, which
fails as superseded, and a failed revocation's reboot waits for the
operation, at most its ceiling. Each presentation the worker sends
becomes a prompt to the window, `7d`, a fresh u64 prompt number, the
step's purpose, role and step, whether it is this computer's TPM (`00`
or `01`), and a flag with the first four bytes of the named credential's
SHA-256 when the request names one. The window
answers `7c`, the number, and `00` to proceed, `01` and a PIN field, or
`02` to decline, naming no prompt (zero) or the one shown; a decline
naming another is dropped. Root acknowledges step zero's presentation
on proceed, and a PIN step's when it sends the prompt, since the prompt
is that step's presentation; it gives the worker the PIN only within a
PIN's profile (four to 63 printable ASCII bytes) and declines one
outside it; the worker holds a computer step's PIN to the device PIN's
six. The window's request names each key's kind: creation `2`, the
backup flag, the primary's kind and the backup's (`00` without one),
addition `9` and its kind, replacement `10`, its kind, then the revoked
keys. An answer naming another prompt is dropped, its PIN
cleared; one naming the current prompt but another kind of step ends
the bridge.

A step's verified result goes to the service. Anything else declines the
operation with a code root relays unread as `3f CODE`
(td-secret/PORTABLE.md, "Private td notebook service"): the worker's
`45` refusal code, the window's decline, a PIN outside its profile, the
step's 120-second deadline or the operation's ceiling (both as expired),
a worker that ended without a reason, or a slot-taking attention
request, before which root reaps the running step. The step deadline
runs from the worker's start; the worker's own lifetime is 130 seconds
and the service waits 150 for each token request, so root's answer
always arrives first. Once declined, the operation's later token
requests are refused with the same code without starting a worker. The
service's final reply goes to the window and ends the operation; the
window and service stay. A decline while the operation still waits for
the slot drops it and answers the window `01` and `cancelled`; the
service never sees it.

Each process's stderr is a nonblocking socketpair whose root end keeps
its last 512 bytes, drained on every poll and every ceremony advance.
When a poll finds the bridge failed, root drains both and waits for an
exit status: up to 250 ms in all once either process has closed its
stderr, 20 ms otherwise, since the vault service never exits by itself
while root holds its endpoint. The window's successful exit is the
person closing it and says nothing more. Otherwise root writes one line
to its own stderr, which the `[wayland]` unit keeps in
`/var/log/svc/wayland.log`: root's reason, then each process's exit
status and, quoted as its own words, its last line of stderr as
printable ASCII, a quotation mark included as `?` so that the line
cannot close root's quotation. A process's first panic ends with Rust's
backtrace note, and root then says only that it panicked: the message
above it may quote what the process held. A later panic in another
thread prints no note; td-secret aborts on its first, and both programs'
lints deny panicking code. td-pass and td-secret put no password, PIN or
token in their failure texts. The process's words never reach the
attention screen: they are the human account's, and the screen is the
trusted path. During a hardware operation a process that exits
unsuccessfully is logged the same way; a token's ordinary refusal is
the window's to show and is not logged. A lock, suspend or the
generation's close drops the bridge without a line; the vault
heartbeat's expiry is logged like a failed poll.

The fixed human GUI command is
`td-login exec-as PRIMARY -- /bin/td-authd notebook-ui 1000`; the checked
helper sets only the fixed Wayland endpoint and the session's runtime
directory, `/run/user/1000`, and execs `/bin/td-pass --trusted`: exec-as
passes on neither, and td-pass draws its frames only onto a memory
filesystem, tmpfs or ramfs, which that directory lies on as part of
`/run`. The service command is `td-login exec-service-as tdv1000 --
/bin/td-secret notebook-service --uid 1000`. Account validation remains
root-side. Both channels are root-created unnamed socketpairs.

Request 2b revokes the notebook without taking the operation slot and
replies ab only after stopping its processes. Every physical screen-lock
path queues this revocation independently of the bounded launch queue;
the authority worker sends it before handling further queued work.
Repeated lock events coalesce. A failed exchange ends the paired session.
An active notebook operation is cancelled; other operations are untouched.

One immutable GUI request waits for the token slot before root sends it
to the service. Root hashes it and retains its action across every token
exchange, each additionally bound to the service's exact request. Root's
nonblocking worker supervisor checks every presentation transition and PIN
receipt, bounds each frame, and accepts a result or a `45` refusal only
after a successful worker exit and clean EOF. Failure, cancellation or
unexpected bytes clear the result and stop/reap the worker. No new step
starts until the old worker is gone. The overall notebook operation has a
ten-minute deadline from root's receipt; each token step has root's
120-second deadline.

Only the pinned window may browse, edit, import/export or set bindings.
It cannot submit the service's credential-only tag 12 or token replies.
A separate admitted mail capability is required for tag 12; the browsing
channel is never its substitute. Root sends idle heartbeats, ends the
window on an expired vault, and destroys the GUI and service on session
teardown or before suspend. No descriptor survives to the next generation.
Root gives the trusted notebook the compositor's dedicated
`wayland-protected` display. Its lifetime withholds remote desktop
frames, input and selection transfers before its first surface can map.


The paired session also owns `/run/td-authd/1000/notebook-mail`, a mode-0600
socket assigned to portal UID/GID 991 under checked root-controlled parents.
Only a peer with that UID is admitted using the existing SO_PEERCRED wrapper.
The portal is responsible for broker-authenticated mail application identity.
A connection carries one tag-1 request containing the exact account, configured
server URL and username, with an 8192-byte frame ceiling and one five-second
deadline. At most sixteen connections and sixteen distinct pending tuples
are retained. Root serializes admitted requests as service tag 12, only while
the service is unlocked and idle. Its reply returns only to that connection;
no GUI reply path carries it. Busy, locked and absent bindings release nothing.

Root's synthetic GUI tag 15 lists pending tuples. Successful tag-14 binding
and successful credential release dismiss the tuple. Pending metadata may
survive a notebook lock in the same generation; live connections do not.
Session teardown removes the socket only if its device/inode still match.
The mail endpoint never accepts browsing, binding or hardware operations.

The GUI's local tag-11 lock also revokes the mail intake immediately when
consumed. Root clears buffered replies and discards a still-pending service
credential result before queuing the vault lock; it never publishes that
result while waiting for the lock acknowledgement.

## Explicit update publisher replacement

The settings intake accepts `publisher SHA256`, a 64-character lowercase
hexadecimal public-root document fingerprint. Its distinct `replace-publisher`
principal grant is appended to the desktop elevation table. Consent tag 43
carries requester UID and exactly that fingerprint; the requester must equal
the owner. H presents the full fingerprint, future-release grant, reset of
update-version history, unchanged endpoint/profile, and that no image is
installed. It requires the existing fresh presentation and Enter commitment,
requester liveness and backoff. Cancellation launches nothing.

Commit consumes approval and clears backoff before invoking only
`/bin/td-admin accept-publisher SHA256` through Inspection, with its cleared
environment, fixed cwd and a 30-second deadline. The helper independently binds
the staged candidate to the approved hash and atomically recovers policy
publication as specified in `td-update/ADMIN.md`. It can establish a new root
without the previous key, but cannot change an SSH administrator key or any
hardware protector. SSH requests cannot reach this operation.

The existing deployment intake also accepts an explicitly selected downloaded
deployment through `td-update trust-image DIRECTORY SHA256`. Its tag 5,
principal grant and pinned-source checks are unchanged; neither admission nor
approval asserts that the requester built the image. The exact manifest digest
and root helper's payload checks establish which bytes are approved.
