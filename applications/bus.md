# The td-busd D-Bus broker

One part of `APPLICATIONS.md`, which holds the model, premises and
trust boundary and lists every part; read it first.

One **session** bus at `/run/td-bus/1000/bus`, owned by the reserved
broker UID/GID 992 (`tdb1000`). Firstboot creates `/run/td-bus` as
root-owned 0755 and its `1000` child as broker-owned 0755 after durable
identity enrollment. The socket is 0666; the listener admits only kernel
UID 0 (portal supervision), UID 991 (dedicated portal), UID 1000
(current human and jail clients), and application UIDs in the immutable
deployment policy before connection quota reservation or authentication.
Other reserved service UIDs and applications absent from that deployment
remain refused. Refusals allocate no connection worker and share the
existing first-and-every-64 log sampling. The public socket does not
promise availability against local connection floods. `run-session`
requires UID 992 and checks every directory's owner and type; it cannot
create a missing runtime. The `td-bus` directories require exact mode
0755. Root and `/run` must be traversable, without special mode bits or
group/other writers; a read-only 0555 root remains valid. Firstboot
repairs only a root-owned creation interrupted before ownership
publication; a broker-owned child with altered permissions is refused.
This profile is fixed to the stock human owner 1000. Generic `run
--socket PATH` retains its private 0600 host/test endpoint and never
widens a caller's parent. The stock jail binds the protected host
endpoint at its own `/run/user/1000/bus`; clients inside keep their
existing bus address. There is no system bus: nothing on td speaks one,
and the first thing that wants one is a design review rather than a
config file.

