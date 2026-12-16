# Host mode

One part of `APPLICATIONS.md`, which holds the model, premises and
trust boundary and lists every part; read it first.

The separately specified td-pass standalone product is an explicit exception
to this section's development-only scope. `td-secret/PORTABLE.md` owns its
host authentication and storage contract; this does not promote td-jail's
host fixture to a supported general application platform or extend td-authd
authority to a foreign desktop.

**The application layer runs on an ordinary Linux host, and that mode is
a development tool rather than a product.** It exists so this work can be
built and tested without booting td. It is not a flatpak competitor, is
not supported for anyone else's machine, and no feature owes it a story.

> **The two-configuration rule.** td is the product. Host mode is a test
> fixture that happens to be useful. A feature works on td; it works on a
> host if that is free or nearly so; and where it does not, host mode
> **degrades with a named diagnostic and the feature is not held back**.
> Where the two would diverge in *behaviour* rather than in availability,
> host mode is the one that gives way.

## What it is

`td-builder` builds an application with the ordinary recipe machinery and
materializes it into a prefix on the host — the same content-addressed
output, written somewhere a host can reach. `td-jail` then launches from
that prefix exactly as it launches from the store.

**The extraction is `td-builder`'s, never `td-jail`'s.** The control
plane already has `read_nar`; putting an archive parser and a filesystem
writer inside the crate that carries the `unsafe/td-jail.md` surface
would be precisely the bookkeeping `applications/architecture.md#the-launcher`
keeps out of it.

**The two configurations differ in where a package sits**, which the rule
above says must not happen casually. It is a divergence in *availability*
— a host has no image, and no feature is bent to pretend otherwise. The
package root joins the state root
(`applications/packages.md#writable-state-stays-in-the-home-directory`)
as configuration and feeds the same manifest/spec resolver and mount
transition, so `td-jail` binds `<pkgroot>/<name>/files` at `/app` and
neither the jail nor the application can tell which physical package
root supplied it. Explicit host-mode branches are confined to
availability boundaries the product owns but a foreign host does not:
caller identity mapping, session-socket discovery, aggregate cgroup
enforcement and their diagnostics. A second application layout or a
weakened confinement transition would be behavioural divergence and is
still refused.

The invocation is:

```text
td-jail --host HOST-CONFIG APPLICATION [ARG...]
```

`--host` is recognized only in that position under the exact `td-jail`
argv[0] and is never inferred. It is refused whenever the compiled product
configuration is installed, so the development interface is absent from a
booted td image even though the same static artifact is exercised by the
host recipe test. The host configuration is an exact, ordered keyfile:

```text
format=2
package-root=/absolute/materialized/packages
state-root=/absolute/caller/home/.td/app
registry=/absolute/td-applications.tsv
launcher-table=/absolute/td-launcher.tsv
ca-bundle=/absolute/materialized/ca-bundle.crt
resolv-conf=/absolute/materialized/resolv.conf
cgroup-root=none
```

The builder or test harness creates that tree; `td-jail` never extracts
it. Registry entries retain their logical `/td/store/<object>` identity,
while host resolution takes that object's basename directly beneath
`package-root` and refuses symlinks or canonical escapes. The state home,
the `0700` `XDG_RUNTIME_DIR`, the selected `$WAYLAND_DISPLAY` socket, and
the local td-busd socket at `$XDG_RUNTIME_DIR/bus` must be direct paths
owned by the invoking uid. Inside the jail that caller is mapped to the
product identity uid/gid 1000, so `/app`, `/usr`, `/home/td`, and
`/run/user/1000` do not change between configurations.

The two extra host paths stand in for image-owned availability, not policy.
The CA bundle is a mandatory direct, bounded regular file and the resolver
file is an optional direct, bounded regular file used only by a
`shared=network` launch. The host acceptance recipe points the former at the
same pinned `ca-certificates` output the image uses and materializes the latter
as fixture data; an application launch never borrows the host's ambient
`/etc`, and the `workspace` kind's allowlisted borrowing is
`applications/host-mode.md#the-workspace-kind-on-a-host`'s. Nor does it
read the host's memory size: a permission policy's memory share resolves
to its floor (`applications/packages.md#what-a-package-is`), so the
per-process `RLIMIT_DATA` a fixture launch sets does not depend on the
machine running it and does not scale past a build sandbox's own data
cap.

## What is missing on a host

None of td's session components exist on a foreign host, and the answer
in every case is flatpak's: **bind the host's authority into the jail.**

| td component | on a host |
|---|---|
| `td-compositor` | absent. Bind the host's `$WAYLAND_DISPLAY` socket. `applications/wayland-gap.md`'s protocol gap is irrelevant here — but see the grant below |
| `td-audio` | absent. Bind the host's read-only **PulseAudio-protocol runtime** — `pipewire-pulse`'s where the host runs PipeWire — behind `applications/audio.md#what-the-sandbox-expects-to-find`'s fixed `native` alias. Not `pipewire-0`: `applications/audio.md#the-pulseaudio-protocol` keeps those apart and they are different protocols |
| `td-portal` | not integrated. The Settings binary needs only td-busd and an immutable settings file, but the host harness does not supervise it. Future dialog portals need td's private compositor socket; alternatively td-busd would have to **forward** to the host session bus where `xdg-desktop-portal` answers |
| `td-seatd` | absent and unneeded; the host owns its own devices |
| `td-authd` | absent, and nothing replaces it. There is no elevated operation here, so host mode has no privileged path at all — and it must not grow one by reaching for the host's `sudo`, which would be a password prompt from td's own code (principle 7) and a shell (directive 3) |

A local td-busd endpoint serves registration and jailed applications.
The live broker resolves a mapped downstream EXTERNAL claim through the
kernel UID map as specified in `applications/bus.md`, while retaining
the outside credential for policy. The upstream host-bus proxy described
below remains unimplemented; applications can use the local broker's
implemented services, not arbitrary services on the host bus.

**Forwarding is the largest piece of work in this section, not the
smallest.** `applications/bus.md` makes `td-busd` a *bus daemon* — it
owns the socket, assigns unique names on `Hello`, runs the `RequestName`
owner queue, and rejects a client-supplied `SENDER` so it can insert the
authenticated one. A bus daemon has no upstream. Forwarding makes it a
proxy as well: a second `EXTERNAL` authentication as somebody else's
client, two disjoint unique-name spaces to translate, serial and
`REPLY_SERIAL` remapping, `SENDER` rewriting inbound,
`NEGOTIATE_UNIX_FD` mirrored, and no honest answer for
`GetConnectionUnixUser` about a host peer. That is `xdg-dbus-proxy`, the
process `applications/bus.md` absorbs by not being one.

Four consequences, none an argument for building that proxy — they are
why host mode is not a confinement claim:

- **Attribution is lost.** `xdg-desktop-portal` identifies a caller from
  `SO_PEERCRED` and that pid's `/proc/<pid>/root/.flatpak-info`. A broker
  multiplexing every application onto one upstream connection presents
  one peer. It does not reject the calls — finding no sandbox metadata it
  treats them as an **unsandboxed host application** and applies no
  per-app permission at all, which is the permissive direction and the
  reason it is written down. **`td-busd`'s own filter is the entire
  policy in host mode.**
- **`applications/bus.md`'s default policy is safe only because
  `td-portal` is small.** That policy permits any member of
  `org.freedesktop.portal.*`, which bounds nothing once a real
  `xdg-desktop-portal` is behind it: `ScreenCast`, `RemoteDesktop`,
  `Camera`, `Secret` — every one marked *not exported* by
  `applications/portals.md`, and one of them leaned on by name in
  `applications/privilege-separation.md#elevation`'s threat table.
  **Host mode must replace the namespace rule with an explicit member
  list.**
- **`Request`/`Session` object paths and their signals must route back.**
  The portal API's asynchrony is its whole shape: a call returns a handle
  and the answer arrives later as a signal on that path. A broker that
  forwards calls without tracking handles gives every application a
  dialog that never answers. Worse than a lost reply: a `Request` path is
  built as `…/request/<SENDER>/<TOKEN>`, and multiplexing every
  application onto ONE upstream connection makes `<SENDER>` the same for
  all of them — so two applications that pick the same token (a
  caller-chosen string, and "0" is a popular one) collide on a single
  object path, and one receives the other's answer. Serial and `SENDER`
  rewriting does not reach it, because the collision is in a path
  embedded in a body rather than in a header field. The fix is one
  upstream connection per downstream client, which is also what makes
  the attribution bullet above less bad — and it is a further argument
  that this proxy is the section's largest piece of work.