**Deployment application identity.** `run-session` loads
`/etc/td-bus-applications.tsv` and the workload account ledger,
`/var/lib/td/accounts.tsv` (td-authd/DESIGN.md, "Workload account
ledger"), before binding. The image generates the declarations, a regular
root-owned 0444 file, from the shipped applications, with exact `own`
grants from each package's permission declaration; it carries no uid.
The broker pins `/etc`, refuses links, other writers, non-regular or
multiply-linked files, and reads at most 64 KiB plus one overflow byte.
The canonical ASCII format is a `td-bus-applications-v2<TAB>1000` header
followed by name-sorted rows of `application<TAB>class<TAB>comma-separated
sorted owned names`, class `service` (the application runs as its own
account, the ledger's application row of its name). `personal` is
refused. Rows have unique application names; limits are 256 applications
and 32 owned names each. A service application whose name the ledger
does not hold is declared but inactive. The broker reads the ledger
again when a peer's uid in the application range, or a declared
application, has no row and the file changed since its last read, and
keeps the fresh ledger only when it extends the one it holds; a ledger
it cannot read at start admits no application until it changes
(td-authd/DESIGN.md, "Workload account ledger"). Stock names use the
intersection of the principal and launcher grammars defined in
`applications/packages.md`. Reserved broker/portal names are never
grants. Multiple reviewed applications may receive the same owned-name
grant; ownership arbitration remains the broker's ordinary queue, and
the grant includes permission to address the current holder.

The stock registry accepts only installed names with exactly those
grants in sorted order and an empty service-activation list. td-jail
emits the sorted names from its parsed permission policy. An application UID may
register only its own name. Before it enters a jail, a positively proved
unconfined application process becomes `Launcher`: it may register but
cannot own names, address peers or portals, activate portal services,
learn host PIDs, or obtain a jailed `td.AppId`. Proven jailed lineage must
agree with its kernel UID's name and grants; disagreement fails closed.
`Unknown` lineage stays denied. UID mapping for EXTERNAL claims never
selects this role. Generic host/test brokers retain their
caller-supplied registry.

Application identities and private state are active. The stock registry
requires the ledger UID assigned to the name, including mail and news.
Root's trusted portal connection cannot register an app either. The
declarations are rebuilt for the selected deployment; the workload
account ledger and the persistent UID reservations also retain removed
applications' rows and do not grant them access to a deployment that
does not declare them.

`td-busd` also **absorbs `xdg-dbus-proxy`**. Upstream starts a filtering
proxy per sandbox and bind-mounts the proxied socket; td bind-mounts the
real broker socket into every jail and the broker enforces per-connection
policy itself. One process, one socket, no per-app proxy to supervise,
and the policy input is the same file upstream's proxy reads.

## Auth

```
C: \0AUTH EXTERNAL 31303030      ("1000" hex-encoded)
S: OK <32-hex-guid>
C: NEGOTIATE_UNIX_FD
S: AGREE_UNIX_FD
C: BEGIN
```

Only `EXTERNAL`. A stated UID must resolve to `SO_PEERCRED.uid` through the
connecting process's kernel UID map. The transport holds its peer pidfd and
requires it to name the same positive PID before and after reading
`/proc/<pid>/uid_map`. This is the namespace at the map's open, not a promise
that a peer cannot subsequently change namespaces. The result selects only
which UID an EXTERNAL claim may spell: application identity still comes from
the independent lineage check, and accounting and connection credentials keep
the external kernel UID. The map grants no application or service role.

The supported map is one nonempty extent, either the full identity map or the
single-entry map td-jail creates. The broker reuses a fixed buffer of
128 bytes plus an oversize sentinel for its own and the peer's map.
It discards the prefix on read failure. Oversized or malformed peer
records, multiple extents, overflow, missing UID coverage and unreadable
or reaped peers all withhold identity. Linux renders a
same-namespace map relative to that namespace's parent. With a full identity
map of its own, the broker can interpret that column directly; this is the
stock image path and needs no cross-UID namespace-link access. A remapped
broker instead compares the device/inode identities of its own and the peer's
`/proc/<pid>/ns/user` targets, inside the same pidfd bracket. It holds both
namespace files open to prevent inode reuse, and rechecks the peer's current
namespace after either decision. A changed or unreadable namespace withholds
identity. Equal namespaces use the unchanged kernel UID. Different namespaces
use the peer's map as expressed in the broker's namespace. This is a sampled
admission state, with no permission bypass or promise that the peer cannot
change namespaces after the final observation. This supports the target
recipe sandbox and host test brokers without requiring a privileged service.
The remapped-broker path requires ptrace-read access to the peer's user
namespace link. A remapped host broker without that access refuses the
peer's identity; this path is not a general cross-UID container fallback.
The initial-namespace stock broker uses the map-file path above instead.

A remapped broker supports its own namespace and count-one peer maps; a peer
in an ancestor namespace whose map cannot express its UID remains unsupported.
An unsupported map yields `Unknown` and the existing denied-identity policy.
Such a peer may still complete the ordinary unmapped EXTERNAL handshake and
receive an explicit method refusal; empty EXTERNAL remains allowed and never
establishes a role.

A jailed app seeing UID 1000 can therefore authenticate while the broker
records its different external UID. This does not activate reserved per-app
UIDs, relax registration policy, or provide a host upstream-bus proxy.

Two related notes on what `EXTERNAL` does *not* require. It does not
require the broker's own uid to match the client's — the mechanism
verifies a claimed identity against the peer credential, and the server's
identity is not part of that check — so a broker running as a dedicated
uid can authenticate a uid-1000 client
(`applications/privilege-separation.md` revisits what that buys). Empty
`AUTH EXTERNAL` may enter the `DATA` exchange (sd-bus's spelling). A
client that skips `NEGOTIATE_UNIX_FD` is refused any message carrying a
descriptor, per spec. `REJECTED`: `ANONYMOUS`, `DBUS_COOKIE_SHA1`, and
an identity that decodes and is not this peer's — non-numeric, signed,
or another uid. The connection ends on: a second `BEGIN`, a `BEGIN`
before the handshake completes or carrying an argument, lines over 4
KiB, more than 16 auth commands. Unknown commands get `ERROR` without
changing state, and so does a command whose ARGUMENT cannot be read — an
unreadable hex identity claims nobody, so nothing is refused, and the
specification reserves `ERROR` for a peer that "did not understand the
arguments to the command" and requires the sender to "continue as if the
command causing the `ERROR` had never been received". `REJECTED` there
would end an attempt no one made.

The broker reserves line and response storage as each buffer grows.
Decoded identity bytes fit in half the existing line limit. A storage
failure latches like a malformed line, discards the current response
and clears the handshake's UID and descriptor negotiation. It closes
only this connection.

The jail's first registration connection claims its outside UID before
unsharing. Its completion connection is made after installing the user
namespace map and claims its inside UID. Both authenticate to the same
external kernel UID; phase-two ownership checks retain that external UID.

## Messages

16-byte fixed header (endianness `l` or `B`, type, flags, version 1, body
length, nonzero serial, header-field array length), then `a(yv)` fields —
PATH, INTERFACE, MEMBER, ERROR_NAME, REPLY_SERIAL, DESTINATION, SENDER,
SIGNATURE, UNIX_FDS — then the body at 8-byte alignment. **A
client-supplied `SENDER` is rejected**; the broker inserts the
authenticated unique name.

The broker walks header fields in place. Each field's pair and its
variant use fixed slots. Incoming top-level arguments borrow the frame
and the broker checks storage before extending their list. Failure
ends the sending connection before dispatch or descriptor transfer.

The signature grammar covers `y b n q i u x t d s o g h a( ) a{ } v`.
Alignment: 1 for `y`/`g`/**`v`**; 2 for `n`/`q`; 4 for `b i u h s o` and
**`a` (the array's own u32 length prefix)**; 8 for `x t d`, structs and
dict entries. An omission there does not fail loudly — a parser that
guesses an array's alignment reads a plausible length from the wrong
offset — so the roster is one table with a test per entry rather than
prose. Strings carry a u32 length and a NUL; signatures a u8 length and
a NUL; arrays a u32 payload length then padding to element alignment,
**and the padding is counted outside the declared length**, which is the
first thing a fresh implementation gets wrong.

**D-Bus marshalling is the only wire format this design implements.**

Bounds, each a named constant with a refusal test: 64 KiB header fields,
16 MiB body, nesting 32, signature 255, 64 descriptors per message, 64
queued descriptor attachments per recipient, 256 match rules and 64 KiB
of rule text per connection, 128 pending replies, 512 connections, 128 of
them one instance's — the
last **per instance as well as globally**, since every other bound in
that list is per-connection and a single global one is a denial of
service any jailed app can perform by opening 512: the portal, the
compositor's own clients and every other application are then locked off
the bus by an application that did nothing but connect.

**An array is bounded by BYTES, not by a flat element cap.** An element
cap reads as a sensible anti-exhaustion bound and breaks ordinary
desktop traffic: `ay` is how D-Bus carries a blob, so a notification
icon or a clipboard payload is a byte array of millions of elements,
well inside the 16 MiB body the same line permits. The specification
bounds arrays in bytes for exactly this reason and says nothing about
counts. So the byte limit is the bound — already implied by the body cap
and checked against the array's own declared length — and a COUNT limit
applies only where elements are containers, which is where per-element
work is unbounded and where nesting depth alone does not bound it.
Malformed padding, non-normal booleans, invalid UTF-8, invalid paths or
names, integer overflow, missing mandatory fields, zero serials,
signature/body mismatch, and descriptor-count mismatch all disconnect the
sender.

**Queue limits are in BYTES, not messages.** A message count multiplied
by the 16 MiB body limit permits gigabytes queued per connection — and
the memory is charged to `td-busd`, not to the app's cgroup, so
`applications/resource-caps.md`'s caps do not touch it and the machine
dies rather than the attacker. A message count cannot bound memory when
message size is separately bounded; only bytes can. So: **a
per-connection outgoing-queue byte ceiling and a global one**, both
named constants, with a message count kept only as a secondary guard
against many tiny messages. Reaching the per-connection ceiling
**refuses the SENDER with `LimitsExceeded` and leaves the recipient
alone**: the ceiling is one maximum message, so two of them back to back
exceed it whatever the recipient does, and the sender picks the moment.
Reaching the global one is a broker-level condition that disconnects the
largest consumer rather than refusing service to everyone, and is logged
as a distinct diagnostic because it means a policy elsewhere is wrong.
The test is a client that subscribes broadly and never reads.

## `org.freedesktop.DBus`

`Hello` (assigns `:1.N`; anything before it disconnects), `RequestName`/
`ReleaseName` with `ALLOW_REPLACEMENT`/`REPLACE_EXISTING`/`DO_NOT_QUEUE`
and a bounded owner queue, `ListNames`, `ListActivatableNames`,
`StartServiceByName` as the no-activation compatibility query described
below, `NameHasOwner`, `GetNameOwner`, `GetConnectionUnixUser`,
`GetConnectionUnixProcessID`, `GetConnectionCredentials` (carrying the td
extension `td.AppId` for sandboxed connections), `AddMatch`/`RemoveMatch`,
`GetId`, `Peer.Ping`, `Peer.GetMachineId`, minimal
`Introspectable.Introspect`, and the `NameOwnerChanged`/`NameAcquired`/
`NameLost` signals.

**Those methods are FILTERED PER CALLER, not answered globally**, which
is the difference between a policy and a decoration. `ListNames`,
`ListActivatableNames`, `StartServiceByName`, `NameHasOwner` and
`GetNameOwner` answer only about names the caller may `see`; a name it may
not is reported as
absent, in the one consistent story rather than as an error that
confirms it exists. `NameOwnerChanged` is filtered the same way, since a
signal is a subscription-shaped version of the same question. And
`GetConnectionUnixProcessID`/`GetConnectionUnixUser`/`GetConnectionCredentials`
answer only about peers the caller may see — a sandbox has no business
learning another instance's host pid, which is both an identifier for
`/proc` spelunking outside the jail and the input to the lineage walk
this broker's whole identity story rests on. And the two peers a jailed
caller may ask about, itself and the broker, are answered with **no
pid**: `GetConnectionUnixProcessID` reports it unknown and
`GetConnectionCredentials` carries the uid without a `ProcessID` entry,
the same shape as a pid the kernel could not report. The number is one
in the broker's PID namespace, which the caller's own closes, and its
own host pid is the one a jail has least business learning. Only a
caller the lineage walk proved unconfined is told a pid; an unproved one
is treated as jailed, because a disclosure that fails open is privilege
up.

Match rules parse `type`, `sender`, `interface`, `member`, `path`,
`path_namespace`, `destination`, `arg0`…`arg63`, `arg0path`…`arg63path`, and
`arg0namespace`, with exact D-Bus escaping. `eavesdrop=true` and
`BecomeMonitor` are refused. A signal is delivered at most once per
connection however many rules match.

## Sandbox policy

At accept: `SO_PEERPIDFD` → `fdinfo` → pid → the registered jail
instance, bracketed by a second read of the same pidfd (see the
peer-identity subsection below for why the number alone will not do). The
default sandboxed policy may own no name; may call the
`org.freedesktop.DBus` subset above; may call any
`org.freedesktop.portal.*` member and receive its replies and **directed**
signals (a `Request.Response` arrives as a directed signal, which is what
makes portals work with no other grant); receives broadcasts only from
portal-owned names; and gets `AccessDenied` for everything else, with
broadcasts silently undelivered rather than errored — answering a message
that was not addressed to you is worse than dropping it.
`[Session Bus Policy]` `see`/`talk`/`own` entries from authenticated
metadata widen that. Of the three, `own` is implemented: it reaches the
broker through `td.Jail1`'s registration and is what a sandboxed application
holds a well-known name by. `see` and `talk` are parsed and refused, because
which imported services a sandbox may address is a decision this section owes
rather than a mechanism it is waiting on.

That grant is one-directional and the implementation reads it so. A
sandbox may CALL a portal member and RECEIVE its replies and directed
signals; it may not ORIGINATE a directed signal at anything, which is the
reverse channel and is not among the grants above. Such a signal is
dropped in silence rather than errored, for the reason the sentence above
gives about broadcasts: a signal has no reply, so a refusal would be a
message its sender has no serial for. What the implementation refuses
with `AccessDenied` is narrower than "everything else" reads — a name a
caller may not SEE is reported absent instead, since an error confirming
the name exists is the disclosure the filter is there to prevent. See the
per-caller filter subsection later in this section.

**Firefox native messaging.** Among jailed apps, only `firefox` may
see and call `org.freedesktop.NativeMessagingProxy`. No jail may
claim that name, even through a name grant. This is an ordinary
user service. The primary account is trusted to provide it and can
already read the agent's private state. The grant carries no peer
credentials. The portal reservation below remains separate.

The supervised `td-busd firefox-tabs` process runs as the primary
user. It checks the session broker's uid, publishes version 1 and
serves one built-in manifest. To start the fixed td-agent host it
asks the broker for the unique sender's credentials, requiring both
`td.AppId=firefox` and the workload ledger's Firefox uid. The browser
enforces the add-on identity. The proxy checks the literal add-on,
host and browser arguments but cannot distinguish code inside the
same Firefox jail. Treat all browser replies as untrusted.

The proxy accepts one pending or active start. It gives the caller
only the three stdio pipes and a session handle. Only that connection
can close the handle. Disconnect or loss of the bus ends the session.
The proxy periodically checks the owner's unique name with the bus
in case the disconnect signal was lost.

Before publishing the service, the proxy reserves a reusable body
and frame for its fixed replies and queries. A startup refusal names
the missing storage. It decodes arguments into caller slots, one per
possible signature byte, and borrows credentials from that message.
A short argument buffer refuses the call with `NoMemory` and leaves
the session available for another call.
No browser-chosen executable, filesystem path or descriptor enters
the launch. The broker process never spawns the host. See the
[setup and limitations](../td-agent/firefox/README.md).

**Portal names are RESERVED, not merely conventional.** "Broadcasts from
portal-owned names" is a trust statement. Were
`org.freedesktop.portal.*` a name like any other, an *unsandboxed*
uid-1000 process — which this design deliberately leaves unrestricted —
could claim it after a restart and start receiving sandboxed apps'
portal traffic, including their FileChooser paths and whatever a Request
carries. That is not an escape from the jail; it is a same-uid process
doing what same-uid processes may do, which is exactly why the *broker*
has to be the one to refuse it. So the portal name set is a **compiled-in
reservation** owned only by the connection the supervisor registered as
the portal at startup, `RequestName` for a reserved name returns
`AccessDenied` to every other connection sandboxed or not, and the
reservation survives the portal's death — a restarted portal re-registers
through the same supervised path rather than racing for the name.
The same argument covers `org.freedesktop.DBus` itself, which is the
broker's own and is not claimable, and it is why the two are one table.

**The ambiguous case fails closed.** A pid whose `/proc` is unreadable or
gone at accept refuses the connection, because failing that direction is
privilege up.

**Identity is lineage, not just `/proc/<pid>/root/.flatpak-info`.** It
matters for exactly the app this project exists for: a nested Firefox
child can change its mount namespace and so change what
`/proc/<pid>/root/.flatpak-info` resolves to. So the broker holds
`{instance, app-id, stage-2 pid, start time, permitted service names,
owned bus names}`, and a connection is authenticated by **descent from
that registered PID 1**. The pid the broker starts from is
expressed in the *broker's* pid namespace, so it stays meaningful even
though the app sees itself in a nested one — true of `SO_PEERCRED.pid`, and
true of the `Pid:` line a pidfd's `fdinfo` carries, which is what the accept
path actually reads and which reports in the namespace of the process doing
the reading. `NSpid:` is the per-namespace chain and is deliberately not
consulted: its innermost entry is 1 for every jail. A process whose lineage
cannot be proven is denied. Unsandboxed same-uid connections are
unrestricted — td's existing trust model, stated explicitly in
`applications/portals.md` — but **"unsandboxed" is a proved answer here
and not a fallback**, because the two sentences you just read would
otherwise resolve the same ambiguous peer in opposite directions. The
broker's three-valued reply, and why the middle answer is provable, are
in `applications/portals.md`.

**Every EDGE of that walk is validated, not just its endpoint.**
Checking the connecting pid's start time before and after does not close
pid reuse. The walk reads `/proc/<pid>/stat`'s ppid at each hop, and an
*intermediate* ancestor can exit and have its pid reused between two
hops — after which the walk continues up a lineage that is not the one
it started in, and lands on the registered stage-2 pid by a path that
never existed. The endpoint check cannot see this, because both
endpoints are exactly what they claim to be.

So each hop records `(pid, starttime, ppid)` and the whole chain is
re-verified after the walk completes, with **two invariants that make a
substituted ancestor detectable**: every recorded start time must be
unchanged on the second read, and a parent's start time must be **less
than or equal to** its child's, which a reused pid violates because the
reusing process necessarily started later than the child that named it as
parent. The second is the cheap one and it is what catches the race the
first can miss. A chain that fails either is `Unknown` — denied, per the
three-valued rule above — rather than retried, since a retry under an
active attacker is a loop rather than a resolution.

This is a walk over `/proc` and it is inherently a sampled view. The
durable fix is a kernel-maintained boundary — a delegated cgroup whose
membership the kernel maintains, or pidfds held from the moment each
process is created. A pidfd is a handle on a process rather than on a
number, so a boundary expressed in pidfds is not subject to pid reuse;
note that this is a claim about the HANDLE, and that the pid NUMBER a
pidfd reports does return to the allocator once the process is reaped,
which is why the peer-identity use below re-reads rather than assuming.
`applications/resource-caps.md` already
delegates a cgroup per instance for resource caps; **using
`cgroup.procs` membership as the identity oracle instead of a `/proc`
walk is the better design and costs nothing new**, since the cgroup must
exist anyway. Until that delegation exists, the `/proc` walk with
validated edges is what this section specifies.

**Registration is two-phase, because the pid does not exist when the
instance does.** Registering the whole record "at launch" is
chronologically impossible: stage 1 unshares and spawns stage 2, and only
then is there a stage-2 pid to name. So:

1. **Before unsharing**, stage 0 registers `{instance, app-id, permitted
   service names, owned bus names}` and receives an opaque one-shot
   token. The instance exists; it has no pid and accepts no connections
   yet.
2. **Stage 1 completes the registration** with `{stage-2 pid, start
   time}` under that token, on its own broker connection — the pid is
   what `Command::spawn` returned, already in the broker's namespace for
   `applications/architecture.md`'s reason.
   (`applications/architecture.md`'s parent-death pipe is not this
   channel: it runs stage 1 → stage 2, and the broker is on neither
   end.)
3. **Only then does stage 1 release stage 2**, and this is a requirement
   on the JAIL rather than a description of the broker, which accepts
   every connection and answers the identity question about it.
   `Command::spawn` returns with stage 2 already runnable, so between
   phase two and the release there is a window in which stage 2 — or the
   application it execs — can connect. `applications/portals.md` refuses
   a strict descendant of a pending registrant, correctly, and
   `applications/bus.md` fixes identity AT ACCEPT, so that connection is
   denied for its whole life even though the registration completes a
   millisecond later. `applications/architecture.md` already has the
   gate: stage 2 blocks on the proof pipe, and the write that releases
   it must come after `Complete` succeeds. On any failure stage 1 kills
   and reaps stage 2 instead of releasing it — the same requirement as
   "stage 1 refuses to proceed without the token", stated at the point
   where it is actually enforceable.

That token is also what makes
`applications/architecture.md#the-launcher`'s completeness invariant
checkable: **stage 1 refuses to proceed without it**, so entering the
jail without having registered is a refusal rather than an unregistered
instance.

**Application identity follows the assigned external UID.** The stock
broker constrains registration to the installed name and exact grants
assigned to the external application UID. Human UID 1000 cannot register
applications. A compromised application launcher can label its own child
as an instance of its assigned application, which is the authority it
already holds; it cannot select another installed application identity.

A connection arriving between the two phases is refused rather than
queued — the ambiguous case fails closed, as above — and the token is
consumed on completion, so a second attempt to bind a pid to an instance
is an error rather than a takeover. Reading the pid out of stage 1 rather
than letting stage 2 announce itself is deliberate: stage 2 is inside the
jail by then, and a record the confined process supplies is a record the
confined process chooses.

## Activation

There is no host-service activation: there are no `.service` files on td
and the portal is a supervised unit whose `ready=` proves it is up.
`StartServiceByName(su)` is accepted only as a compatibility QUERY for an
already-running service. Zero flags and a well-known name are mandatory; a
visible live service returns `DBUS_START_REPLY_ALREADY_RUNNING`, and an
absent or hidden one returns `ServiceUnknown`. It never starts a process.
This narrow answer is load-bearing for GDBus, which probes the method while
constructing a proxy for an existing service and treats `UnknownMethod` as
fatal before asking `GetNameOwner`.

But **app-local services (dconf, and whatever an app
ships) must activate inside the app's namespaces**, so: the spec
compiler parses the authenticated app/runtime `.service` files at build
time, stage 2 opens a
private activation listener not mounted into the sandbox, the permitted
names are predeclared at registration, and a matching
`StartServiceByName` is forwarded to that instance, where PID 1 validates
the name against the predeclared set and spawns literal argv. Only
`Name=` and a bounded literal `Exec=` grammar are accepted — no shell, no
environment expansion, no `PATH` lookup. The broker queues at most 64
calls for five seconds while the service claims its name. An app cannot
activate another instance's services.

Because those listeners are per-instance and private, the collision that
one bus would otherwise have — two sandboxes each wanting to own
`ca.desrt.dconf` — does not arise: neither of them claims it on the
shared bus, each claims it on its own listener, and the broker's
predeclared set is per instance. That is name virtualization arrived at
by construction rather than as a feature, and it is worth naming as the
reason a global broker can serve app-local services at all.

**Auto-activation, not only the explicit call.** D-Bus activates on an
ordinary method call addressed to an unowned but activatable name — that
is the mechanism almost everything actually uses, since a client calls
`org.gtk.vfs.Daemon` rather than calling `StartServiceByName` first. A
broker that activated only on the explicit request would leave every
such call failing with `NameHasNoOwner`, and the failure would look like
a policy denial rather than a missing feature. So a call to a predeclared
activatable name that no connection owns enters the **same** queue-and-
activate path described above, with the same five-second bound and the
same per-instance validation; the difference is only what triggers it.
The reply is delivered when the service answers, or the pending call is
errored on timeout — never dropped, because a caller waiting on a serial
that will never be answered hangs rather than fails.

## The broker's unsafe surface

The surface is normative in `unsafe/td-busd.md`. It is three syscalls:

```
| 10 | `td-busd` | `recvmsg(2)`, `sendmsg(2)`, `getsockopt(2)` |
```

With the `OwnedFd` adoption below, `std` performs every close and the
crate has no close of its own to make.

`getsockopt` accepts only `SOL_SOCKET` with `SO_PEERCRED` or
`SO_PEERPIDFD`, each pinned at its own call site. `SO_PEERCRED` uses a
fixed `[i32; 3]` buffer whose length is pinned in the shipped build, since
the kernel writes exactly `sizeof(struct ucred)` through the pointer — and
the wrapper compares the length the kernel writes BACK against that
size before believing the words, because a short write leaves a zeroed uid
that reads exactly like `root`. `recvmsg` pins `MSG_CMSG_CLOEXEC` and a
control buffer sized for exactly 64 descriptors; `sendmsg` pins
`MSG_NOSIGNAL`. The body is `syscall5`, since `getsockopt` takes five
arguments.

The sole caller is `transport.rs`: the handshake needs no syscall of its
own, because the transport reads the bytes and hands them to a
`settle()` that is pure. A confinement test pins that list.

**How a forwarded descriptor is owned.** The compositor preserves exact
SCM_RIGHTS ownership for SHM pools, keymaps and clipboard endpoints. Procfs
reopening checks inode permissions again, so even regular files can fail
across UIDs. A broker also carries sockets, whose procfs reopen fails with
`ENXIO`, and `anon_inode` descriptors such as eventfd, which fail with
`EACCES`. Reopening creates a new open-file description where it succeeds,
so it does not preserve the shared description SCM_RIGHTS defines.
A forwarded descriptor here is freight: it is recounted
against the message's `UNIX_FDS` field (mismatch disconnects the sender),
forwarded by number, and closed.

A hand-rolled owner whose `Drop` called a rostered `close(2)`, so the
crate could assert it never names `from_raw_fd`, **would be reinventing
RAII to keep an `unsafe` count down, which is the exact trade the
maintainer's premise refuses** — a hand-rolled owner is a fresh chance
at a double-close or a leak, in a type `std` already ships correct. So
td-busd takes **one scoped `OwnedFd::from_raw_fd` adoption**, in one
named function, recorded as a second scoped allow of a *different shape*
from the syscall layer — a descriptor adoption — with its own
confinement test asserting that the adoption appears exactly once and
nowhere else. A partial `sendmsg` attaches SCM_RIGHTS only on the first
write.

**The adoption happens BEFORE any validation, and the ordering is the
whole point.** Adopting after the `SCM_RIGHTS` count is validated would
leak every descriptor on exactly the messages that matter: the kernel
has already installed them in the process by the time `recvmsg`
returns, so a message whose `UNIX_FDS` disagrees with its ancillary data
— the malformed case, the attacker's case — disconnects the sender while
the descriptors stay open forever. A few thousand such messages exhausts
the broker's descriptor table, and the resulting failure is `EMFILE` on
an unrelated later connection. Validation cannot precede ownership
because ownership is what makes the cleanup path work at all: **every
descriptor `recvmsg` returns enters an `OwnedFd` first, in the same
function, before `UNIX_FDS` is compared, before the body is parsed, and
before any policy runs.** Then a refusal is an early return and the
`Drop`s do the rest.

`MSG_CTRUNC` is checked and rejected explicitly for the same reason, and
it is rejected AFTER the adoption above rather than before — which is the
whole reason the ordering is stated as a rule rather than left to the
obvious reading. The flag means the kernel had more ancillary data than
the control buffer could hold, and the delivery is PARTIAL rather than
absent: the descriptors that fit are installed in this process exactly
like any others, and only the excess is closed by the kernel. What the
flag actually costs is that the message is now a lie about what
accompanies it, so treating a truncated control buffer as a successful
receive is how a `h`-typed body value ends up indexing a descriptor that
was never delivered.

Which is the last rule here: **a body value of type `h` is an INDEX, and
every one is bounds-checked against the descriptors actually received**,
not merely against the `UNIX_FDS` count. The count says how many arrived;
it says nothing about whether index 7 exists when three arrived, and a
parser that checks only the count will happily hand a caller the wrong
descriptor from an adjacent message.

**What enforces the connection bound.** The process may hold 1,024
descriptors: 512 connections of one each, 256 queued attachments, and a
quarter left for the listener, identification and receives in flight. The
reader and the writer of a connection share its one descriptor. The global
half is exact and cheap:
the listener reserves one place using `SO_PEERCRED` before it starts a lineage
walk. That reservation bounds the identification workers as well as live
connections, so a deep ancestry cannot serialize the listener or create an
unbounded thread queue. The worker then resolves the same once-at-accept
lineage identity that connection policy will use and atomically converts its
place to the final authority key. Every process proved to descend from one
registered jail is charged to that instance string, so forking does not mint
new shares. A proved unconfined process uses its process as a fallback key.
All peers whose lineage is unknown and therefore receive no instance
authority share one fail-closed key: rotating an already-reaped connecting pid
cannot mint shares for sockets it left behind. On a kernel that cannot answer
`SO_PEERPIDFD` at all, those peers collectively stop at one 128-connection
share; policy already makes every one unusable there. The per-key number is a
quarter of the global ceiling.

**A second bound the list above does not state, and needs.** "64
descriptors per message" is per message; a broker also has to bound what
is queued and unclaimed. Per connection that is 64, since one legal
message may carry that many — but 512 connections at 64 descriptors is
far past a 1024 `RLIMIT_NOFILE`, so a per-connection cap alone produces
exactly the `EMFILE` it was added to prevent. The queue is therefore
charged against a BUS-wide budget of four messages' worth, which leaves
the connection sockets, the listener and stdio their room.

**Four bounds td-busd does NOT have, named so they are not
rediscovered.** A served connection has no idle or authentication timeout,
so a peer that connects and never writes holds its slot until it leaves.
That is bounded rather than open-ended — the per-instance share above means one
app can hold only its own quarter, not the bus — but the slot is held
indefinitely, and the bound that should replace "indefinitely" is a
deadline on completing the handshake. Second, the inbox retains its
high-water capacity per connection. The broker dispatches directly
from this buffer, but peers each sending one near-maximum message can
still pin that much memory in the broker's cgroup. A bus-wide byte
budget could follow the descriptor model. Third, the generic host/test
socket is umask-wide between `bind` and the `chmod` that makes it
0600. A private 0700 parent
covers that window. The stock session socket deliberately permits every
UID to connect and applies its kernel-UID guard before reading protocol
bytes; it does not depend on a private socket mode.
Fourth, the descriptor budget charges a receive after `recvmsg` has
installed its descriptors, so one message's worth per connection sits
outside every count for the length of one pump; across every connection
receiving at once that is the per-message cap times the connection ceiling,
and reserving before the receive is the bound that would close it, not a
wider budget.

**The stale-socket check is narrowed, not atomic.** `bind` refuses a path
whose socket still has a listener, which is what stops a second broker
silently displacing a running one and stranding its peers. Two starts
racing inside the window between that `connect` and the `unlink` can still
both conclude "stale". Closing that needs arbitration this design has not
specified — a lock file with stale recovery, or a syscall not on the
`unsafe/td-busd.md` roster — and `td-svc` supervises exactly one
instance, so the remaining race is a misconfiguration rather than an
expected path. Stated
here rather than left for a reader to rediscover.

Deliberately absent: `socket`/`bind`/`listen`/`accept` and byte I/O (all
`std`), arbitrary socket options, `SCM_CREDENTIALS`, and any syscall a
D-Bus *service* would need. Also absent, and worth naming because a
broker looks like it needs one: `poll(2)`/`epoll_*`. Stable `std` exposes
no readiness API, so multiplexing would buy a FOURTH rostered syscall for
a concurrency the session bus does not have; `td-busd` serves one
connection per thread and blocks in `recvmsg`.

Each receive adopts descriptors into fixed slots sized for everything
that fits the kernel control buffer. The broker reserves room for the
bytes and for any new descriptors before charging the bus and the
sender's share. A storage refusal drops the new descriptors, preserves
the earlier fragment and its charges, and ends only that connection.
The broker logs the reason without allocating a diagnostic. Socket
errors carry the kernel error number until logging. Truncated ancillary
data still closes all received descriptors before the reader reports a
protocol refusal. A failed writer closes only its own queue. The
reader retains quota counts and the admission key directly on refusal,
so a full share can still be identified after the last reservation.
An unexpected method before Hello keeps its name only if a checked
copy succeeds. Otherwise the log still identifies a message before
Hello. A complete message claims the accumulated freight according
to its `UNIX_FDS`.
The ordered array of `OwnedFd` values must fit the existing
64-descriptor limit and match the bus charge. Before routing, the
connection's budget admits the shared owner and the full capacity of
that array. A refusal closes the descriptors, releases both charges and
disconnects the sender without queuing a frame or recording a call.
Broadcast recipients share that owner without allocating another array.
Each writer borrows the numbers into a reusable 64-slot buffer for
`sendmsg`. The last owner closes the descriptors before releasing the
bus charge and returning the reserved storage.
The `h`-index bounds check is in the codec. `wire.rs` refuses
an index at or past the count `decode` was given, so a body value naming a
descriptor that did not arrive is a decode failure rather than a lookup.
The broker preserves the `UNIX_FDS` header, transfers descriptor ownership
and its global quota charge with the frame, bounds queued attachments per
recipient, and attaches them on that recipient's writer thread. Directed
calls and matched broadcasts carry descriptors only to recipients that
also completed `NEGOTIATE_UNIX_FD`; a directed call that expects an answer
gets `NotSupported` when its recipient did not negotiate. If a reply would
carry descriptors to a caller that did not negotiate, the broker consumes
the authenticated pending-reply record and answers the original call with
`NotSupported` rather than silently losing both the reply and its record.

**Which layer counts the descriptors, and how pipelining is framed.**
"Mismatch disconnects the sender" is enforced in `message.rs`, which takes
the number that arrived and refuses any message whose `UNIX_FDS` is not
EQUAL to it. On a Linux stream, ancillary data is a barrier: one `recvmsg`
may return bytes sent before the control-bearing write together with that
write and its descriptors. The transport therefore never lets a receive
cross the end of the D-Bus frame it is assembling. It reads the fixed header,
then at most that frame's declared remainder, and only then decodes against
the freight accumulated inside those reads. Missing and surplus descriptors
both disconnect; neither can drift into an adjacent message. Two legal
descriptor-bearing `sendmsg` calls pipelined without waiting are an end-to-end
regression, beside cases that put the descriptor only in the following frame
or add an undeclared descriptor to this one.

Admission reserves the key table slot and both descriptor counters
before publishing a new key. Failure releases any partial pair and
closes only the new connection. The table retires a pair on a later
lookup when, under its lock, neither counter has any other holder.
An outbox, a connection or a charge keeps the pair alive. A failure
to share a counter during a retry ends pressure relief without
evicting another holder.

The broker-wide 256-descriptor budget includes outbound queues, since
ownership follows a forwarded frame. If stalled recipient writers fill it,
the receive path disconnects the connection holding the most queued
descriptor attachments and retries, up to `MAX_CONNECTIONS` times, mirroring
the broker-wide byte remedy. It does not make the next unrelated sender the
victim of pressure it merely observed. Each attachment is also charged to
the admission key of the connection HOLDING it, in two counts per key with a
quarter of the ceiling each: the sender's key's FREIGHT count while the
descriptors are unclaimed or in dispatch across that key's connections, and
each recipient's key's QUEUED count once a frame carrying them is queued to
it, with no empty-queue exception, since every connection of a key holds
nothing at some moment. The two are counted apart because different hands
fill them: what is queued to a key is what its peers send while one of its
connections is not reading, and one count would make a sibling connection's
next descriptor, its own sending, the price of that stall. A recipient key
at its queued share refuses the attachment with `LimitsExceeded` to the
sender, as one recipient's own ceiling does, and nobody is disconnected for
it; a sender key at its freight share is refused at the receive path, as one
connection's unclaimed bound is, since nothing but that key's own sending
fills the count. The sender's freight charge is held until every recipient's
key has been charged for its copy or the message is dropped, so a batch in
dispatch is never in nobody's count. One key's two full counts reach half
the ceiling and cannot fill it, so relief of the largest holder needs
several keys holding at once — several KEYS, and the bullet under "Every one
of those was a problem between PEERS" says why one application can be more
than one. The holder it removes is the connection holding the most queued
attachments, a backlog that is its own to read: the shares bound what one
key can bring to the ceiling, not which connection the remedy picks, and a
connection below its key's share can be the largest. An unidentified peer is
bucketed under the one unknown key for descriptors as for connections, so
unidentified peers share one pair of counts and one of them at the freight
share is refused for all of them; what makes a peer more than unknown is the
lineage walk, not the broker. The charge follows the holder because the
holder is what keeps the broker's descriptor open. A share refusal met
partway through relief, because another connection
of the same key filled the freight share between one relief and the retry,
ends relief there with that refusal: no relief can clear it, and a loop that
went on would evict holder after holder for pressure that is the sender's
own.

## The bus interface

The broker has names, directed routing, the per-caller filter,
authenticated pending-reply ownership, well-known name ownership, the
permission file's `own` grant that widens it, and bounded match rules.
Of the `org.freedesktop.DBus` roster above it serves: `Hello` (assigning
`:1.N`, with anything before it disconnecting and a second one ending
the connection, and announcing the assigned name like any other name
gained), `RequestName` and `ReleaseName` with the owner queue,
`ListNames`, `ListActivatableNames`, the no-activation
`StartServiceByName` compatibility query, `NameHasOwner`,
`GetNameOwner`, `GetConnectionUnixUser`, `GetConnectionUnixProcessID`,
`GetConnectionCredentials`, `AddMatch`, `RemoveMatch`, `GetId` and
`Peer.Ping`, plus `NameAcquired`, `NameLost`, and filtered
`NameOwnerChanged` signals. The private two-phase `td.Portal1.Prepare`
and `td.Portal1.Activate` supervisor capability is served at
`/td/Portal1`; its exact process-and-name rules are recorded in the
reservation subsection below. A `Hello` that omits its `DESTINATION` is
accepted, because there is nothing else a connection with no name could
be addressing — the broker is the only peer it can reach — and requiring
the field would make the no-destination case unreachable in the routing
match. Absent: `Introspectable.Introspect` and `Peer.GetMachineId`.

**Absent means `UnknownMethod`, not silence.** A client told its match
rule was installed and then never signalled is worse off than one told
there is no such method: the first waits, the second fails. So the bus
answers every call it cannot serve rather than dropping it, and
`ListActivatableNames` answers with an EMPTY array rather than an error
because that is the true answer — td has no service activation, and
nothing on this bus starts because it was called. `StartServiceByName`
similarly says only that a caller-visible service is already running; it
returns `ServiceUnknown` otherwise and never changes the bus.

A method called with the wrong arguments is `InvalidArgs` and the
connection continues. That is the same rule read the other way: a bad
CALL is not a bad peer. The check is on the whole SIGNATURE, not on the
first argument's type, so a lookup with a spare argument, or a
no-argument method called with a body, is a wrong call too. A lookup's
argument is also validated as a bus name,
because a string that cannot be owned by anyone is a malformed question
rather than a name with no owner. `Hello` is the one method whose
arguments are not checked, and cannot be: an error reply has to be
addressed, and a connection that has not said `Hello` has no name to
address one to.

Before answering `Hello`, the broker prepares the complete identity
and grants, both copies of the unique name, and a directory slot.
Concurrent registrations each hold a slot. On storage refusal the
broker logs the reason and ends that connection before sending a
successful reply. The directory lock stays free while the broker
queues the reply. The name becomes routable only after the reply
is queued, or immediately if none was requested. A failed reply
releases the slot and the reserved name is never reused.

**The broker's own methods are at the broker's own object.**
`org.freedesktop.DBus`'s methods are answered only at
`/org/freedesktop/DBus`; `org.freedesktop.DBus.Peer` is answered wherever
it is addressed, because the specification puts `Peer` on every object a
connection exposes. Without the distinction a call to an application's
own path, addressed to the bus name, would be answered by the broker as
though it were that application's object. `Hello` is held to the same
rule on all three counts — the bus's name, the bus's interface and the
bus's object — which is also what keeps the no-`DESTINATION` case above a
live branch rather than a dead one.

`policy` decides, from the three-valued identity and nothing else.
`Unconfined` is unrestricted, which is the positive grant
`applications/portals.md` specifies rather than a fallback. `Unknown` is
denied every other peer, which is the ambiguous case failing closed: a
peer whose lineage the broker could not prove must not collect the grant
it was unable to demonstrate. It keeps the broker and its own unique
name, and that is a consistency requirement rather than a softening —
the connection has already been told both, and hiding them would have
the bus deny a peer the name `Hello` had just handed it while still
answering its `GetId`. `Jailed` is the same plus the reserved
`org.freedesktop.portal.*` namespace, so an unplaceable peer is strictly
below a sandboxed one rather than differently placed.

Below Linux 6.5 no peer can be identified at all, so every connection is
`Unknown` and the bus routes nothing between peers. That is fail-closed
behaving as specified rather than a degradation to be worked around, and
it is one more reason the image pins 7.x. The default sandboxed policy
grants the portal and the `org.freedesktop.DBus` subset. Firefox also
has the native messaging grant described under Sandbox policy.

Three consequences worth stating rather than discovering. First, the
shipped `td-portal` makes the activation and routing substrate
observable through one uniform read-only Settings service and an
intentionally denied Background Request. No consent or
compositor-mediated interface and no Session-producing interface is
exported, so these services do not imply the rest of
`applications/portals.md`. Second, an instance's connections cannot see
EACH OTHER: `applications/bus.md`'s default grants the portal and the
broker, and same-instance peer-to-peer traffic is not among them. If a
real application turns out to need it, that is a reviewed widening with
its own argument, not something to assume. Third, this filter decides
WHO may be addressed and not WHAT may be sent; message type is a
separate rule — a confined peer may CALL and may not originate a
directed SIGNAL. See the pending-reply paragraphs later in this section.

What this filter does NOT make private is everything a peer shares with
every other peer rather than learns by asking. Unique names are handed out
from one sequential counter and never reused, so a peer that reconnects can
count the arrivals it did not see. Admission takes a cheap global and
provisional per-process reservation before the lineage walk, then atomically
converts it to the registered instance's bounded share; unprovable peers share
one fail-closed key. The outgoing budget is bus-wide, and
`applications/bus.md`'s remedy for exhausting it disconnects the LARGEST
CONSUMER — which is a receiver, so a peer permitted to talk to the
portal can pressure the portal off the bus by talking to it. These are
shared-resource observation and denial of service, not the
directed-message boundary this section is about, and per-caller quotas
are where they get addressed.

Each admission holds a slot in the live connection table until the
connection or reservation is dropped. The broker can reuse a vacant
slot while other workers are still identifying their peers. It checks
growth of both the live connection table and the descriptor share
table before admitting a new entry. A failed reservation closes only
the new socket. Existing connections keep their places and descriptor
charges.

**Which methods a confined peer may call is settled the other way.** The
whole `org.freedesktop.DBus` roster stays callable; it is the ANSWERS
that are filtered. A `see` policy expressed as refused calls is a filter
on questions nobody needed to ask, and it would also tell the caller
that the thing it asked about is the kind of thing that exists.

**A name the caller may not see is ABSENT on every path that ANSWERS A
QUESTION about it, the send path included.** What a peer can infer from
what it shares with every other peer is a separate matter, and the last
paragraph of this subsection is where that is accounted for. `ListNames`
omits it, `NameHasOwner` answers false, `GetNameOwner` and the three
credential lookups answer `NameHasNoOwner`, and a directed message to it
that WANTS A REPLY is refused with `NameHasNoOwner` — not
`AccessDenied`. One that wants no reply is dropped in silence, which is
the rule the broker already followed for a name with no owner and is the
same story told to a caller who is not listening.

**A REPLY is exempt from this FILTER, because the filter is about who may
be ADDRESSED and not about what may be sent.** A method return or an error
is addressed by `reply_serial` to a caller that already reached this
connection, so filtering it by the sender's talk set drops the answer to a
call the broker itself delivered — the caller waits until it times out and
the callee is told nothing. `applications/bus.md` grants a sandbox the
portal's replies, so the symmetric direction cannot be a denial.

Exempt from the filter is not exempt from every test. A reply is governed by
OWNERSHIP instead, which is the stricter one: it is carried only when the
broker's pending-reply table says this connection is the one that call was
routed to; see the pending-reply paragraphs later in this section.

A peer's own credentials are exempt with its own name, and its host pid is
the one entry that exemption does not carry (the no-pid rule above): a
confined peer asking about itself is told its uid and its app-id, and
`GetConnectionUnixProcessID` on its own name is `UnixProcessIdUnknown`.
The number is an INIT-namespace identifier that the caller's own
namespace closes, useful for spelunking outside the jail whoever it
names, and its own is the one a jail has least business learning. It is
withheld from both lookups so they do not disagree about one name, since
the rule is the caller's rather than the name's.

`applications/bus.md` asks for `AccessDenied` for what the default
policy does not permit and separately that an unseeable name be reported
absent "rather than as an error that confirms it exists". On a directed
send the two rules meet, and the second governs. The reason is NOT that
`AccessDenied` is inherently a disclosure: the policy is consulted
before the directory is, so a refusal is issued without the broker
having looked, and its timing does not depend on whether the name is
there. The reason is that `AccessDenied` would DISAGREE with the four
lookups. A caller told "no owner" by `GetNameOwner` and `AccessDenied`
by a send has learnt from the contradiction exactly what both answers
were shaped to withhold. Every one of these answers goes through one
`may_see` for that reason: a filter whose paths disagree is a hint.

**`td.Jail1` is the one live `AccessDenied`.** A confined caller is
refused the registration interface outright rather than told it is not
there. It is not a secret — the difference from a name is that a peer
which may not use an interface is better told so than left calling a
method that appears not to exist — and it is the interface that CREATES
confinement records. A jailed peer may not rewrite its own instance.
Unconfined human callers cannot register applications. Application UIDs
remain bound to their immutable name and grants.

What IS the broker's word rather than the caller's: the uid and pid a
credential lookup reports are `SO_PEERCRED` taken once at accept and
held in the directory, so a peer cannot describe itself into a different
answer. `td.AppId` joins them on the same terms — decided at
accept from the kernel's pid, stored, and never recomputed, because a
lineage is a statement about a process tree at an instant and re-walking
it later would answer about a tree that has moved on.

## Jail identity

**Registration is `td.Jail1` at `/td/Jail1`.** Its wire interface is
`Register(s instance, s app_id, as services, as owned) -> s token` and
`Complete(s token, u pid)`, on td's own interface at td's own object
rather than as additions to `org.freedesktop.DBus`. That interface
belongs to the specification, and private methods hung off it would be
indistinguishable from standard surface to anything that introspects the
bus. The name carries a version for the same reason
`org.freedesktop.systemd1` does: this is a private protocol
between two td programs, and one digit now is cheaper than a flag day
later.

The broker walks both registration name lists into bounded arrays of
borrowed views. It reserves storage for each list, name and identifier
before handing the registration to the registry. A reservation failure
closes that connection without recording a partial grant. `Complete`
borrows its token from the incoming message.

The start time is NOT an argument to `Complete`. `applications/bus.md`
describes the record as `{stage-2 pid, start time}` and the broker reads
the second field out of `/proc` for itself, because it is the field
every later reuse check rests on and a registrant-supplied value would
be the one part of the record the registrant chooses. A pid that is
already gone completes nothing.

**The pid is not taken on trust either.** Otherwise any session peer
could open a registration and complete it with any pid it could read;
completing with pid 1 makes every later connection in the session walk
into the attacker's instance and be handed its app id. Two checks close
it, and both are things the broker sees for itself rather than
assertions about the caller: the connection that completes must be the
connection that opened, and the pid must be a CHILD of that
connection's process.

That is a requirement on td-jail rather than an observation about it,
and it is recorded here as one: stage 1 must be the same PROCESS that
performed phase one, and stage 2 must be its direct child, which is what
`Command::spawn` produces. A launcher that registered on behalf of a
sibling would be refused.

The same process, and deliberately not the same CONNECTION. Requiring
the connection would be the stronger rule and would break the only
launcher there is: stage 1 (`applications/jail.md#mount-plan`) closes
every descriptor above stderr between the `unshare` and the spawn, so
the connection stage 0 registered on is gone before stage 1 has a pid to
report. Stage 1 reconnects. What holds across both phases is the pid
together with the start time the broker read at phase one, because
`unshare(CLONE_NEWPID)` does not move the caller. This also rules out a
tempting cleanup: dropping a pending registration when the connection
that opened it closes would discard every legitimate registration at
exactly the moment `applications/architecture.md` sweeps descriptors.

The parentage proof alone does not authenticate an app name. The stock
application-UID policy supplies that binding and refuses human-UID
registration. Generic development brokers retain the caller-supplied name.

**The app id is graded as a td identity, not as a bus name.** The
bus-name grammar is wrong in both directions:
`applications/packages.md`'s identity section defines an application's
identity as a short flat name — `firefox`, `darktable` — and a bus name
requires an interior `.`, so it would refuse every real td identity
while accepting `:1.7`, a unique name the broker hands out and nobody
may claim. The broker applies the same 1–32-byte language td-jail's
`validate_application_name` applies. Predeclared service names are held
to the WELL-KNOWN name grammar for the matching reason: a service is a
name the instance intends to own, and a unique name is not ownable.

**The token is 16 bytes of `/dev/urandom`, not a serial.** It must
resist guessing even though anything able to guess it could call
`Register` itself: that covers creating a new instance and misses the
move that matters: CONSUMING somebody else's in-flight registration. The
real stage 1's `Complete` then fails — and by then stage 2 has been
spawned, because its pid is what that call was going to carry — so a
live jail exists with no registration on record, which is
exactly the `Unconfined` answer `applications/portals.md` exists to
prevent. An unreadable `/dev/urandom` refuses the registration, because
every fallback is a predictable token.

`NO_REPLY_EXPECTED` withdraws the reply, not the work. Both registration
methods are dispatched ABOVE the broker's no-reply guard: a `Complete`
dropped for want of a reply would leave a running stage 2 with no record,
which is the same `Unconfined` again.

Only a METHOD_CALL may be dispatched as a method, and `wants_reply` is
false for every other type, so nothing below the no-reply guard can run
for a signal. Above it that protection is absent: a SIGNAL named
`Register` at `/td/Jail1` would register an instance. Both arms test the
message type the way `Hello`'s caller does.

**The walk validates edges, and one of `applications/bus.md`'s two
invariants does the work.** Both are implemented and both are
red-checked separately — recorded start times must be unchanged on a
second read, and a parent's must not exceed its child's — and the second
is what catches the substitution the first can miss. Staging a hop that
changes BETWEEN the two reads is what distinguishes them; a fixture that
kills both checks at once lets a weakened re-read pass.

`/proc/<pid>/stat` is parsed by splitting at the LAST `)`. The second
field is `comm`, it may contain spaces and parentheses, and it is
attacker-controlled through `prctl(PR_SET_NAME)` — so a process named
`") 1 999999"` forges its own ppid against any parser that tokenizes the
line. This is the sort of thing that is obvious once written down and
absent from most implementations.

**Two lifecycle rules `applications/bus.md` does not state, both
availability first and both with a security edge `applications/bus.md`
does not name.** An instance whose stage-2 process is gone is REAPED
rather than refused for ever: the accounting pass cannot distinguish
"this instance ended" from "this instance's pid may have been reused
underneath the walk I just did", so without reaping one ordinary
application exit would make `Unconfined` unsayable for every later
connection until the broker restarted. Reaping is safe on this section's
own terms — stage 2 is PID 1 of the instance's pid namespace, so killing
it kills the namespace, and a dead instance has no live descendants to
misattribute.

But a dropped record travels with the walk. Pruning the registry and
then answering off the pruned copy would quietly convert
`applications/portals.md`'s own `Unknown` case into `Unconfined`: "a
registered stage-2 pid is no longer where the registry says" is the
observation `applications/portals.md` denies on, because that pid may
already have been taken by something in the chain about to be walked.
Refusing every connection that observed any reap is sound and too broad
— a rogue can schedule it, by registering its own child, completing,
killing it, and letting the next connection trip over the stale record,
and because identity is fixed at accept that connection is denied for
its whole life.

What makes an answer unsound is narrower and checkable: the dropped pid
standing in THIS connection's lineage. That is the only way its reuse
could have bent the chain, and it is checked against the walked chain
rather than assumed. Peers elsewhere in the process tree are answered
normally, and the record is gone either way, which is what keeps a jail
that simply exited from denying the session for ever.

An instance the broker could not READ is a third case and is treated as
neither. `fs::read` fails for reasons that say nothing about the
process — `EMFILE`, `ENOMEM`, a line that does not parse. Reading every
failure as death would refuse the connection that observed it, which
looks safe, but drop the record, so the NEXT connection from inside that
live jail would resolve `Unconfined`. Only `ENOENT` licenses dropping a
record. Anything else refuses without reaping.

And a registration that stands between its phases for longer than
`PENDING_LIFETIME` is dropped, loudly. `applications/portals.md`'s rule
is that a registration in flight makes `Unconfined` unsayable, and what
`applications/portals.md` does not say is that the party who could clean
up a half-finished one is exactly the party that is no longer there — so
a stage 0 that died between the phases would deny the session until the
broker restarted.

Which peers it denies is narrowed to the registrant's strict
DESCENDANTS, and the narrowing matters in both directions. Refusing
`Unconfined` to every peer while any registration is open would be safe,
and wide enough that any uid-1000 process could deny the whole session
by opening a registration it never finished. It can be
narrowed exactly, because stage 2 is a CHILD of the registrant —
`unshare(CLONE_NEWPID)` moves the caller's children into the new
namespace rather than the caller — so every peer that could belong to a
pending instance descends from the pid that opened it. The registrant
itself is excluded, or the broker would deny the connection whose next
message is `Complete`.

The accept path takes pending callers and live grants under one
registry lock. It checks each copy, skips unused service metadata and
releases the lock before reading procfs. It moves the matched grant
from the snapshot into the connection. Failure to store the snapshot,
reap decisions or ancestry chain yields an unknown identity. The
broker applies reap decisions only after recording the full set.

The broker builds procfs paths in space for the fixed prefix and the
full signed pid or descriptor number. It reads each stat and pidfd
record to EOF before parsing. Ordinary records fit on the stack.
Longer ones use checked growth, with no size cutoff. Refusal of that
storage denies the lookup or registration. It cannot prove a process
is gone, reap its registration or consume a pending token.

The broker writes each registration token into the caller's fixed
buffer and retains it inline in the pending entry. It reserves that
entry before publication and a live entry before consuming the token.
If either reservation fails, that connection closes. A pending
registration remains available to the same proved caller until the
usual deadline. Ordinary refusals use no registry storage. The broker
formats the reason into a fixed buffer only when a reply was requested.

The deadline is swept by `Register` and by `Complete` as well as by
`resolve`. Without that a token older than the deadline completes
whenever no `resolve` happened to sweep it first, which makes the
deadline a property of traffic rather than of time.

`Register` sweeps BOTH sides of the ceiling, pending and live. Otherwise
it is a one-way ratchet: 64 abandoned registrations, or 64 instances
whose jails exited without any connection ever arriving, refuse every
later launch until some connection happens along.

An expiry is fail-CLOSED only because of an invariant that lives in
another component: `Complete` then finds no token, and
`applications/bus.md` requires stage 1 to refuse to proceed without one.
A stage 1 that ignored a failed `Complete` and launched anyway would
produce an application the broker has no record of, which resolves
`Unconfined` — full portal access for the process that is certainly
confined. That is the single most important thing for td-jail to get
right, and it is why the expiry logs rather than passing quietly.

**The peer's own pid is proved by a pidfd, and this is how.** The walk
validates every ancestor edge and says nothing about its own starting
point. `SO_PEERCRED` cannot supply one. The kernel samples peer
credentials at `connect(2)` and holds a `struct pid` reference — which
keeps the struct alive without reserving the number, so `free_pid`
returns the number to the allocator when the connecting process is
reaped and `pid_vnr` still reports it. A peer that connects, passes its
socket to a sibling and exits can therefore have its pid recycled before
the broker reads it, with the delay under the peer's control through the
listen backlog. The walk would then describe whichever process now holds
that number, and the dangerous direction is a confined peer resolving
`Unconfined`.

So the broker takes the pid from `SO_PEERPIDFD` instead — a second
value-pinned `getsockopt` option, recorded in `unsafe/td-busd.md`.
**The argument is liveness, not reservation.** A pidfd cannot be
recycled as a HANDLE, but its NUMBER can. Holding a pidfd across a reap
does not stop the pid being handed out again, which is measured rather
than reasoned about. What the descriptor buys is the ability to ask:
`/proc/self/fdinfo/<pidfd>` reports the pid while the process is alive
AND while it is a zombie, and `-1` once it has been reaped — and a reap
is exactly what has to happen before a number can be reused.

Hence the rule, and **both halves are load-bearing**: read the pidfd
before the walk, to learn which pid to start from and to refuse a peer
that has already been reaped; read it again after every `/proc` read that
an ANSWER rests on, and require the same pid. The qualifier is exact: a
lookup that refuses part-way — an instance the sweep could not read, a
broken chain — returns before the second read, and is refused on the
strength of having read something it could not vouch for rather than on
any conclusion drawn from it. The second read is the one the
soundness rests on — if the pidfd names the peer at the end, the peer was
never reaped in between, so its number was never free, so every `/proc`
read taken while the lookup ran was a read of this peer. One read alone
does not get there: the peer can be reaped and its number reused between
that read and the walk, and the walk's own re-read of hop zero would then
find the impostor's start time unchanged and pass. The check applies to a
`Jailed` answer as much as to an `Unconfined` one, since a recycled pid
that lands on a registered instance misattributes one application's
connection to another.

A kernel without `SO_PEERPIDFD` (below 6.5; td pins 7.x) answers
`ENOPROTOOPT`, which is `Unknown` — denied — rather than an accept
failure. Refusing the CONNECTION would take the session bus down
entirely, and would do it to the compositor and the terminal as readily
as to a jail.

**The two registration calls are told who is calling the same way, and
the pending record is a pid AND a start time.** Handed
`SO_PEERCRED.pid`, `Register` and `Complete` would let a recycled number
open a registration in somebody else's name, just as it would
misdescribe a connection — and `Complete`'s "the same process that
opened it" rule would compare two numbers across a gap the registrant
need not survive. The gap is not removable:
`applications/architecture.md` closes every descriptor above stderr
between the phases, so the two calls necessarily arrive on different
connections. That is what makes a number the wrong instrument for the
comparison rather than merely an imprecise one.

Two rules, and neither is sufficient alone. First, the broker takes
the caller's pid from a fresh `SO_PEERPIDFD` at each of the two calls
and refuses a caller it cannot identify; that covers a registrant which
has already been REAPED, whose stale number the socket still reports.
Second, the record stores the registrant's start time and phase two
compares it; that covers a registrant whose number has already been
handed to a live process, which the liveness oracle by itself would
identify quite correctly as somebody — just not as the process that
opened.

**What the pidfd buys at a registry call is liveness and not a different
number.** `SO_PEERCRED` and `SO_PEERPIDFD` render the same
`sk->sk_peer_pid`, so whenever the descriptor names a pid at all it is
the pid the socket already reported. The difference is what each can be
asked: the socket keeps reporting its number after the process behind it
has been reaped and the allocator has handed the number on; the
descriptor says whether that has happened. "Reaped" and not "exited" is
exact — a zombie's `fdinfo` still reports its pid, which is right,
because an unreaped pid is an unavailable pid and availability is the
only property at issue.

**The start time is read inside the same two-read bracket the walk
uses.** The broker reads the pidfd, reads `/proc/<pid>/stat`, and reads
the pidfd again requiring the same pid; only then is the pair a caller.
One read is not enough for the reason it was not enough for the walk:
the peer can be reaped and its number reused between the pidfd read and
the `stat`, and phase one would record the impostor's start time — while
the peer that transferred its socket away before dying still has a
controller on the other end to take delivery of the token. Both later
checks would then agree with each other about a process that was never
this connection's peer. The registry therefore reads no `/proc` entry
for its own caller at all; it is handed a pair, because a read outside
the bracket cannot say whose entry it read.

**The pending-registration rule matches that pair too.** A registration
in flight denies `Unconfined` to the registrant's strict descendants,
and matching the registrant by number alone would hand that lever to
chance: a registrant that ended with its registration open would deny
every descendant of whichever process next received its number, for the
rest of `PENDING_LIFETIME` and without that process having registered
anything.

A kernel without `SO_PEERPIDFD` refuses LAUNCHES and not merely
identity. `Register` and `Complete` are refused along with everything
else the descriptor is needed for, and `applications/bus.md` requires
stage 1 to refuse to proceed without its token, so on such a host no
jailed application starts. That is the fail-closed direction and it is
stated rather than discovered: td pins 7.x, and a broker that cannot
tell one process from another should not be recording which application
a process belongs to.

The pid `Complete` NAMES — stage 2's — stays a bare number, and soundly.
A registrant may only name a process whose parent it currently is, so a
stage-2 number that was reaped and reused can only be reused by another
of the registrant's own children. The worst available is mislabelling a
process it already owns, rather than a reach into somebody else's.

**td-jail performs this protocol, and every application the image starts
at boot does it.** Every jailed application is a registered instance and
reports `td.AppId`. A deployment application UID outside a jail is a
registration-only `Launcher`; ordinary human-UID processes with proved
unconfined lineage remain `Unconfined`. The stock policy fixes installed
names and grants for each assigned execution UID. A launcher may register
only its own name; the human owner cannot register an application.
Confined callers cannot register another instance.

**What the launcher sends is fixed by its own grammar, not by anything
the application controls.** The **app id is the application's td name** —
already the launcher key, the store path shape and the state directory —
so the bus credential names the same thing the rest of
`applications/packages.md` does instead of introducing a second
identity. td-jail's `validate_application_name` and td-busd's
`valid_application_id` are the same language written twice (the gate
admits a sibling roster crate by path; folding the copy is its own
reviewed change); a td-jail test reads BOTH of td-busd's ceilings out of
that crate's source rather than restating them, because a name this side
accepts and that side refuses is a launch that fails at boot and nowhere
earlier.

The **instance name** is that app id, a dash, and sixteen hex characters
of fresh randomness. It names a LAUNCH rather than a program: two windows
of one application are two instances, and the broker refuses a name a
live instance already holds. Hence random rather than the pid — a pid is
unique only among live processes, which is the property this section
spends its length not relying on. It is deliberately not the stage-2
proof token: that token is a one-shot secret, an instance name is an
identifier the broker compares and quotes back in its refusals, and a
secret spent as a name stops being one.

The **service list is empty**, and that is the honest statement rather
than a placeholder. Predeclared names are for app-local activation, which
remains absent and is separate from both well-known-name ownership and
supervised portal startup. `RequestName` and the permission file's exact
`own` entries exist; the empty service list says only that td-jail
starts no app-local D-Bus service.

**Both orderings in the list above are pinned by a source-level test**,
in `td-jail/src/main.rs`'s confinement module, because no type expresses
either. What phase one must precede is the SPAWN: the pending
registration has to exist before anything inside the jail can connect.
Putting it before the `unshare` as well is the cheap half — a refused
registration then costs no namespaces, no mounts and no child to reap.

A registration opened after the `unshare` would still name a pid the
broker can see: `unshare(CLONE_NEWPID)` does not move the caller, the
identity map keeps the launcher at uid 1000, a pathname AF_UNIX socket
is indifferent to a new network namespace, and stage 1 keeps the old
root — which is the same set of facts that lets phase two open a fresh
connection at all.

**Phase two cannot rely on a helper thread.** The facts above -- that
stage 1 keeps its pid, its uid and its old root across the `unshare`, so
it may open a fresh connection for phase two -- are all true, and one
more fact makes them insufficient: after `unshare(CLONE_NEWPID)` the
kernel refuses `CLONE_THREAD` outright, because `copy_process` requires
`pid_ns_for_children` to equal the caller's active pid namespace and the
`unshare` has just made them differ. td-jail's connect deadline is a
helper thread, and `std::thread::spawn` PANICS rather than returning an
error when the kernel refuses.

This applies to anything guarded this way: libtest runs each test on a
spawned thread even at `--test-threads=1`, so a cargo test process is
already multithreaded and `unshare(CLONE_NEWUSER)` refuses it with
`EINVAL`. The whole namespace transition is therefore unreachable from
an in-process test; only the real launcher, or a purpose-built
single-threaded binary, gets there.

The deadline is what gives way. `within` attempts the helper with
`Builder::spawn`, which returns an error where `thread::spawn` panics,
and runs the work inline when the kernel refuses -- with the work parked
in a slot so a refusal hands it back rather than dropping it.
Discovering the refusal at the spawn itself, rather than predicting it
with a throwaway probe thread, leaves no window between the question and
the act.

**Nothing bounds a phase-two connect.** The jail unit's readiness
deadline is not a backstop: td-svc marks a unit whose `ready=` never
succeeds as failed, which settles ordering so dependents proceed, and
neither signals the process nor schedules a retry -- so `restart=always`
has nothing to restart -- while a compositor launch has no readiness
deadline at all. A stage 1 blocked in `connect` therefore stays, with
its stage 2 alive and blocked reading the proof pipe.

Phase two's deadline cannot work, because the helper it needs cannot
exist after the unshare, so every phase-two connect runs inline. Closing
it needs `socket(2)` and `connect(2)` -- or `fcntl(2)` -- added to the
`unsafe/td-jail.md` roster, or a connection opened before the unshare
and held across the spawn, which `applications/testing.md` forbids for
the reason it gives: the channel that completes registrations must be
absent before stage 2 exists, not merely close-on-exec. A liveness
residual does not buy a weakening of that. Phase two after the proof
write is the one that is genuinely a race, and one that passes every
test on an unloaded machine. The test asserts the positions of
`bus::register`, `sys::unshare_namespaces`,
`close_inherited_descriptors`, `command.spawn` and
`proof_writer.write_all` within `launch_application`, over a copy with
comments stripped, and that the refused-completion branch kills, reaps
and returns.

**The application's supervision edge.** `[firefox]` is ordered
`after=busd` without `requires=busd`; it is a unit that genuinely needs
a WORKING broker rather than merely a bound socket, and `requires=busd`
is wrong for the reason recorded in the recipe: td-svc cannot
distinguish a `restart=always` daemon inside its backoff from a
permanently failed one, so one busd crash in the boot window would
permanently kill the application tier of a machine whose broker
recovers a second later. Firefox's own `restart=on-failure` is what
recovers. The boot gate is an end-to-end test of this protocol: Firefox
cannot reach the screen without having registered.

**Routing is directed or matched broadcast.** A message naming a
`DESTINATION` that is a unique name on this bus is delivered to it; one
naming a name nobody owns is refused with `NameHasNoOwner`; one with no
`DESTINATION` splits by TYPE. A signal without one is offered once to each
permitted connection whose bounded match-rule set selects it; a method CALL
without one gets the opposite treatment: the caller is waiting on a
serial that no route can answer, so it is told `NotSupported` rather
than left to time out.

**`SENDER` is rebuilt, not relayed, and the body is copied.** The broker
re-encodes the header with the sending connection's unique name in
`SENDER` — a client-supplied one still disconnects, per the rule above —
and copies the body byte for byte rather than re-marshalling it. A broker
has no business re-encoding a payload it does not read: re-marshalling
would round-trip correctly for everything this codec writes and would
silently change any encoding the specification permits but this writer
does not choose, and it would cost the whole body twice. The sender's
`serial` is preserved, because it is what the sender will match a reply
against.

**A message carrying descriptors is delivered only with them.** The
broker forwards the ordered descriptor array together with the restamped
bytes and preserves its `UNIX_FDS` header. Both sender and recipient must
have negotiated descriptor passing. If the recipient did not, a directed
method call gets `NotSupported` and a signal is omitted for that recipient;
the broker never delivers a body whose `h` values index a stripped array.
The frame-bounded receive is described in the syscall subsection above.

**One writer per socket.** Each connection has an outgoing queue and a
thread that drains it, which is what makes the byte ceilings above a
queue rather than a blocking write: a sender appends and moves on, and a
peer that will not read fills its own queue instead of stalling whoever
wrote to it. The handshake's `OK` line goes through that same queue.
Writing it from the reading thread and routed messages from the writer
would be two writers on one socket, kept apart only by the order things
happen to occur in — a bug that would appear the first time a peer was
busy and never before.

The ceilings themselves are: a per-connection byte ceiling of one whole
maximum message, a bus-wide ceiling of four of those, and a message
COUNT kept as the secondary guard against many tiny frames. Reaching the
per-connection ceiling tells the SENDER `LimitsExceeded`; reaching the
bus ceiling disconnects the largest consumer and logs it as the distinct
broker-level diagnostic.

Before the handshake the connection budget admits the shared outbox.
Refusal closes only that socket, before publishing a name or starting
a writer. The directory, writer and senders borrow or share the outbox
without new allocations. Its storage stays charged to the connection
until the last handle is dropped.

The outbox reserves a slot before taking a recipient descriptor share
or charging the bus for bytes. If growth fails, the sender still owns
the frame and every earlier frame stays queued. The broker logs the
storage failure without building a wire error or evicting the largest
consumer. A signal or a call requesting no reply can be dropped. If a
call needs an answer, the broker removes the pending record and ends
the waiting caller's connection. The same caller is woken for shutdown
if the answer itself cannot be queued after its record was consumed.
The usual bounded flush gives earlier frames a chance to go out.

**Reaching the per-connection ceiling does NOT disconnect the
recipient.** The sender chooses when it fires: the ceiling is one whole
maximum message, so two maximum messages back to back exceed it BY
CONSTRUCTION — the first is still in the writer's hands when the second
arrives, however promptly the recipient reads. Disconnecting the
recipient would let any peer evict any other with two frames, and
`ListNames` hands every unique name to every caller, so one application
could walk the bus and evict every other application at no cost to
itself. That is a worse denial of service than the one the ceiling
exists to prevent, and it is the same argument the bus ceiling is
written from — *a ceiling an attacker aims at everyone else is not a
bound* — applied to the case that is aimed at someone else by
definition. The recipient's memory is still bounded by its own ceiling,
and a peer that genuinely never reads is removed when it becomes the
BUS's largest consumer, which is the right test because it compares
peers rather than trusting whoever wrote last.

Three rules about those ceilings are the same point in different
places: **a bound on a queue is not a bound on memory.**

First, the empty-queue exception applies to the per-connection ceiling
ONLY. Applied to the bus ceiling too it stops being an exception and
becomes a multiplier, since every queue is empty at some moment.

Second, **the charge lasts until the bytes are ON THE WIRE AND FREED,
not until the frame leaves the deque, and not until the socket is shut
down.** Uncharging a frame when the writer takes it would let a writer
blocked in `sendmsg` against a peer that has stopped reading hold a
whole maximum message that no counter knows about — and the queue it
came from would look empty, so the exception would admit another: the
same multiplier rebuilt one frame lower down. What a connection is
holding, what the remedy weighs when it picks the largest consumer, and
the message COUNT backstop all count the in-flight frame. Reclaiming
those bytes at `close` would be earlier still: `close` releases the
SOCKET, and the blocked `sendmsg` has to return before the allocation is
freed. Budget released in that window is real budget against memory
that is still live, so only the writer gives it back — and the bus's
remedy waits, briefly and boundedly, for the writer of the connection it
just closed, because otherwise it reports success having freed nothing
yet.

Third, **the remedy runs wherever the condition is seen, and it names a
real consumer.** Run only on the routing path, it would turn a bus
overflow into a failure of whoever was calling — four peers that stop
reading fill the budget and the next INNOCENT peer to call a bus method,
or the next connection to reach its `Hello` reply or even its `OK` line,
is the one disconnected while the four sit there. A ceiling that an
attacker aims at everyone else is not a bound. Every append applies the
remedy and retries once, and the frame is handed back rather than
cloned, because cloning a 16 MiB message to retry it doubles the memory
at the moment there is least of it. The largest consumer is also
re-read before it is acted on: sampling each queue under its own lock
cannot be one consistent snapshot without holding every queue lock at
once, which is a far worse lock-ordering problem than the unfairness it
would fix — but the one outcome worth ruling out is disconnecting a peer
that is holding nothing, and a re-read rules it out. The victim is
chosen under the directory lock and dealt with without it, so the
bounded wait above does not stall every other route on the bus.

The relay borrows the incoming body and measures the new frame,
including header alignment, before reserving storage. It revalidates
the full body against the signature and byte order without collecting
another argument list. The body is copied once into the outgoing frame.
A 16 MiB body therefore needs one additional frame in the sender's
thread before queue accounting. If the reservation fails the broker
cancels a new pending call and closes the caller that would wait for
an answer. For an already claimed reply the waiting caller is woken
and the replier remains connected. An unsendable signal is dropped.

**What a connection costs is two descriptors and two threads**, not one
of each: the writer needs its own handle on the socket, and the reader
blocks in `recvmsg` while the writer blocks in `sendmsg`. The
connection-ceiling arithmetic elsewhere in this section still describes
one apiece.

**The pending-reply table** closes the integrity half. The availability
half is closed for a callee that DISCONNECTS and open for a callee that
stays connected and never answers; the residual paragraph below says so.

A departing connection leaves the directory and sweeps its outstanding
calls under one lock. The broker tries to send each waiting caller
`org.freedesktop.DBus.Error.NoReply` with the original serial. The
sweep keeps other calls in place. If the broker cannot reserve the
body, frame or queue slot for a `NoReply` notice, it logs the failure
and wakes the caller for shutdown while preserving earlier messages
for delivery. The same rule applies to a `NotSupported` reply when
the caller did not negotiate descriptor passing. A failed reservation
for an ownership announcement is logged too. The name still passes to
the next claimant or is released.

The integrity half, which is the more serious one. Without tracking
which call is outstanding to whom, any peer could send a `METHOD_RETURN`
or an `ERROR` carrying an arbitrary `REPLY_SERIAL` to any other peer —
and libdbus and GDBus both match a pending call by serial without
checking who the reply came from, so peer B could answer a call A made to
C and A's client library would hand the answer to A's caller. A reply is
carried only when the table says this connection is the one that call
was routed to. A serial is answered ONCE, since a second reply bearing
it is as forged as a first from the wrong peer.

A forged reply is DROPPED, not refused: there is no reply to a reply, so
there is nothing to carry an error on, and the sending connection stays
open because a forged message is a bad message rather than a bad peer.

A caller may not have two calls outstanding on one serial. The
specification asks for that anyway — a serial is unique among a
connection's undelivered messages — and the table needs it, because with a
duplicate allowed `(caller, serial)` stops naming ONE call: two answers
carry the same `reply_serial` to a client that cannot tell them apart, and
un-recording an undelivered call could remove the wrong entry and leave a
live one untracked. A caller that reuses an outstanding serial gets
`InvalidArgs`.

The bound is `applications/bus.md`'s `128 pending replies`, charged to
the CALLER and REFUSED rather than trimmed. Charged to the caller
because a callee cannot decline to be called, so charging the callee
would let one peer exhaust another's share by calling it. Refused rather
than trimmed because dropping an old entry to make room would un-track a
call that is still outstanding, sending its caller back to waiting for
ever — the exact failure the table exists to remove, reintroduced by the
mechanism meant to bound it. A caller at its bound gets
`LimitsExceeded`.

**Well-known names** have the specification's three flags and its four
answers, the reservation, and a bound on both how many names one
connection may hold and how many connections may want one name.

`RequestName` answers `PRIMARY_OWNER`, `IN_QUEUE`, `EXISTS` or
`ALREADY_OWNER`. `ALLOW_REPLACEMENT` and `REPLACE_EXISTING` have to agree
before a name changes hands, and a displaced holder goes back to the FRONT
of the queue unless it asked not to be queued — so a name handed over and
handed back returns to whoever had it rather than to whoever asked longest
ago, and a holder that said it would not wait does not start waiting because
somebody took its name. A caller that cannot be given a place — because it
declined one, or because there is no room left — is told `EXISTS`, which is
the truthful answer in both cases: the name is taken and this caller does not
have it. Inventing a fifth code would tell a client library something it has
no branch for.

Claims and handover notices store the broker's unique peer names inline.
The prefix `:1.` and ten decimal digits cover every 32-bit peer number.
The broker reserves the queue space and copies the well-known name for
each notice before committing a change. If storage is refused, it
disconnects the requester with a static diagnostic. Ownership and wait
order remain unchanged until the usual disconnect sweep. A portal
replacement prepares every notice before the first revocation. A
refusal leaves the old grant in force and the activation token available
for retry.

A REPLACEMENT is not refused for want of room, because a queue full of
bystanders must not be able to freeze a handover two peers have agreed on. It
does not grow the queue either: the displaced holder keeps its place only if
there is a place to keep, and is otherwise dropped from the queue while still
being told it lost the name. The bound holds; what gives way is the courtesy
of being re-queued.

Both bounds are charged on every path that ADDS this connection to a name,
including taking it from its holder. Charged only on the queueing path,
they would let a peer at its limit go on collecting names by displacing
consenting owners.

`ReleaseName` answers `RELEASED`, `NON_EXISTENT` or `NOT_OWNER`. Leaving a
QUEUE is a release and answers `RELEASED`: the specification's distinction is
between "not yours" and "nobody's", not between owning and waiting.

A well-known name ROUTES, which is the whole use of holding one, and every
lookup resolves through it: `GetNameOwner` answers the HOLDER's unique name,
`NameHasOwner` and `ListNames` account for held names, and
`GetConnectionUnixUser`/`GetConnectionUnixProcessID`/`GetConnectionCredentials`
answer about whoever is behind the name. The destination a caller wrote is
not rewritten on the way — a name is how the caller addressed it and the
`SENDER` is the broker's word about who answered.

For `ListNames` the broker selects visible unique and well-known
names under one directory lock, including the current primary holder
of each visible service. It checks storage for just those spans and
their text before copying. A failed snapshot or application ID copy ends just the
requesting connection with a static diagnostic. It publishes no partial
directory or credentials.

For its own method replies and errors, the broker reserves both the
body and its frame. It sizes `ListNames` from the visible entries only.
For changes to grants, names and matches it reserves requested success
replies before the change. A failed reservation closes the caller
without publishing a partial answer. Queue admission remains separate.

A call is recorded against the connection the broker RESOLVED rather
than the name the caller wrote, so a reply from the holder still claims its
record and a holder's departure still sweeps the calls made to its name.

`NameAcquired` and `NameLost` are DIRECTED signals, each to the one
connection it is about, so they need no subscription and land with the
machinery this broker already has. They are best effort, and the cost of
that is worth stating: they are state-machine signals rather than news, so a
peer that misses `NameLost` goes on believing it holds a name that now routes
elsewhere. Nothing better is available — the sweep runs from `Drop`, where
there is nowhere to report to, and disconnecting a recipient for being
behind is what the budget remedy above exists to avoid, since it did not
choose when this fired. A failure is therefore LOGGED as a broker-level
condition: reaching it means a peer's view of the bus and the bus's view of
it have parted. `NameOwnerChanged` is the subscribed broadcast form of the
same news. It is filtered per recipient by the subject name,
which is the subscription-shaped version of the `see` question.
The broker encodes the signal once, checks storage for the arguments
used in matching and numbers each copy on the recipient's stream.

Match rules are installed and charged only after all parser and
connection storage is available. A failed reservation while adding or
removing a rule ends that requester's connection. A malformed rule
with no reply requested needs no diagnostic buffer. Before broadcasting,
the broker selects the full set of eligible recipients under the
directory lock. It borrows the sender's names in one stack slot per
name the existing connection ceiling permits. If recipient selection
runs out of storage, the signal is dropped and logged. A refused
frame copy skips just that recipient. The last eligible recipient
can take the original frame.

**A grant of a NAME is a grant of everything its holder serves**, and that
is worth stating because it is the shape of every destination-based bus
policy including `dbus-daemon`'s. The filter asks whether the caller may
address the name it wrote; the broker then routes to whoever holds it, and
the recipient dispatches on object path and interface without consulting the
destination. So a sandbox permitted to address `org.freedesktop.portal.*`
can reach ANY interface the portal's connection serves, not only the portal
ones `applications/bus.md` enumerates. Three things bound it today. The
holder of a portal name will be the connection a supervisor registers as
the portal, which is a td-owned program rather than an arbitrary peer.
Nobody can hold a portal name without that capability. And a holder's
UNIQUE name is an alias only while it holds a well-known name the
sandbox may address; losing the name atomically loses that alias.
Narrowing the grant to an interface set is a real option and a separate
decision: it has to keep `Peer.Ping` and `Introspectable.Introspect`
working, which every toolkit calls.

**Seeing a name includes learning who holds it.** `GetNameOwner` answers
with the holder's unique name to any caller that may `see` the name asked
about. The same current-holder alias is visible and addressable when the
caller may see and talk to at least one well-known name that connection
currently holds. That is deliberate: a client must resolve a name to match
the `SENDER` of replies and signals, and portal Request and Session traffic
may be directed to the unique sender it learned. The authorization, ownership
check and route share the directory lock, so a connection that loses the
well-known name loses the alias before another message can route through it.

**The alias does not carry credentials.**
`GetConnectionUnixUser`, `GetConnectionUnixProcessID` and
`GetConnectionCredentials` do not follow a visible well-known name to its
holder and do not admit the holder's unique alias. A peer may ask about its
own unique name, and a holder asking about its own well-known name is answered
about itself; another application or the portal remains absent to those
queries. The host pid this design's identity story rests on therefore stays
withheld even though the routing identity is usable.

**A sandboxed application owns the names its permission file grants it,
and nobody at all may own a reserved one.** `applications/bus.md`'s
default sandboxed policy owns no name; the widening is the `[Session Bus
Policy]` `own` entries, and those reach the broker. `td.Jail1`'s
`Register` carries them as a fourth argument — `Register(s instance, s
app_id, as services, as owned) -> s token` — beside the predeclared
service list they are deliberately NOT merged with: `services` names
what an instance may activate on its own listener and `owned` names what
it may take on the session bus, and a registration that confused the two
would grant ownership of names an application only meant to answer for.
They are graded on arrival as well-known names or
`applications/packages.md#what-a-package-is` suffix grants, bounded at
32, and recorded on the instance.

The grant travels with the IDENTITY rather than being looked up when a name is
asked for. Identity is resolved once at accept and never recomputed, and the
instance record behind it is swept as soon as its process ends — so a second
lookup at `RequestName` time could find the instance gone and silently drop a
grant the connection still holds, or find a different instance that registered
the same name in between. One walk answers about one instance and the grant is
part of that answer.

They are exact names or the one suffix form
`applications/packages.md#what-a-package-is`'s key rule admits. A grant
of `org.mozilla.firefox` is not a grant of
`org.mozilla.firefox.Anything`; a grant of `org.mozilla.firefox.*` is,
and is not a grant of the bare base. One shared predicate,
`app_policy::grant_covers`, decides both owning and addressing, and
`app_policy::owned_grant` grades a suffix grant wherever one is
recorded: the deployment table, `Register`'s owned list and the engine's
permission parser. `may_own` still refuses a reserved name before it
consults any grant. The form exists for names an application derives at
run time. Firefox's remote-control name appends an encoding of its
profile, and the portal's `OpenURI` (`applications/portals.md`) hands
links to the instance that holds it, so the Firefox package grants
`org.mozilla.firefox.*`; td-web's link intake takes `org.td.web.p<pid>`,
else a name made from its unique name, for the same portal, so the `web`
package grants `org.td.web.*` (td-web/DESIGN.md §7). MPRIS's
`org.mpris.MediaPlayer2.firefox.instance<N>` is expressible the same way
but is not granted: media keys and player integration remain unbuilt.

A suffix grant reaches a namespace, and that reach is stated rather than
implied. Because `own` implies `talk`, the jailed holder may address every
name under its base, including one an unconfined same-uid process holds,
and an unconfined process may itself take a name under that base, as it may
take any unreserved name. Neither is an escape from the jail, but it means a
name under a suffix grant is not evidence of who holds it: a consumer such as
the portal's `OpenURI` must resolve the holder and require the broker to place
it in the granted application before calling it. The reach runs the other
way too: an unconfined same-uid process may call the holder, so td-web's
intake takes a link only from the present owner of the portal's reserved
name.

**An `own` entry carries the `see` and `talk` it implies.** `BusAccess`
is an ORDERED capability — `own` allows `talk` allows `see` — so a file
that grants a name has already granted the right to look that name up
and to address whoever holds it. Reading `own` as ownership alone would
have the broker send a peer `NameAcquired` for a name and then answer
`NameHasNoOwner` when that same peer asked about it, with `ListNames`
omitting it: the broker contradicting a fact it had just stated, which
is the failure the per-caller filter's own rules exist to avoid. The
grant does not depend on currently HOLDING the name, because it is the
permission file that confers it and a caller queued behind a holder has
to be able to reach it.

Standalone `see` and `talk` entries — for names the file does not also grant
`own` — parse and are refused by `td-jail` with a named reason. Widening what
a sandbox may address BEYOND its own names is a decision about the imported
services `applications/packages.md#the-firefox-platform-stop-line` lists
rather than a mechanism this file is waiting on, and admitting those
entries before that decision would let a permission file claim a grant
nothing applies.

The count of `own` entries is charged where the file is graded, not only
at the wire. A permission file may carry 128 session-bus rows and a
broker records at most 32 names per instance; without a rule at the
grader, a 33-entry file would launch and fail with the broker's wire
reader saying a list "cannot be read", which names neither the file nor
the ceiling.

The reservation covers `org.freedesktop.DBus`,
`org.freedesktop.portal.*`, `org.freedesktop.impl.portal.*` AND the two
bare namespace roots `org.freedesktop.portal` and
`org.freedesktop.impl.portal`. The roots are legal well-known names, and
the permission parser refuses an application that asks to own one, so a
broker that allowed them would have the two graders state different
rules with the broker the weaker. Nothing is reachable through a bare
root, since D-Bus has no hierarchical routing; the reservation keeps a
namespace root from being held by an arbitrary peer.

It holds against EVERYONE, including the
unconfined callers this design otherwise leaves unrestricted and including a
permission file that names one — which is the point, since an unsandboxed
same-uid process claiming `org.freedesktop.portal.Desktop` after a restart is
precisely the caller the reservation exists to refuse. It is refused twice
independently: once where a registration would record it, so a file that
claims it fails at launch rather than at first use, and once where the name
would be taken, which is the refusal that holds if the first is ever bypassed.
The crossing is explicit and narrow. A root, unconfined supervisor calls
`td.Portal1.Prepare(as names) -> s token` at `/td/Portal1`; the list is
bounded to the same 32-name ownership ceiling and contains distinct exact
members of the public or implementation portal namespaces. A failure to
reserve the new name list leaves the pending preparation intact. The
broker holds the 32 hex digits of the token inline. The broker proves
the supervisor from its socket and retains that process's pidfd with the
token. The intended portal child then calls
`td.Portal1.Activate(s token) -> ()` from its own connection. That connection
is pidfd-bracketed, and activation succeeds only while the retained
supervisor is still the same live process and the caller is its direct child.
No peer-supplied pid selects the portal process.

Successful activation atomically replaces the active process-and-name grant
and removes every owned or queued reserved-name claim the replacement no
longer authorizes. A hung predecessor therefore cannot keep the service, and
a queued predecessor cannot be promoted later. Only an unconfined connection
proved to be the activated `{pid, starttime}` may claim an exact granted name
through `RequestName`; that capability check and ownership change are one
directory operation. Pid reuse and an ordinary same-uid peer inherit neither
the capability nor a queued claim. The bare namespace roots never cross the
reservation. The root `td-portal supervise` process calls `Prepare`,
retains that connection, and starts the direct uid-991 child which calls
`Activate` before `RequestName`. The exact Settings name is therefore the
first system-image consumer of this broker substrate; later portal interfaces
reuse it.

**A callee that never answers is still not bounded in TIME.** An entry
leaves the table when the call is answered, when the call could not be
sent, when the callee departs, or when the caller does. Nothing expires
it. A callee that stays connected and simply never replies therefore
leaves its caller waiting for ever — the failure this table was built to
remove, in the one shape the table does not see — and holds the caller's
128 places for the life of the connection, after which that caller can
call nobody. `dbus-daemon` has `reply_timeout` for exactly this. A clock
is a larger change: it needs a timer source the broker does not have, a
decision about whose clock, and an answer for a callee that is slow
rather than silent.

**An entry lives exactly as long as the call does**, and getting that
wrong reintroduces the failures the table exists to remove.

Resolving the destination and recording the call are ONE act under the
lock a departure also takes. Two acts leave a window: between a lookup
that found the callee and a record written after it, the callee can go,
its sweep runs over a table that does not mention this call yet, the
record lands behind the sweep, and the caller waits for ever on a
connection that has gone — with the entry holding its share of the bound
until the caller itself departs.

The broker stores the caller and resolved destination inline in each
record. Both are broker-issued unique names of the form `:1.<u32>`.
If the broker cannot grow the table under the directory lock,
it closes the calling connection with a static diagnostic before
forwarding anything. Earlier records are intact until the usual
disconnect sweep.

The record is written BEFORE the message is queued, because the callee's
reader is a different thread and may answer the moment the frame lands in
its outbox; so every path that fails AFTER the record has to undo it. A
relay can fail because the message cannot be re-encoded, because the
recipient is behind, because the bus is at its ceiling, or because the
recipient has gone. Each of those un-records the call. Left in place the
entry would be a call nobody will ever answer, and since a relay can fail
for reasons a THIRD peer caused, one peer could otherwise spend another's
whole allowance and leave it unable to call anyone.

The callee is recorded as the unique name the broker RESOLVED, never as
the name the caller wrote: recording the written name would test a reply
from the owner against a name the owner does not answer to — every
genuine reply dropped, and every one of those calls invisible to the
departure sweep, which looks for the departing peer's unique name. A
test covers both halves: a call by name is answered by its holder, and a
caller waiting on a name is told when its holder departs.

**What may be SENT, beside who may be addressed.** The `see`/`talk`
filter decides who a peer may address; message type decides what it may
send them. A confined peer may CALL the portal, per
`applications/bus.md`'s default. It may not originate a directed SIGNAL:
`applications/bus.md` grants a sandbox the right to call portal members
and to RECEIVE the portal's replies and directed signals, and a signal
aimed at the portal is the reverse channel, which nothing asked for and
no toolkit uses. A directed signal from a confined peer is dropped in
silence, the same answer a broadcast gets. A reply is neither — it is
governed by the table above rather than by either rule.

Together these are what make the talk set safe to widen: the widening
admits calls to a name's owner rather than arbitrary traffic aimed at
it.

**A message can be legal to send and impossible to relay.** The broker
inserts a `SENDER`, and the cap on an incoming header-field array is the
same number as the cap on an outgoing one — object paths have no length
bound of their own — so a message whose fields sit within a couple of
dozen bytes of the ceiling cannot be re-encoded for delivery. It is
refused with `LimitsExceeded` and the sender stays connected. Giving the
incoming array explicit headroom for the field the broker will add would
close it properly, and is a change to what td-busd accepts rather than
to how it relays.

**A pid the kernel cannot report is not a name that has no owner.**
`SO_PEERCRED` answers 0 for a pid that does not exist in the reader's
namespace. That is what a jailed peer reading the BROKER's credentials
sees; the broker, in the init namespace, is told every peer's number, so
on its side the case is defended rather than expected.
`GetConnectionUnixProcessID` answers `UnixProcessIdUnknown` for it and
`GetConnectionCredentials` returns the entries it can fill — `UnixUserID`
without `ProcessID` — because an absent entry says "not known" where a
zero says "pid zero".

**Foreign interop is checked against three independent implementations**,
because a broker that only talks to its own tests is a codec with extra
steps: sd-bus (`busctl list`, `status`, `call`), libdbus 1.12.16
(`dbus-send --print-reply`), and GDBus 2.86.0 (`gdbus call`) each
complete the handshake, say `Hello` and use the bus's own interface. The
one that exercises ROUTING is a `busctl` call to a parked `gdbus`
connection: sd-bus to GDBus, through td-busd, both `Peer.Ping` and an
`Introspect` that returns a real body — a full round trip in which the
broker is the only td code involved.

## The bus on the image

**The broker is a boot job, and the boot proves it.** `[busd]` runs
`/bin/td-busd run-session` through `td-login
exec-service-as tdb1000`, and its `ready=` is a real `td-busd probe`: a
client that connects, completes `AUTH EXTERNAL` under the uid the kernel
reports for it, and reads back a well-formed `OK <guid>`. A broker that
bound the path and cannot serve it therefore never reaches ready, and
td-svc marks the unit failed rather than reporting it up.

It does not restart it, and the difference is worth knowing before
relying on `restart=always`: a readiness probe that never succeeds
changes the unit's PHASE and leaves the process running, while
`restart=` is evaluated when a process EXITS. So `restart=always` covers
a broker that dies, which is the common case, and not one that is up and
not serving. Nothing re-probes a unit once it has failed that way.

It `requires=seat,td-firstboot`: seat setup and durable identity
enrollment must both succeed. Firstboot prepares the protected broker
runtime before its marker; a missing runtime is a broker startup
refusal. The service stays in its root-owned system cgroup. Its
readiness probe runs as the human, so it tests cross-UID access to the
actual listener.

`/etc/bootsuccess` then probes the RUNNING broker in its health farm and
prints `TD-BUSD-RUN-OK`, which the image oracle requires. What that adds
over `ready=` is a failed BOOT, not a diagnostic: td-svc already logs
`readiness probe did not succeed in time` to the console, and the
broker — which declares no `log=` and so inherits td-svc's stdio — already
puts its own `cannot listen on …` there. Both land inside the tail the
oracle prints. Without the marker a bus which never came up would leave
the boot GREEN, and a deployment marked successful is the thing that is
hard to walk back.

The farm probes the bus alongside sshd, td-util, td-txt,
td-init and td-login. The bus probe reports without voting. It
prints the marker when the probe answers and never sets `healthy=0` when
it does not.

`healthy` gates `td-boot success`, which is what clears the attempt
budget, so a leg with a vote is a lever that rolls the machine back to
`previous` — and unlike sshd's, an application can pull this one, since
the farm's probe is one more client asking for a slot. (td-sshd counts
loopback clients by account, so an application that shares the host's
network, as Firefox does, cannot take the probe's slots;
`td-ssh/DESIGN.md`, "Listener".) An unprivileged
confined process reaching the deployment's rollback decision is a worse
outcome than a bus that is down.

What is kept is the half with no such lever. The image oracle REQUIRES
`TD-BUSD-RUN-OK` on the console, so a build whose bus does not come up
fails at the gate — where there is no attacker, and where the failure is
a broken image rather than a running machine someone else can push over.
The marker is evidence and not a verdict.

The residual is named rather than left implied: a broker that passes in
td-vmm and fails only on a particular machine leaves that deployment
marked SUCCESSFUL. Nothing recovers it either, because the failure mode
is a readiness probe that never succeeds, which sets the phase and leaves
the process running where `restart=` cannot see it. Applications on such
a machine do not start either, since `plan_launch` resolves the bus
socket before it unshares — but they retry rather than being skipped, so
a broker that comes back brings them with it. The console carries both
td-svc's `readiness probe did not succeed in time` and the broker's own
`cannot listen on …`. That is a diagnosable machine and not a
self-healing one, which is the trade accepted here: the alternative is
leaving an application able to roll the system back. A td-svc that
treats a never-ready daemon as a restartable failure would change it;
that is a td-svc change and belongs to `td-svc/DESIGN.md`, not here.

The marker itself keeps a bounded retry that does not depend on the vote.
`healthy=0` is what keeps `/etc/bootsuccess`'s loop sweeping, so without
it the marker would get one attempt and redden the image on a broker
`restart=always` happened to be restarting. The leg counts its failures
instead, and the loop's success gate waits for the
marker while that count is under `BUS_MARKER_GRACE_SWEEPS` — a delay of a
fixed few seconds, never a withheld `td-boot success`, which is exactly
the difference between a retry and a veto.

**What the marker does NOT say.** It is the handshake and nothing more,
because `probe` is the handshake and nothing more. Read a green marker as
*the bus is reachable*, not as *the bus works*.

Each jail launch says `Hello` twice, owns two unique names in turn, and
has the broker's replies routed to it. What that exercises is the
handshake, `Hello`, and the two `td.Jail1` calls. It does NOT exercise a
message routed between two peers, a signal, a match rule, a well-known
name, or a descriptor. Firefox receives the bus address and permission
to own its name, but the first-window oracle does not require it to open
a bus connection. Therefore a boot does not prove lineage association,
`td.AppId`, or browser message routing. Those remain held up host-side
and against sd-bus, libdbus and GDBus, and the portal is what will hold
them up here.

It also checks a PATH and not a pid. The probe has no association with
the unit's process or generation, so what it establishes is that
something at `/run/td-bus/1000/bus` completed the handshake as the login
user — not that the process td-svc supervises is the one that answered.
Only root and the broker UID can replace that path. The probe remains
endpoint evidence, without a supervised-generation assertion.

## The bus inside the jail

**The socket is bound in, always.** `applications/jail.md`'s mount plan,
step 12, says `bus <- bind, ALWAYS (the broker is the policy, not the
mount)`, and the jail does it. `/run/td-bus/1000/bus` is bound read-only
at the jail's own `/run/user/1000/bus` exactly the way `wayland-0` is: a
socket inode made by binding a listener and dropping it, a private bind
over that inode, then a `require_bind_source` at preparation time and a
`require_mount` the confined process checks against its own
`/proc/self/mountinfo` after `pivot_root`. The runtime directory's name
roster is exactly `td-app`, `bus` and `wayland-0`, plus `td-fetch` under
`sockets=fetch` (`applications/updates.md#td-mail-and-td-news`), so any
other entry there is a refusal rather than a surprise.

Read-only costs the app nothing, and it is worth writing down exactly
what it buys. `connect(2)` is unaffected: read-only here is a vfsmount
flag enforced by `mnt_want_write()` on the write paths, not by
`inode_permission`, and `SCM_RIGHTS` is socket-layer and sees no mount
flags at all. It does NOT stop the app replacing the socket — unlink is
governed by the parent directory, which is the jail's own writable
tmpfs; what refuses it is that the path is a mountpoint (`EBUSY`) and
the app has no `CAP_SYS_ADMIN` to unmount it. What `MS_RDONLY` actually
buys is `chmod` and `chown`, which do take a write reference. The broker
owns that inode at UID 992, outside the application's mapping.
Applications cannot change its mode or owner; the read-only bind remains
defence in depth.

**`DBUS_SESSION_BUS_ADDRESS` is checked by value.** The engine puts
`unix:path=/run/user/1000/bus` into every application spec, and it is
the fourth entry in td-jail's environment contract, beside `HOME`,
`WAYLAND_DISPLAY` and `XDG_RUNTIME_DIR`, so a spec cannot name a bus the
jail does not mount. It is checked by VALUE, not by presence: an address
that is well formed and points somewhere else is refused, because the
address is not advice about where a bus might be. It is the name of the
one socket this jail binds.

Both halves are held to one value by something that can notice them
drifting apart. The engine REFUSES a manifest that sets any variable the
jail pins, so a package cannot compile a spec whose only symptom is a
launch failure reported by the sandbox at the far end from the manifest
that caused it. And the td-jail recipe runs `validate_environment_list` —
the contract a real launch runs — over the text the engine compiles, with
a negative case that moves the bus one path over.

**There is no `sockets=` permission for the bus**, and step 12 gives the
reason in five words: the broker is the policy. A per-app switch would be
a second place to say no, in the component with no policy language, about
a question belonging to the component that will have one. What an app may
DO on the bus is the broker's business; that it HAS one is not a question
the mount namespace should answer differently per app.

**The broker draws that boundary per connection.** A confined peer
resolves to a jail identity taken from `SO_PEERPIDFD` at accept; it sees
and addresses the portal, its own name, the names its permission file
grants, and the current unique-name holders of those well-known names.
It may be told credentials only for the broker and itself; well-known
names and a bounded owner queue exist; and a reply is delivered only
against a call the broker actually routed; matched broadcasts are
delivered once and filtered by the same visibility policy. Admission
resolves that identity before taking a place and keys the share on the
registered instance, so one application's children do not each receive
another quarter of the table.

Descriptors cross between negotiated peers, and each queued attachment
is charged to the admission key HOLDING it beside the bus's ceiling, in
two counts a quarter of the ceiling each: the sender's FREIGHT count
while an attachment is unclaimed or in dispatch, each recipient's QUEUED
count once a frame carrying it is queued there. A recipient key at its
queued share costs the sender a `LimitsExceeded` and nobody a
connection; a sender key at its freight share is refused, since nothing
but its own sending fills that count. Only the bus's ceiling, which one
key's two counts cannot reach, relieves the connection holding the most
queued attachments — bounded by the shares and reachable only with
several keys holding at once. The read-only bind does not reach this
because `SCM_RIGHTS` is socket-layer; the charge does. `SO_PEERCRED`
gives the broker a pid in the INIT namespace, and a jailed or unproved
caller is told none, its own included, by either credentials method.

Every one of those was a problem between PEERS, and each has a test that
drives it through the broker. Firefox, `web` and `pdf` are the selected
applications that hold a bus name: web's link intake holds one under
`org.td.web.*` (td-web/DESIGN.md §7), and td-pdf-view's document intake
one under `org.td.pdf.*` (td-pdf/DESIGN.md §8.5). The first-window oracle
drives one peer; `web-link-evidence` drives the portal's call to the second
holder beside Firefox's, a link the human's own unconfined process asked
td-web for (`app=-`), shown in td-web's window and logged as opened for
td-web; `pdf-open-evidence` drives its call to the third, a PDF the same
process asked the portal to open, picked for td-pdf-view on the
compositor's open-with card by the one key the boot's host presses once the
compositor's report says the card would take it, shown in td-pdf-view's
window and logged as opened for pdf. A jailed caller's link to td-web or
document to td-pdf-view, and any message one application's peer routes to
another's without the portal, remain undriven. `mail` and `news`
ship beside them with NO bus policy: they are static td-owned programs
whose one D-Bus client is td-open's and td-secret's portal call, drawing in
td-ui windows of their own and started direct, as Firefox is
(`applications/updates.md#td-mail-and-td-news`). No shipped application
holds the `devices=tty` grant.
Step 12 binds the socket into their jails, so a compromised one could
connect, and the broker would admit it as a peer that sees and addresses
only the portal and itself, with the shared descriptor budget and its
own init-namespace pid bounded as above. What can be machine-checked
today is narrower: the system recipe asserts that
exactly Firefox's, web's and pdf's permission files carry a `[Session Bus Policy]`
entry, web's being `org.td.web.*` alone and pdf's `org.td.pdf.*` alone, and that
every shipped application
has an evidence unit; a fourth bus-holding entry, or another application
without its oracle, breaks the build. The first message routed between two
applications' peers without the portal between them is an oracle still to
write.

Be exact about what that tripwire does NOT cover, because a gate believed
to cover more than it does is worse than no gate. It counts
APPLICATIONS; the exposures are about PEERS.

- **`td-portal` does not trip it.** It speaks D-Bus and is not a
  `ShippedApplication`. The broker reserves and activates its exact
  names, hides its credentials, authenticates replies, and routes
  directed handles; it is the portal web's oracle drives beside Firefox
  (`applications/portals.md`, OpenURI). The service's own methods,
  handle lifecycle and compositor authority are the surface the tripwire
  cannot grade.
- **One application can already be several peers.** Nothing takes a
  single-instance lock. The compositor entry activates the supervised
  instance instead of launching, and the image has no `/bin/firefox`
  (`applications/architecture.md#the-launcher`), but a second launch
  under Firefox's own account can still start another jail with the same
  policy and persistent profile.

The Settings service and its independent live Settings/Request client
make routed replies and a directed signal observable. Traffic routed
between two applications' peers without the portal remains a separate
multi-peer expansion.

---