- **The host's audio and Wayland daemons see the app DIRECTLY, and
  `/.flatpak-info` tells them a story they cannot check.** Unlike the
  bus, those sockets are bound straight into the jail, so the peer the
  host sees is the application itself — and mount step 13 has written a
  file that identifies it as a Flatpak with an id the host has never
  heard of. PipeWire's access module reads exactly that file, classifies
  the client as sandboxed, and looks for a permission the host's store
  does not have. So audio can fail on a host for a reason that has
  nothing to do with audio, and the diagnostic will be about
  permissions. Host mode therefore owes a switch: either omit that file
  when the host would act on it, or accept that host-mode audio needs
  the host's own permission entry. Named here rather than solved because
  it is a development-mode question and `applications/host-mode.md`'s
  whole point is that these are allowed to be answered cheaply.
- **A FileChooser returns document-portal paths** under
  `/run/user/<uid>/doc/`, a FUSE mount that must be bound into the jail
  or the chooser succeeds and the application cannot open what was
  picked.

**Application-supplied bus policy is refused outright in host mode.**
`applications/bus.md` admits `[Session Bus Policy]` entries from the
permission file, which on td widens onto a bus with almost nothing on
it; on a host the same entries reach `org.freedesktop.systemd1`,
`org.freedesktop.Flatpak` and `org.freedesktop.secrets`. That is
divergence in **what a grant means**, which the two-configuration rule
does not cover, so the policy is td's alone here.

## What host mode buys

It **decouples packaging and confinement from the portals and the
Wayland gap**: packages, identity, the permission model and `td-jail`
can be built and exercised against a host session while the portal
(`applications/portals.md`) and Wayland-gap
(`applications/wayland-gap.md`) work is still in flight.

**The bus (`applications/bus.md`) is not on the near side of that
line.** Anything portal-mediated still needs the broker, and the
forwarding backend lands in `td-busd`, so host mode adds work to the
broker.

## Limits

- **Seeds only, and the reason is the mount table rather than the
  extraction.** Unpacking a tree elsewhere does not relocate it:
  `PT_INTERP`, `RPATH` and shebangs are still absolute afterwards. What
  makes a seed work is that the jail **presents it at fixed paths** —
  `/usr` for the runtime, `/app` for the application — and a seed is
  already built for exactly those, because they are flatpak's. A
  source-built td package is prefixed into `/td/store`, which the mount
  table deliberately does not contain (`applications/testing.md` asserts
  its absence inside a jail), so consuming one needs a jail-layout
  decision nobody has made — **on td as much as on a host**. The fix,
  when it is wanted, is a *constructed* `/td/store` inside the jail
  holding exactly that package's own closure, which keeps
  `applications/packages.md#the-seed-path`'s structural-equivalence
  invariant intact.
- **Host kernels vary and are probed, never assumed.** User namespaces
  have been restricted or disabled on some distributions, and the seccomp
  numbers are per-architecture. `td-jail` probes and **refuses with a
  named diagnostic**; it never silently runs an application less confined
  than asked. That is `applications/jail.md`'s fail-closed discipline
  applied to a kernel td did not build.
- **A host socket is a bigger grant than the same socket on td, and the
  launcher must say so.** `sockets=wayland` is the specific place
  flatpak's confinement is weakest: it hands over every global that
  compositor advertises — `wlr-screencopy`, `zwlr_data_control`,
  `zwp_virtual_keyboard_v1`, `zwlr_export_dmabuf`, layer-shell — several
  of which td withholds deliberately
  (`applications/hardware-rendering.md`), and nothing short of proxying
  Wayland filters them. `sockets=pulseaudio` is coarse the same way: the
  protocol carries recording as well as playback, and its monitor
  sources are capture of the desktop's own audio. `sockets=fetch`
  mediates the transport, not the destinations
  (`applications/updates.md#td-mail-and-td-news`). So the rule is
  operational: **`td-jail` enumerates, per launch, the restrictions it
  could not enforce on this host, and prints them.** Host mode may
  degrade; it may not degrade silently.
- **`applications/no-server.md` still binds, and the line is not "no NAR
  ever leaves a machine".** Moving a file you built to a machine you own
  is distribution, not infrastructure —
  `applications/updates.md#system-updates-and-the-applications-inside-them`
  already does exactly that with deployment bundles. A cache is an
  index, a URL and something serving them, and what principle 5 forbids
  is td requiring its maintainer to run one.
- **No claim of confinement parity.** A host's LSM, cgroup layout and
  `/dev` are not td's. Host mode is where the code is exercised, not
  where the security claim is proved; `applications/testing.md`'s proof
  runs on td.

## Interface and acceptance test

A thing with no milestone, no interface and no acceptance test is how a
required thing quietly becomes a permanent one
(`applications/milestones.md`). So host mode gets an interface and an
acceptance test:

- **`--host`, explicit and never inferred.** Not auto-detection, which is
  precisely how a fixture becomes a supported configuration. Absent the
  flag, `td-jail` targets td and fails on a host with a named diagnostic.
- **The acceptance test** runs the synthetic fixture application's
  identity, manifest and binary under `--host` from a materialized host
  prefix. Its declaration, permission defaults and launcher come directly
  from that fixture's recipe rather than a copied policy. The host leg
  first launches those exact isolated defaults, then adds only
  `shared=network` and launches again to prove that policy preserves the
  caller's network namespace. That exact fixture spec remains a lower-level
  isolated-network oracle. It uses the real td-busd registration path
  (not an application-originated bus handshake) and caller-owned
  session-socket endpoints, and asserts the exact two-line degradation
  report: aggregate memory/task/CPU caps are unavailable without a delegated
  cgroup, and direct host Wayland cannot filter globals. User namespaces and
  the standard seccomp filter remain fatal prerequisites rather than
  degradation entries. A test that asserted only "it ran" would pass on a
  host enforcing nothing.

## Safe NAR extraction

Host mode makes `read_nar` load-bearing, and its hazard is a shape that
recurs: a reader that validates a NAME and then trusts the PATH. A NAR
carrying two entries of one name, a symlink first and a regular file
second, would write the second through the first to wherever it
pointed; the `NarHash` check runs *after* `read_nar` returns, so it
detects a bad archive and does not prevent one.

Two rules close it at different levels: entry names — never empty, `.`,
`..`, or containing `/` — must be strictly increasing (which also keeps
canonicality — an out-of-order archive re-serializes to different bytes
than it arrived as, so it could not match the hash that admitted it),
and the create is `O_CREAT|O_EXCL|O_NOFOLLOW`, which does not care how a
path came to exist and so covers one planted between the check and the
create.

The live caller is the `nar-restore` CLI, and what it could corrupt is a
developer's own prefix. A development tool that can be made to write
outside its prefix compromises the machine building the distribution.

Two properties of NAR are worth stating. It encodes **one permission
bit** (`mode & 0o100`) and no ownership, mtime, hardlink or xattr, so
extraction produces 0644/0755 — half a security property, in that a
setuid bit and a device node are *unrepresentable* rather than merely
rejected, and half a limitation. And `nar.rs`'s three `unsafe` blocks
are all `OsStr::from_encoded_bytes_unchecked`, for which Unix has the
safe stable `OsStrExt::from_bytes`; converting them would let the file
drop its `#![allow(unsafe_code)]`, which is a reduction in td's unsafe
surface available for free.

## An unjailed installed launch

`./install-apps` at the repository root (`td-builder install-apps`)
installs host builds of the checkout's programs for the caller,
and they are not `applications/host-mode.md#what-it-is`'s host mode: no
jail, no materialized package, no td-busd, no confinement of any kind. A
program runs as the caller, with the caller's whole privilege. Graphical
programs use the caller's Wayland session. The entry script, in
`./start`'s shape, builds the Cargo runner into the checkout's own
target directory, the linker the host has named for rustc when `cc` is
not on PATH (`TD_CC_HOME`'s, else `gcc`, as the seed provisioning
resolves it), and execs the verb, whose whole logic is dependency-free
Rust in the builder. The verb resolves the host's own cargo and C
compiler the same way, with no static or musl requirement, since nothing
it builds enters a build, and takes each binary from cargo's own report
of where it put it. Those that need no service go in `~/.local/bin`.
td-news, td-mail and td-agent, the names `td-net launch --names` prints,
fetch only through td's fetch service, which a host session does not
run: they go in `~/.local/lib/td` beside a host build of td-net, and
their names in `~/.local/bin` are links to it. td-jail and td-txt, the
companions `td-net launch --companions` prints, go there too, linked
nowhere; td-net is built first so the verb can ask it both lists.
td-pdf-view, which td-mail and td-web open PDFs in, goes in
`~/.local/lib/td` beside them: they find it beside their own file
(td-ui's `viewer`, td-pdf/DESIGN.md §8.5), not through td-net, which
names it nowhere; its name in `~/.local/bin` is a link to that file, for
direct use. The native desktop viewer installs in `~/.local/bin`. Run
`td-desktop [user@]host` to connect over SSH from the host Wayland
session (REMOTE-DESKTOP.md). The SSH client `td-ssh` and key tool
`td-ssh-keygen` install directly in `~/.local/bin` for terminal use.

Run by one of those names, td-net is `td-net launch` of the program of
that name beside the binary the link resolves to, refusing one that is
td-net itself by its device and inode; `launch` itself takes a path,
never a name to look up on `PATH`. For td-agent the launch also names
the td-jail and td-txt beside it in `TD_AGENT_JAIL` and `TD_AGENT_TXT`,
so that its tools run in
`applications/host-mode.md#the-workspace-kind-on-a-host`'s `workspace`
kind, the one confined part of the launch; one that is absent is removed
from the environment the application inherits, so a variable left in the
caller's shell never names another build's, and td-agent refuses its
tools by name. `launch`, the multicall's applet, serves the
application's fetch service itself, in a runtime directory of the
launch's own under the session's (`$XDG_RUNTIME_DIR/td-launch/PID`, mode
0700), and then becomes the application, by exec, with that directory as
its `XDG_RUNTIME_DIR` and the session's display made absolute. The
application keeps the launch's pid, terminal and exit status, so a
shell's Ctrl-C and wait reach it as they reach any program. td-net's
`fetchd` applet is started at `td-fetch/socket` there with
`--exit-with-parent PID`, the launch's pid, td-web's with
`--workers 12 --websockets`
as its `[web-fetch]` unit is
(`applications/updates.md#td-mail-and-td-news`), in a process group of
its own, so a terminal's signals pass it by: once its parent is no
longer that pid, the application having ended however it ended, it
removes the socket it bound, when that is still the one there, and the
socket's directory when empty, and exits. td-net forbids `unsafe`, so
that watch, not a parent-death signal, ties the service to the
application. Two launches side by side are two services, neither the
other's to take away; the session's own `td-fetch/socket` is never
touched, so a direct `cargo run` still gets the application's named
refusal, which names the launcher; and a launch leaves only an empty
directory named for its pid, which the next launch sweeps once that pid
is no longer running, judging by its own pid namespace, which is the
session's. A program the application starts (a browser for a link, a
pager) inherits its runtime directory, which holds no session bus, audio
or other socket of the session's and is swept once the application has
ended; and a `WAYLAND_SOCKET` descriptor the launch inherited is held by
the service as well, so the compositor sees it close only when both end.
The service stays the application's child, unreaped should it end first;
and, in a background process group of its own, it is stopped by a
terminal set to `tostop` when it writes an error there, its fetches then
waiting until the application ends. Every fetch the applications make
goes through that service, as on td, since they carry no network client
of their own (td-agent's model requests among them, td-agent/DESIGN.md);
that is a property of the applications, not a boundary this launch
enforces, and nothing of `applications/updates.md`'s confinement holds
here. This section's two-configuration rule reads the launch as
availability: the applications run here as they run on td, the jail is
what is absent, and a feature owes this launcher nothing. The installed
program finds no service of its own any other way.

The installed `td-mail` name starts its managed fetch service with
`--allow-private-loopback`. Mail-server requests may reach loopback, so an
account configured for a local replica works through ordinary `td-mail`
after `./install-apps`. Requests marked `public`, such as public content
fetches, retain loopback and local-network refusals on every resolution,
including redirect hops. Buffered connection reuse includes the effective
loopback policy in its key; public requests never borrow those connections.
Streaming origin subprocesses retain the same private/public distinction.
This is application-wide permission for private requests, including their
redirects, not an account-specific address grant. No password, configuration
file, shell function or environment switch is needed to select the launcher
policy. Installed `td-news` and `td-agent` launches retain strict loopback
refusal, including the agent's egress relay.

For certificate-free local mail, the installed `td-mail` launcher asks its
trusted sibling binary for `--fetch-unix-endpoints`, passing only the same
first `--config=PATH` override the application uses. The exporter parses at
most 1 MiB of configuration, never runs password commands or writes logs
or caches, and emits a versioned list of at most 64 explicit `unix_socket`
paths. The launch caps output at 8192 bytes, enforces a ten-second child
and read deadline, and kills/reaps a failed exporter before serving anything.
Help, prompts, log/rules display and offline launches skip discovery. A
missing configuration yields no grants; invalid configuration fails closed.
No socket needs to exist until an actual fetch, so offline caching remains
usable while the replica is stopped. Changing a configured socket requires
restarting td-mail. The path is carried in every request, so a changed
configuration cannot silently bind credentials to a different granted path.
Each local account still authenticates normally. The generic launcher and
other named applications do not discover or grant these paths.

For an explicit diagnostic launch, `td-net launch --allow-loopback
/absolute/path/to/td-mail --config=/absolute/path/to/mail.toml` retains its
broader exception: it permits loopback destinations for all requests made by
that application, including redirects and requests marked public. Public
requests still refuse other private/local-network destinations. A generic
`td-net launch PROGRAM` without that flag retains strict loopback refusal.
TLS verification, including td-mail's per-account CA scoping, parent lifetime
cleanup and Wayland path preservation are unchanged. These are unjailed host
launch policies; td image confinement and its fetch-service configuration
are unchanged.

## The workspace kind on a host

`applications/jail.md`'s `workspace` kind was built for a development
host, and its divergences from `applications/host-mode.md#what-it-is`
are availability ones, named here as the two-configuration rule
requires. On td only sandbox and workspace ledger accounts may call it
(`applications/jail.md`): root launches confined conversations and
reviews as their accounts with td's own trees. A host's own `/td`, where
a development host builds for td's store, is bound read-only and
reserved like the other trees, so a jailed tool reads td's store there
and cannot write it.

- **(a) A program, not a package.** It runs the installed td-agent
  tool host and td-txt, bound read-only, with no package root, registry,
  Wayland or bus. Its spec is written by its launcher, not by td-builder.
- **(b) The host's tools.** `applications/host-mode.md#what-it-is` never
  borrows the host's own `/etc` or system trees; a coding agent's tools
  on a host are the host's: its compiler, git and shell. The `workspace`
  kind binds the host's system trees read-only and an allowlisted
  selective `/etc`, for that kind alone, and its launcher may name
  directories of those trees first on the entry's `PATH` (td-agent names
  its own `PATH`'s, as they resolve), which binds nothing more.
- **(c) The caller's own identity.**
  `applications/host-mode.md#what-it-is` maps the caller to uid 1000;
  the `workspace` kind maps it to itself, because its directories sit at
  their real paths and keep their owner.

User namespaces and the workspace seccomp program are fatal
prerequisites, as for `applications/host-mode.md#what-it-is`; the
unenforced aggregate caps are one named diagnostic. A launch from
`applications/host-mode.md#an-unjailed-installed-launch`'s installed
td-agent is how td-agent reaches this kind on a host: `./install-apps`
installs td-jail and td-txt beside it, the launch names them to
td-agent, and td-agent writes each instance's spec and launches td-jail
itself (its DESIGN.md §8).
