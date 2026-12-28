# Packages

One part of `APPLICATIONS.md`, which holds the model, premises and
trust boundary and lists every part; read it first.

## Where packages live

A Flathub application is only declared in the image; td-app fetches its
bytes into an account cache and a runtime store, outside `/td/store` and
the deployment (`applications/updates.md#flathub-applications`). The rest
of this section is about the applications the image ships.

These application packages are recipe outputs in `/td/store`, marked as
sandboxed applications
(`applications/packages.md#the-sandboxed-application-marker`), delivered
by the deployment. Only writable state lives in `~/.td/app`
(`applications/packages.md#writable-state-stays-in-the-home-directory`).

The reason is delivery, and it is worth one paragraph because it is the
constraint a later reader will try to relax. `/td/store` is inside
`root.erofs` — a read-only image staged at build time — so nothing can be
added to it on a running machine. That argues for a separate writable
tier, and a tier needs packages *delivered* to it: `system-x86-64.rs`
ships no `td-builder` and no toolchain, so a booted machine cannot build
one, and `applications/no-server.md` refuses anything td would have to
serve. The deployment bundle is the only delivery a td-built application
has (`applications/updates.md#system-updates-and-the-applications-inside-them`).

**The costs are real and are accepted rather than mitigated:**

- an application update is a whole-system deployment, so a point release
  ships the kernel and userland and spends a reboot;
- rolling an application back rolls the system back with it, which can
  undo an unrelated security fix;
- the boot-attempt counter does **not** cover application execution, so
  broken application code or mutable application state cannot roll back
  the whole deployment;
- every account on the machine gets the same version of a shipped
  application;
- the image carries every one of them and its runtime.

**Three size constants bound this today, and large applications still owe a
reviewed capacity landing**:

| constant | today | capacity consequence |
|---|---|---|
| `td-boot/src/protocol.rs`'s `MIN_VOLUME_BYTES` | 5 GiB | three deployment-sized copies are transiently live during publish. The profiling policy permits 128 MiB of debug companions in each copy. The floor retains its existing capacity; actual non-debug payloads and Btrfs metadata plus `@var` must also fit. `td-install` enforces this as an admission floor, not a promise that every deployment fits; a larger update can still fail with `ENOSPC` while staging, before selectors change |
| the td-vmm oracle's `PERSISTENT_VOLUME_BYTES` / headroom | 14.375 GiB / 1 GiB, `copies = 3` | reserves 384 MiB for three ceiling-sized debug trees, nine GiB for three non-debug deployment copies, four GiB for application caches, and one GiB of Btrfs/headroom. The oracle separately asserts that this remains at or above target admission's 5 GiB floor |
| `ESP_BYTES` | 512 MiB | **not** a problem — the ESP carries kernel and initramfs only. Named here because a reader would otherwise assume it is the partition that grows |

The disk cost is therefore **2× each shipped application permanently and 3×
across an update** — `current` and `previous` are what a machine retains, and the
third exists only between installing a new deployment and retiring the
old one. It is the transient peak that has to fit, so
`MIN_VOLUME_BYTES` is sized for three. Both numbers belong beside the
reboot in any honest accounting of this decision.

Updating one package without a deployment is the intended sequel, and
`applications/updates.md#system-updates-and-the-applications-inside-them`
specifies it. What that needs is a writable package root and a pointer;
what it does *not* have yet is the authority to write a system location,
which is `td-authd`'s (`applications/privilege-separation.md#elevation`)
and is the honest gap.

**What store placement buys back**, beside deleting the delivery
problem: a package is root-owned inside a read-only image admitted by a
deployment manifest, so it is not writable by the uid that runs it; the tier
has the store's hashing and its collector rather than needing its own;
and a runtime is shared by every account instead of copied per home.

## What a package is

```
/td/store/<hash>-firefox-141.0/
  manifest            the td-owned declaration (below)
  spec                the builder-compiled jail input (`applications/architecture.md#the-launcher`)
  files/              becomes /app inside the jail
  exports/            launcher entry, icons, mime associations
```

The first seed is deliberately not shipped or launchable.

**`manifest` and `spec` are two files with two jobs**, and keeping them
apart matters because they have different readers. The manifest is the
*declaration* — what this package is, written for a human and for the
recipe checks. The spec is the immutable compiler output derived from it at
build time — effective environment, typed grants/defaults, the entry point,
and the runtime's full store path, or for a Flathub application its declared
refs (`applications/updates.md#flathub-applications`). It is the only
package metadata `td-jail` parses; the jail resolves grants into the
machine-specific mount plan later.

The manifest is td's own format — a small keyfile in the shape
`td-svc.conf` already uses, so the distribution has one config grammar
rather than two:

```
name=firefox                    the identity (`applications/architecture.md`)
version=141.0
alias=org.mozilla.firefox       what it calls itself on foreign wires
runtime=freedesktop-sdk-24.08   the runtime package it needs
entry=/app/bin/firefox
provenance=foreign              or `source`
```

The file is at most 16 KiB, UTF-8 with a trailing LF, and contains no
CR or NUL. Blank
lines, `#` comment lines and layout whitespace around keys and values are
accepted and canonicalized away. The six declaration keys above are the
whole root vocabulary: `name`, `version`, `runtime`, `entry` and
`provenance` are required exactly once, `alias` is optional, and an unknown
or duplicate key is a refusal. Provenance has exactly the two spellings
shown. An alias has at least three non-empty reverse-DNS components; the
entry is an absolute child of `/app/`, with no empty, `.` or `..` component.

The manifest's only section is optional `[Environment]`. Its keys are
bounded POSIX environment names, its values are bounded single-line
strings, duplicates are refused, and at most 128 entries are admitted.
The canonical writer sorts them, so recipe construction order cannot
change a package hash. Those entries are immutable package content, not
process environment. The spec compiler refuses every package-authored
`LD_*` loader-control name, including `LD_PRELOAD`, `LD_AUDIT` and
`LD_LIBRARY_PATH`, and constructs the jailed environment from its own
fixed base before the remaining entries apply. A reviewed exact
application/runtime policy may add one builder-owned `LD_LIBRARY_PATH`;
the spec parser requires that value exactly and refuses it for every
unreviewed pair. The manifest validator reserves td's own `TD_*`
namespace. `td_recipe::application::ApplicationDeclaration` carries only
the authored runtime, entry, optional alias and environment.
`Recipe::application` attaches that declaration to the package; it has
no fields for identity, version or provenance. The derivation assembler
takes those three answers from the final recipe JSON and **derives**
provenance from its source-pin mark, then renders the canonical manifest
into the outer build contract; it is not passed into the package PID
namespace. An application declaration that contains a direct
`payload_inputs` edge is foreign too: containment deliberately does not
taint an image recipe, but it cannot make the contained application's
own manifest claim `source`. This provenance is deliberately an answer
about the recipe's direct staging, not its transitive runtime closure;
the store-level closure query answers that separate question. A package
whose runtime is its declared Flathub ref
(`applications/updates.md#flathub-applications`) is foreign as well: its
application and runtime bytes come from Flathub though no payload edge
says so.

`Recipe::application_launcher` separately carries the typed display name and
search terms. The derivation assembler binds the final recipe name into its TSV
row. Keeping presentation out of the manifest preserves the manifest's package
identity job, while making `exports/launcher.tsv` builder-authenticated rather
than a command-authored claim from a foreign package.

The canonical compiled spec is a builder-owned keyfile of at most 48 KiB,
not an authored compatibility grammar:

```ini
format=1
name=ripgrep-seed
runtime=/td/store/<hash>-empty-runtime-1
entry=/app/bin/rg

[Environment]
HOME=/home/td
PATH=/app/bin:/usr/bin
...
```

The permission policy sections follow in the same file without a second
`format` key. `Recipe::application_permissions` supplies typed immutable
defaults; an application without that policy, or a policy without an
application, is refused. A runtime a recipe builds resolves through one
matching `payload_inputs` entry, one typed `td-recipe-output` lock row, and
one direct canonical child of the active `/td/store`; a declared Flathub
runtime resolves to its ref, which no build stages
(`applications/updates.md#flathub-applications`). The compiler currently
has exactly three reviewed runtime-major environment policies:
`empty-runtime`, `static-runtime`, and `freedesktop-platform-25-08`;
another runtime is refused until its policy is added deliberately. The
parser accepts only the compiler's canonical bytes, including the full
`/td/store` runtime path or the declared Flathub ref.

After PID-namespace teardown prevents any package descendant from running
further code, the outer sandbox parent recognizes the four application-capable
runners and materializes the manifest, spec and `exports/launcher.tsv` as mode
0644 metadata. It creates `exports/` as mode 0755 without following a symlink.
None of the three values is passed into the package PID namespace. The
`rust-dist` toolchain transform refuses application metadata at assembly; its
outer post-build verifier only reserves the root names and can never write
metadata.
This is not a `Step`: applications built with GNU, CMake or Cargo get the same
declaration as a mesboot recipe, and there is no second generic file writer that
can evade step-level guards. The fixed writer decodes and re-parses all three
values, requires canonical bytes and equal identities, refuses to replace any
reserved path, and writes content verbatim, so an environment
value that resembles a build token cannot turn into a store path. Keyfile
parsing and derivation assembly enforce the aggregate byte bound; recipe JSON
shares the typed, per-entry and entry-count validators, and assembly refuses an
oversized declaration before it reaches the derivation.
The root `manifest` and `spec` names plus nested `exports/launcher.tsv` are
reserved in every output built by the six standard recipe phase runners: an
application declaration creates them only in `out`, and their absence
everywhere else requires that the package build did not create one.
Presence is therefore authenticated by the hashed derivation contract rather
than by self-asserted package bytes.

This is deliberately **not** a generic parser shared with the permission
file. The manifest is immutable package content; the permission file is a
separate policy language with filesystem, bus, socket, device and resource
semantics. Unknown policy keys are not admitted through a reusable string map.

Permissions are a **separate file**, deliberately not part of the
manifest, because they have a different lifecycle: the manifest is
content and changes only when the package does, while a permission grant
is a decision an operator revisits without rebuilding anything.

`td_engine::permissions` owns the typed permission keyfile's parser,
canonical writer and construction API. Versions 1 and 2 remain
accepted; version 2 adds the CPU bandwidth key, and version 3 the
memory share shown here:

```ini
format=3

[Context]
shared=network
sockets=wayland;pulseaudio
features=allow-devel

[Filesystem]
/mnt/archive=ro
xdg-download=rw:create
xdg-pictures=deny
~/Projects=rw:create

[Session Bus Policy]
org.freedesktop.FileManager1=talk
org.mozilla.firefox=own

[Resources]
memory-high=1073741824 25%
memory-max=1879048192 35%
pids-max=4096
cpu-max=100000 100000
```

The authored file and its canonical rendering are each at most 16 KiB, UTF-8
with a trailing LF and no CR or NUL. `format=1`, `format=2` or `format=3` is
required before the first section. Each version admits what the one before
it does and requires what it adds, so the entries alone fix the version and
the writer emits the lowest that spells them: version 2 requires `cpu-max`,
which version 1 cannot spell; version 3 requires `cpu-max` and at least one
memory share, which versions 1 and 2 cannot spell. Full-line `#` comments,
blank lines and ASCII space/tab layout are accepted and canonicalized away;
sections, keys and list members may not repeat, unknown intent is refused,
and the writer fixes section/key/list order. Empty sections disappear. A
compact boundary input whose normalized rendering would cross the same cap
is refused rather than producing an oversized policy.

`shared` admits only `network`; `sockets` admits `wayland` and `pulseaudio`;
and `features` admits only `allow-devel`. `devices=tty` grants the
fresh-terminal acquisition `applications/jail.md` specifies;
`devices=dri` requests the conditional render-node grant described in
`applications/hardware-rendering.md`. Only the declared Flathub Firefox
spec and the source-built `web` package with entry `/app/bin/td-web`
on `static-runtime-1` may request it. A policy may request at most one device.

Filesystem keys are exactly the six `xdg-*` names `applications/jail.md`
lists, a lexical `~/` subpath of the launching user's real home, or an
absolute path. `~/` never names the private `/home/td` assembled inside
the jail. Their value is `deny`, `ro`, `rw`, `ro:create` or `rw:create`;
`create` is confined to XDG and home-relative locations, and the keyfile
delimiter `=` is not a path character in this language. Blanket
`host`/`home`, the Flatpak repositories, `/.flatpak-info`, and the
`/app`, `/usr`, `/opt`, `/bin`, `/run`, `/proc`, `/sys`, `/dev`, `/tmp`,
`/home`, `/root`, `/var/home`, `/var/root`, `/var/run`, `/var/tmp`,
`/etc`, `/boot`, td's `/var/lib/td` system state and td-svc's
`/var/log/svc` logs are refused here. The refusal includes a recursive
grant above one of those fixed trees: `/var/lib` cannot smuggle the
system Flatpak repository or td system state in, `/var/log` cannot
smuggle the service logs in, and `~/.local` cannot smuggle the per-user
repository in. The package and application-state roots remain
configuration, not paths baked into this context-free parser. The spec
preserves these typed grants; the immutable-base mount plan accepts no
caller paths. td-jail resolves the builder-authenticated immutable
defaults from the spec: `~/`, XDG names and absolute sources are
interpreted against the current configuration, then every alias or
overlap with reserved roots is refused before file-type checks,
mount-target separation and deny-wins merging. A mutable per-user
override file is not launch authority yet; its exact path, ownership and
editor lifecycle remain a separate landing. The format does not pretend
a lexical parser performed those filesystem operations.

Session-bus keys are exact well-known names, never unique names or general
wildcards, and their values are the ordered capabilities `see`, `talk` and
`own` — an `own` entry confers the two below it, which is what
`BusAccess::allows` states and what the broker implements. The one exception
is the `own`-only suffix grant `BASE.*`, which covers every well-known name
one or more components below `BASE` and never `BASE` itself. Its base has at
least three components and neither equals, lies inside, nor lies above
`org.freedesktop.DBus`, `org.freedesktop.portal` or
`org.freedesktop.impl.portal`, so `org.mozilla.firefox.*` is admitted and
`org.mozilla.*`, `org.freedesktop.impl.*` or `org.freedesktop.DBus.Debug.*`
is refused; `see` and `talk` take no suffix form. Applications cannot own the
broker, the reserved `org.freedesktop.portal.*` and
`org.freedesktop.impl.portal.*` names, or the two bare namespace roots.
Resource values are bounded positive decimal integers. Memory is a byte
count capped at 9,223,372,036,854,767,616, the largest 4096-byte-aligned value
below the first value the pinned kernel rounds to its unlimited page-counter
sentinel, and
`pids-max` is a task/TID count capped at the kernel's 4,194,304-task limit.
`cpu-max` is a quota and period in microseconds, separated by one space. The
quota is 1,000 through 17,592,186,044,415 and the period is 1,000 through
1,000,000, matching the pinned kernel's CFS bandwidth bounds. The format has
no literal `max` spelling; its upper bound is kernel representability, not a
practical CPU allotment. `memory-high` must be below `memory-max` when both
appear.

In format 3 a memory value may instead be a floor and a share,
`BYTES PERCENT%`, separated by one space: the floor is a memory byte count as
above and the share a canonical whole percent, 1 through 100, of the
machine's physical memory. td-jail resolves the pair at launch to the larger
of the floor and the share rounded down to the 4096-byte page, reading the
physical size from `MemTotal` in `/proc/meminfo` only when a share is
present; it refuses the launch when that line is missing, repeated, not a
canonical nonzero `kB` count, or would overflow, rather than falling back to
the floor. A host-mode launch reads no machine state
(`applications/host-mode.md`), so there a share resolves to its floor. The
floors must be ordered as literal values are; a `memory-high`
share requires a `memory-max` share above it, so a policy valid on one
machine cannot invert on a larger one. Rounding can still bring the two
resolved values together on a small machine, so `memory-high` below
`memory-max` is checked again after resolution, and a resolved value above
the byte cap refuses rather than clamping. The resolved bytes, not the
authored pair, are what the cgroup controls, `memory.swap.max`, stage 2's
`RLIMIT_DATA` and the resource probes carry. A probe resolves again against
`MemTotal` when it runs, so after memory hotplug or a balloon has changed
that figure it reports a launched leaf's limits as a mismatch rather than
accepting them.

The spec compiler embeds the immutable authored policy. At launch, omission
selects the reviewed non-unlimited baseline: `memory-high=1073741824 25%`,
`memory-max=1342177280 35%`, `pids-max=4096` and `cpu-max=100000 100000`, one
fair-scheduler CPU. An explicit format-1 resource section is atomic over its
three keys and inherits that CPU baseline; formats 2 and 3 require those
three plus `cpu-max`. Both memory floors must be aligned to the target's
4096-byte page size so kernel readback is exact rather than a silently
rounded value. The compiled application spec stays format 1 and embeds the
permission sections without a second root key; the embedded permission
grammar is the version the writer would choose for the same entries: a memory
share selects version 3, otherwise `cpu-max` selects version 2. Mutable
operator overrides remain a later lifecycle landing.

**The runtime/application split is the one piece of flatpak's
architecture worth adopting wholesale.** A runtime is just another
package, shared by reference between every application that names it, and
— more valuable — it gives an application a *stable ABI target* that is
not td's evolving userland. td's own libraries move when td decides; a
foreign binary compiled against a particular glibc, GTK and ICU needs
those exact ones to keep existing. Without the split every application
would pin its whole world separately.

## The seed path

This is what removes the network from the target. It happens entirely in
the control plane, and the target never speaks a repository protocol.

**A seed is pinned from what upstream already publishes, never from
something td assembled.** That rule is load-bearing rather than
stylistic: a tree somebody assembled locally has no URL anyone else can
fetch, so pinning one would require td to host it, which
`applications/no-server.md` refuses.

1. **Pin what upstream publishes** as a plain file at a stable URL, in
   `recipes/src/source_pins.rs` — a URL, a `sha256`, a filename and the
   upstream `version`, with its release watch in
   `recipes/src/source_watches.rs` (`UPDATING.md`). The
   mechanism the kernel tarball and Rust release components already use,
   fetched by `td-net`, verified the same way. The pin carries the
   `foreign` taint
   (`applications/packages.md#the-sandboxed-application-marker`).
2. **A recipe transforms it** into a package: unpack, lay out `files/`, and
   declare the manifest, launcher presentation and typed permission defaults.
   The builder emits the manifest, compiled full-runtime-path spec and
   launcher export only after the package PID namespace is gone. All three are
   deterministic derivation work, so the artifact is a build output rather
   than a thing needing distribution.
3. **The recipe's checks are ordinary recipe checks**: the entry point
   exists and is executable, the declared runtime resolves, the metadata
   normalization of
   `applications/packages.md#the-sandboxed-application-marker` holds,
   and the entry is either proved fully static or its interpreter and
   needed-library assertions are made against the runtime.

The first seed, `ripgrep-seed`, packages upstream's pinned x86-64
musl release without executing it and names the td-built `empty-runtime` by
the payload-only channel. The native validation step resolves that runtime only
from `TD_PAYLOAD_MAP`, checks that the exact `/app/bin/rg` entry is an x86-64
world-executable `ET_EXEC` or static PIE whose entry point is in an executable
load segment,
proves it has no interpreter, needed library or run path, and rejects special
file types, special mode bits and every symlink. It also requires every
root-owned package directory to be world-traversable by the uid-1000
application. Every foreign-source application requires exactly one check
whose entry and runtime are bound to the builder-authenticated manifest.
Assembly admits only native unpack/mkdir/copy steps before that terminal
validation, so package code cannot race or mutate the approved tree. The
exception is an application whose runtime is its declared Flathub ref
(`applications/updates.md#flathub-applications`): td-app fetches both
its trees, so it carries no validator, must be a mesboot recipe with no
source and no steps, and must declare the table's entry; td-app runs the
same dynamic validator over the fetched trees before any launch, and the
package holds only the metadata the builder writes. The native archive
reader and copy step do not materialize device entries or xattrs, and
the copy step refuses a symlink in any source-path component or any
special-file source rather than dereferencing it; final validation
rejects setuid, setgid and sticky mode bits. Its empty typed permission
policy and the `empty-runtime` environment table compile into `spec`;
its recipe check also runs the registered-store closure proof described
below.

This is the cheapest complete exercise of the seed/trust path.

### The Firefox deploy-tree proof

`applications/updates.md#flathub-applications` applies this section on
the target, in td-app: the signature check of item 1, the bounded object
reader, decoders and acquisition bounds, the materialization rules and
the dynamic validator.

The selected binary-distribution route is a bounded Flatpak deploy
importer. It is not a Flatpak client on the target, and it is not
permission compatibility. The importer converts one application commit
and one runtime commit into the same td package/runtime shape every
other application uses.

Flathub's signatures are rooted at fingerprint
`6E5C 05D9 79C7 6DAF 93C0 8135 4184 DD4D 907A 7CAE`. The application
deploy's `files/` tree is the hierarchy td mounts at `/app`; the platform
deploy's `files/` tree is the hierarchy td mounts at `/usr`. Transfer
size is capacity evidence, not authority: an upstream archive object may
be recompressed without changing its authenticated decoded identity. The
authenticated object graph is the materialization input. The runtime is
shared by every application on the same runtime major.

The authenticated object cache and plain-tree materializer are deliberately
not called a td package on their own. Flathub publishes an OSTree repository
rather than a stable deploy tarball, and invoking the caller's `flatpak` from a
recipe would make the derivation depend on ambient programs, remote
configuration and a mutable ref. A locally exported tarball would instead make
td its distributor. Neither is admissible.

The importer contract is narrower than Flatpak:

1. The input names an architecture, exact app/runtime refs and exact commit
   hashes. A branch name alone is a refusal. A fetch checks the signing key
   by machine for every commit
   (`applications/updates.md#flathub-applications`): before any tree
   object is requested, it fetches the commit's detached `.commitmeta`
   (at most 64 KiB, outside the graph's transfer accounting) and
   requires one of its `ostree.gpgsigs` to verify over the exact commit
   bytes. `net/src/openpgp.rs` admits one OpenPGP v4 signature packet of
   class 0x00 by an RSA key of at least 2048 bits with SHA-256 or
   SHA-512, refuses partial or indeterminate lengths, non-canonical
   integers, unknown critical hashed subpackets, an issuer hint naming
   another key, expiry, and a creation time before the key or more than
   a day ahead of the clock; `td-primitives` performs the PKCS #1 check.
   `net/src/flathub.rs` compiles Flathub's exact v4 RSA-4096 signing
   subkey packet, `54A6 CDDD 8919 FB20 4200 D8AC 5627 02E9 E3ED 7EE8`
   under the primary key above, derives its fingerprint rather than
   trusting a constant, and requires the commit to bind only the
   requested ref in the `org.flathub.Stable` collection
   (`ostree.collection-binding` and `ostree.collection-refs-binding`
   beside the ref checks below). A good signature over another commit,
   or a signed commit presented under another ref, is refused.
   `https://dl.flathub.org/repo` requires the check, and any other
   spelling of a `flathub.org` host (a port, a capital, a trailing dot,
   another path or subdomain) is refused rather than fetched unsigned,
   and every repository authority must be plain ASCII host text, so a
   percent-encoded or Unicode spelling the HTTP client would decode
   cannot name it unrecognised. td-app also verifies a commit a feed
   serves, since a feed decides only freshness
   (`applications/updates.md#flathub-applications`). Key revocation and
   the subkey's recorded expiry (2027-06-14) are not consulted;
   replacing or retiring the subkey is a reviewed edit to that file.
2. Only the two commit-reachable `files/` trees are materialized. Summary
   browsing, updates, installation state, exports, permissions and activation
   metadata are not imported. No application runtime, launcher or image service
   has Flatpak code, and the only OSTree code on the target is td-app's
   bounded reader (`applications/updates.md#flathub-applications`).
3. The object count, aggregate decoded bytes, path count, path length and file
   size are bounded before publication. Hash, type, mode or tree-reference
   mismatches fail closed, and a temporary tree is renamed into place only
   after complete validation.
4. Device nodes, FIFOs, sockets, setid/sticky bits and file capabilities are
   refused. So are all xattrs and ACLs, rather than copying only the ones the
   importer understands. Imported uid/gid and timestamps are never
   authority. Directory modes become 0755 and regular-file modes become
   0755 or 0644 from the authenticated executable bit. Symlinks are
   retained only when lexical resolution stays in the assembled `/app` or
   `/usr` trees or names the closed application namespace roster: td-jail's
   roots plus `/bin`, `/lib`, `/lib64` and `/sbin`, which the jail
   synthesizes as `/usr` aliases. A direct or lexically normalized
   `/run/host` target is refused here. The assembled-tree validator
   resolves symlink chains and refuses every indirect route to `/run/host`
   before the package is admitted. The current application has 102
   absolute locale links under `/app`; selecting or omitting the locale
   extension must be explicit rather than leaving an accidental set of
   dangling links.
5. td generates the manifest, spec and launcher from reviewed typed data after
   import. Flatpak's permissions are evidence for that review, never launch
   authority. Unknown or broader permissions are refused rather than copied
   as strings.
6. A dynamic-package validator binds the entry, application-private DSOs and
   runtime by the builder-authenticated declaration. It accepts a bounded
   shebang only when its interpreter resolves in the selected runtime, walks
   every ELF interpreter/needed-library edge without consulting the host, and
   refuses an unresolved edge or an ambient path. No imported executable runs
   during conversion or checking.
7. A commit carrying `xa.extra-data-sources`, or any other declaration that
   obtains payload bytes from outside the signed commit-reachable object graph,
   is refused.

`td_engine::ostree` accepts an expected checksum rooted in the reviewed commit
pin, authenticates the exact commit, dirtree or dirmeta bytes before parsing,
and exposes no unauthenticated public metadata parse route. This is object
integrity, not signature verification, which item 1 owns. The metadata
decoder parses only the three big-endian GVariant layouts needed to walk
a deploy. It bounds individual metadata objects, entries per tree and
UTF-8 component names; rejects noncanonical framing, unsafe or duplicate
names, xattrs, non-directories and undefined or special permission bits;
and exposes typed child checksums for acquisition and materialization.
Commit metadata is a closed, typed subset
matching the reviewed app and runtime commits: unknown keys,
`xa.extra-data-sources`, duplicate keys or mistyped values, and nonempty
related objects are refused. Acquisition requires both `xa.ref` and a singleton
`ostree.ref-binding` to equal the reviewed exact ref before walking its graph.
It also verifies OSTree's root-tree/root-metadata content checksum from the
pin; no mutable ref or summary is resolved.

The archive decoder accepts only OSTree's `(tuuuusa(ayay))` archive-z2
regular-file and symlink headers. It bounds the header at 8 KiB and a symlink
target at 4095 bytes; a file's transfer and decoded size have no bound but the
graph's, because the decoder streams: it holds two 32 KiB buffers whatever the
file's size, and what it hands on is authentic only once the whole is read. It
refuses xattrs, devices, special or undefined mode bits, body-bearing symlinks
and target-bearing regular files; and admits only one exact raw-DEFLATE
stream. Archive transport bytes are not the
content identity. td reconstructs OSTree's canonical uncompressed
`(uuuusa(ayay))` header, hashes that header plus regular-file contents, and
compares it with the tree-reachable checksum. The gzip inflater is the
shared std-only implementation rather than a second decoder. Tests pin
real Firefox regular-file and symlink `.filez` transfers and their
semantic identities; the regular fixture is linked to the authenticated
root dirtree. This is deliberately not a general repository client or
GVariant implementation.

The acquisition addresses only the immutable object URLs below an exact
commit. HTTPS object requests refuse redirects; the loopback-only HTTP test
exception parses an exact authority and refuses userinfo. It walks only the
authenticated `files/` subtree and admits at most
300,000 unique objects, 262,144 paths, 4095 bytes per path, 64 MiB of aggregate
path text, 64 GiB of unique transfer, 64 GiB of logical decoded payload and 256
directory levels. The counts and path text are held in memory while the graph is
walked. The bytes only pass through to the disk: the signed commit fixes every
file's contents but not how large they are, so their bound is what a server that
lies about a size can make td write before the checksum tells. Each file's
structurally admitted size, multiplied by its
tree reference count, is charged before inflation, so a graph crossing the
logical limit does not perform unbounded decompression work. Metadata objects
download and authenticate with at most 16 workers. File objects use at most
eight constant-memory downloads followed by serial archive authentication. No
time bounds a graph or a file, so a large one on a slow line goes on while it
moves. A connection that is silent for 60 seconds, or brings less than 128 KiB
of a file in ten minutes of waiting for it, is dropped; framing and padding
around the file's bytes do not count. The next asks for the rest of the file,
and three in a row that bring less than 128 KiB together end the acquisition.
A server may send the rest in several parts. A part that does not say it begins
where the bytes that came end, in a file of the same size, is not joined to
them: the file begins again. When one file fails, the downloads beside it end
at their next read. A name lookup is waited for 30 seconds. Redirects are
refused. Object bytes and their fanout directories are synchronized before
publication. Only a fully authenticated graph and canonical completion manifest
is renamed into the cache. Reuse performs a complete read-only offline
authentication and tree walk; missing, malformed or same-size corrupted
objects are diagnosed before a fresh exact replacement is downloaded.

A destination-derived lock and an exact graph-ownership record serialize td
writers to that path. A destination is permanently bound to one exact
commit. An absent destination is reserved
before network work through recoverable transaction state. Ownership is
checked before publication and again after the old directory is atomically
moved into the private transaction; changed state is restored or preserved,
not deleted. Interrupted reservations, work directories and old-cache moves
are recovered on the next run. For a td-app store, a failed fetch
keeps its private work directory. The next attempt may reuse objects
only after checking both ownership records for the exact graph and
walking the graph again. Reused bytes count against the same transfer
and decode bounds. A bad local object is removed and fetched once.
A bad download is removed and fails the attempt. No partial graph is
published. Host warming and export still reap abandoned work.
These checks prevent accidents and races among
td invocations; they are not a security boundary against a hostile process
running as the same host UID, which can mutate that UID's cache directly.
Synthetic low-limit, redirect, ownership, missing-object, malformed-manifest
and interruption regressions make those mechanisms load-bearing. The
`net-test` affected-checks preflight runs the td-net suite for net and
td-engine changes.

**The transactional deploy-tree materializer.** td-engine's
`ostree_deploy`, which td-app runs on the target
(`applications/updates.md#flathub-applications`), takes the cache plus
the exact ref, commit and content checksums. It ignores the cache
manifest as authority, re-authenticates the commit and every reachable
metadata/file object, repeats the acquisition graph bounds, and walks
only `files/`. Unique regular objects are decoded once into private
staging and hard-linked to authenticated paths while the filesystem
link-count ceiling permits it. An object is opened without following a
link, must still have the size that was admitted, and is read no further.
Later references receive independent
files with the same canonical content, mode and timestamp. Symlinks are
created only after their path resolves within the closed namespace
roster above. Target existence is checked only after the selected app,
runtime and required `/usr` aliases are assembled, since a link may
intentionally cross those trees; this materializer admits the namespace,
not an accidental extension set. The `/app` or `/usr` interpretation is
derived from the authenticated `app/` or `runtime/` ref, never supplied
as a second role input. Acquisition and materialization use the same
engine-owned object-kind, suffix, fanout-path and deploy-path
definitions as well as the same graph bounds.

The destination must be absent. It appears through one no-replace
publication, a parameter of the materializer, only after the complete tree,
files and directory metadata have been synchronized. td-app checks absence
and then `rename(2)`s under its cache lock, which is safe from an
intervening directory only because td-app alone publishes into that cache.
That rename is the commit point:
pre-publication failure removes normal-process staging and leaves no
destination, while a later parent-directory sync or empty-staging cleanup
failure reports a warning beside the committed complete tree rather than a
false failure that poisons retries. Staging, destination and cleanup paths are
addressed below the held destination-parent descriptor through `/proc/self/fd`,
so a renamed or retargeted caller path cannot split their directory identity.
Abrupt process death can leave an inert
private sibling directory; it is never mistaken for a deploy. The next typed
caller that owns the cache scratch must also own bounded stale-staging cleanup.
Symlink timestamps are staging-clock values because safe `std` has no
no-follow timestamp setter; recursive store interning ignores timestamps and
the deterministic image writer restamps every node, so they are not artifact
authority.

Firefox's recipe declares the 25.08 platform policy, generates its
manifest and launcher, and compiles its td policy with Wayland, PulseAudio,
shared network, conditional `devices=dri`, its read-only `Opened` handoff
directory, the bare
`org.mozilla.firefox` bus name and the `org.mozilla.firefox.*` suffix
grant for its remote-control name; its writable Downloads is the
workload grant table's seed row, not a policy grant
(`applications/jail.md#filesystem-grants`). X11, blanket devices,
development access, printing and smart cards remain absent. The
runtime-major environment table sets `LIBGL_ALWAYS_SOFTWARE=1`.
Only an effective render-node grant removes that override and adds
the leased GL extension (`applications/hardware-rendering.md`).
Firefox's own declaration selects Wayland without using the obsolete
`MOZ_WEBRENDER` switch. It also sets the upstream
`MOZ_DISABLE_AUTO_SAFE_MODE=1` switch. An incomplete prior startup can
make Firefox exit successfully in order to spawn an automatic safe-mode
replacement; td-jail correctly treats the direct process exit as the end
of the instance and reaps that survivor, so the replacement cannot
become the supervised application. Disabling only that automatic restart
keeps the direct process as lifecycle authority; an explicit safe-mode
launch remains available. The repeated-volume td-vmm sequence below is the
regression. Firefox's resource section keeps the baseline's 4,096 tasks,
scales its memory with the machine (`memory-high=1073741824 25%`,
`memory-max=1879048192 35%`: a quarter and 35% of physical memory,
floored at 1 GiB and 1.75 GiB) and raises the CPU bandwidth to four
CPUs (`cpu-max=400000 100000`). The CPU raise rests on measured
throttling: with no GPU in the jail, video decode and Software
WebRender together exceed one CPU, and playback under the baseline
stuttered while the leaf recorded throttled periods. Four is a chosen
margin above that, not a measured demand. Firefox's leaf therefore has
no CPU ceiling on a machine with four or fewer threads. There, under
contention, the application delegation competes with the session's at
the default equal `cpu.weight`, and that is the remaining bound. td-jail
sets each process's `RLIMIT_DATA` to the resolved `memory-max`
(`applications/resource-caps.md`), which is why the max has its floor.
Under the baseline's
1.25 GiB, the system boot's navigation soak failed: a mapping by one
Firefox process's DOM Worker thread was refused at 1,439,047,680 and
then 1,441,292,288 bytes of private writable mappings, and Firefox then
exited. Those figures are what the refused requests would have reached,
a floor on that process's demand rather than its peak. The cgroup charge
in the same boots, read before the soak, was under 0.5 GiB, and their
consoles report no OOM kill around the failure, so the max is raised for
the per-process reservation ceiling, not for a larger working set,
though the cgroup's hard ceiling rises with it. With 1.75 GiB the soak
passes. The shares, the maintainer's choice, rest on measured reclaim:
on a 32 GB laptop with the fixed 1 GiB high and 1.75 GiB max, about a
minute of video playback ended in the site's playback error while the
leaf recorded 2,123 `memory.high` events, 148 throttled-socket events,
no `memory.max` event or OOM kill, a 1.03 GB charge at the high and
194 MB swapped. Reclaim at the high, which pushed the browser to swap
and throttled its sockets, stalled the stream; nothing was killed. On
that machine the shares resolve to about 8 GiB high and 11.2 GiB max.
On the 2 GiB system test and stock VM guests both shares fall below
their floors, so the 1.75 GiB hard cap there still bounds the browser
below the guest's RAM and the navigation soak runs against the floors.
Further tuning likewise requires measured evidence rather than an
unreviewed package guess.

The dynamic validator, a recipe's terminal `validateDynamicApplication`
step on a store runtime (no shipped recipe has one)
and td-app's rule 5 on a fetched one, never executes imported code. It
accepts the
bounded `#!/bin/bash` launcher only because `/bin/bash` resolves through the
modeled `/bin -> /usr/bin` alias in the selected runtime, then closes Bash's
own ELF graph. Other package scripts are inert data during admission. A direct
entry must instead be an executable x86-64 ELF. It walks the
authenticated application tree, reads the first four bytes of every
regular file and no more of one that is not ELF, parses every ELF
interpreter, `DT_NEEDED` and run path, and recursively admits regular x86-64
ELF providers only after their resolved paths remain below the reviewed
`/app/lib`, `/app/lib/firefox` and 25.08 runtime library directories. The
exact builder-owned `LD_LIBRARY_PATH=/app/lib:/app/lib/firefox` uses the same
application roots; neither the recipe step nor a package-authored environment
can widen them. Those application roots must be real directories that resolve
to themselves, so package symlinks cannot widen one to `/app` or `/usr`.

The namespace resolver follows at most 64 links in kernel component order,
so a symlink is followed before a later `..` is applied. It models all four
`/usr` aliases, refuses entry-parent indirection, escapes and direct or
indirect `/run/host` paths, and bounds the entries of the application walk,
its ELF files with the runtime's that they reach, and loader edges at
262,144, 32,768 and 262,144 respectively. ELF files are cached by resolved
path and their sizes share a 2 GiB aggregate ceiling, since each is read
whole; a file that is not ELF counts only as an entry, whatever its size.
Retained loader-state paths and RPATH ancestry share
a separate 64 MiB aggregate ceiling. Each
foreign ELF is admitted before allocation at 512 MiB, 262,144 dynamic-table
entries and references, 64 KiB per dynamic string and 16 MiB of aggregate
dynamic text. `PT_DYNAMIC` must be aligned and carry its `DT_NULL` terminator
inside the declared file range. The ELF byte ceiling also bounds signed
native-release downloads.
Interpreter paths must be absolute.
Token-bearing `DT_NEEDED` names and duplicate run-path tags refuse. Required
providers must have the
executable entry point or shared-object ELF role, version, header table and
loadable segments that their edge needs. Every filesystem search candidate,
not merely every `DT_NEEDED` row, consumes the shared edge budget.

Relative run paths are not trusted as admission providers. This matters for
the exact package: `libonnxruntime.so` contains the literal relative run path
`$`. It is application-state-relative inside the jail, but every needed edge
must independently resolve from an authenticated absolute package or runtime
directory. Absolute run paths retain their component order through namespace
resolution. Legacy `DT_RPATH` precedes the reviewed loader environment;
its at-most-64-directory, 64-KiB ancestry propagates to descendants exactly
as a glibc dependency-loader chain. An object's `DT_RUNPATH` suppresses that
inherited RPATH for its direct lookup, follows the environment and does not
propagate. An object carrying both forms is refused rather than closing an
ambiguous graph. Loader audit, dependency-audit, filter and auxiliary object
tags are unsupported and refused. The 102 locale links are the one explicit
omitted extension: the
exact count and target prefix are bound to the reviewed Firefox/runtime
policy. Missing targets are accepted only below
`/app/share/runtime/langpack`; every other dangling application link is
refused. An opt-in offline test runs the validator against complete
materialized Firefox and platform deploys. Routine tests
drive the complete validator with a synthetic Bash ELF graph and pin
namespace, alias, symlink-before-`..`, entry, architecture, provider-root,
indirect `/run/host`, optional-prefix and run-path cases, so the ordinary gate
does not depend on the mutable graph cache.

The resulting declaration is authenticated, fully described and selected
into the image. For the exact Firefox/Freedesktop 25.08 pair, td-jail
admits only the
compiler-owned `LD_LIBRARY_PATH` above; every other application/runtime pair
must omit it and every other `LD_*` variable remains refused. That decision is
carried through the token-gated stage-2 argv and revalidated there rather than
becoming ambient launcher state.

The dynamic mount plan creates exact immutable `/bin`, `/lib`, `/lib64` and
`/sbin` links to the selected runtime's `/usr` directories, verifies their
type, target and resolution after the pivot, and leaves the static
`empty-runtime` root without aliases it does not need. Offline admission of
the authenticated real deploy also requires each target to resolve to a
directory, so the synthetic smoke cannot manufacture away a pinned-runtime
layout mismatch. State preparation also creates and stage 2 verifies writable
mode-0700
`$XDG_CACHE_HOME/tmp`, which the Firefox wrapper selects as `TMPDIR`.

The host test compiles Firefox's declaration against a stand-in store
runtime. It omits just `devices=dri` from the permissions because the
grant requires the Flathub refs. It launches a source-built surrogate,
a script run by static td-sh with static td-util beside it, through
the real td-jail namespace, mount, broker-registration and
seccomp path. The surrogate enters through `/bin/sh`, checks the loader
environment, all four aliases and cache tmp, proves cache tmp takes a rename
before it shows the Pulse policy's fixed ancestors refuse one, and writes a
marker through the private volatile runtime bind. It does not execute imported
Firefox bytes as a recipe tool.

The independent target acceptance test is a headless td-vmm boot of the built
system image. The image selects Firefox's declaration; the guest fetches
the app and runtime from a private feed guest
(`applications/updates.md#flathub-applications`), launches Firefox
through td-authd's supervised start and the immutable application
registry, and, only under the td-vmm oracle's exact `td.autotest=1` kernel
token, passes it a fixed HTTPS document whose full-viewport background
has equal solid panels of exact RGB `#ff00ff` on the left and `#00ff00`
on the right. A trusted root one-shot mints an ephemeral CA and
localhost server identity, writes the exact certificate-install policy
and document under `/run`, and td-net's `td-test-https` applet serves
the document over rustls. The uid-1000 one-shot writes only the fresh
automation profile into the application's private volatile runtime
directory. td-jail binds that directory at `/run/user/1000/td-app`,
admits the complete root-owned CA/policy pair into Firefox's synthetic
immutable `/etc`, and Firefox receives the exact profile and
`https://localhost:8443` URL.

The profile carries only Mozilla's own
`browser.preonboarding.enabled=false` and
`termsofuse.bypassNotification=true` test preferences. This is not the
`SkipTermsOfUse` enterprise policy and records no acceptance on a user's
behalf: the profile exists only in `/run`, is selected only by the autotest
kernel token, and disappears on reboot. An ordinary boot launches Firefox
with its default profile and first-run flow, and the content readiness and
evidence probes become successful no-ops rather than failing or delaying the
service while the browser waits for the human's decision.
The exact autotest launch additionally enables Firefox's Marionette server.
Firefox's system-access opt-in is the environment variable
`MOZ_REMOTE_ALLOW_SYSTEM_ACCESS=1`, which td-jail adds only to a launch holding
both the resolved Firefox autotest policy and the `--marionette` argument.
Firefox takes the argument after a flag it does not recognize as that flag's,
so no unrecognized flag may precede the fixed document's URL. Marionette's own
pinned server implementation binds loopback only with a backlog of one, and the
td probe
accepts protocol version 3 with one active session and bounded frames. Ordinary
support/input probes have one 60-second end-to-end deadline; the five-minute navigation check's single
continuity session has a separate 360-second backstop around its 300-second
schedule. This unauthenticated privileged channel is test
machinery, not a product interface: neither `--marionette` nor the opt-in
reaches an ordinary boot,
the profile is volatile, and `td.autotest=1` remains supported only in the
isolated or inbound-unreachable td-vmm boots described below.
The compositor considers only toplevels that asserted the exact
`org.mozilla.firefox` XDG app id and surfaces in their bounded active
subsurface trees only while every surface from the content leaf through the
app-id root is mapped. A chain member that maps after its descendants
revalidates their retained observations. On each new buffer in such a compound
window it scans at most 1,048,576 four-byte pixels and requires at least 4,096
opaque pixels of the first sentinel color in the left half and 4,096 opaque
pixels of the second in the right half of the same buffer. XRGB is opaque by
definition; ARGB pixels count only when alpha is 255. It publishes a mode-0600
readiness socket only after the matching commit painted successfully and a
comparison render with only that surface omitted attributes at least 4,096
final-output pixels of each exact color to it. The socket returns the app id,
both expected colors and observed
bounded pixel counts, and that client's bounded object, shm-pool, shm-byte,
callback, synchronized-commit, deferred-event, deferred-byte, copied-byte and
copied-buffer high-water marks. Its probe rejects a malformed, over-limit or
identity-mismatched record.
The comparison uses one fallibly allocated, reusable output-sized frame under
the compositor's 256 MiB stride-padded framebuffer ceiling; allocation failure
withholds evidence rather than weakening attribution.

A root-owned evidence unit independently requires that latched compositor
record, a currently live Firefox jail with the exact cgroup caps, and an exact
`-contentproc` argv token on a process revalidated inside that same cgroup. A
nonroot bounded client then opens the test-only loopback Marionette endpoint,
creates one session, selects the privileged browser context and runs one fixed
script. The script calls the same `Troubleshoot.snapshot()` provider as
`about:support`, and requires Wayland, Software WebRender, Seccomp-BPF and
thread synchronization, the selected no-user-namespace fallback, content and
media sandbox availability, and configured plus effective content level 6.
Firefox's privileged namespace support flag must match the presence of
the user, PID, network and IPC namespace entries in procfs. Its separate
probe of whether it can create a user namespace must report false.
It separately asks Firefox for the live child-process table. The td-owned
client maps those namespace PIDs through each candidate's `NSpid` row,
records the host PID's kernel start time, revalidates its namespace PID and
start time inside the one active Firefox cgroup, and takes the sandbox fields
from a fresh bounded status read. Dynamic status counters may change across
that membership check. `NoNewPrivs: 1`, `Seccomp: 2` and
at least two stacked filters are required for every reported live content,
GPU, socket and media role: the first filter is inherited from td-jail, so the
second is direct evidence that Firefox installed its own process-role filter.
Content and at least one RDD/media-utility role must exist. Firefox
through 160 must also have a socket process. Firefox 161 removed that
process. A build that exposes either socket-process attribute on
`nsIIOService` must still report a sandboxed socket PID, as must any
build whose process table reports the role. A separate GPU process is
checked when Firefox reports one under Software WebRender.
All of Firefox's pinned content-process types enter the content role. All
utility processes enter the utility role and need nested-filter evidence, but
only typed `audioDecoder_*`, `mfMediaEngineCDM`, or GMP processes satisfy the
media alternative, so the autotest's unrelated `jSOracle` process cannot
substitute for RDD. Unknown process types and utility actors fail closed; the
known fork server is explicitly outside these post-fork sandbox classes.
The session is deleted before its result becomes evidence.

The unit then atomically publishes evidence and emits the existing
`TD-FIREFOX-FIRST-WINDOW-READY` marker followed by the distinct
`TD-FIREFOX-HTTPS-CONTENT-READY` and `TD-FIREFOX-SUPPORT-READY` markers. The
closed autotest boot has no
other programmed producer for the app id and fixed sentinel document, and
that document exists only behind the declared localhost HTTPS origin.
Firefox has no console descriptor, and the host oracle accepts only all three
exact console lines, a kernel record on a line's end aside. The Wayland
peer is still not cryptographically bound to
the cgroup process, but the evidence proves deterministic HTTPS document
pixels entered an accepted application buffer, its paint succeeded, and both
sentinel regions from that surface survived placement, stacking, clipping and
occlusion into the compositor's rendered output, a process with Firefox's
exact `-contentproc` role token remained live in the Firefox cgroup, and
resource accounting remained within the compiled ceilings, and Firefox's own
renderer and inner sandbox stayed active in its live process classes. The
first full-system boot separately proves physical keyboard, absolute
pointer, wheel, Firefox client-cursor, native context-menu open, and
outside-click dismissal without manual inspection. That base gate does not by
itself prove portals, external networking policy, audio, or pixel-for-pixel
correspondence between the accepted buffer and the complete decorated output;
the FileChooser extension below adds a bounded portal pixel and result proof.
The same boot
focuses td-term, waits for its keyboard-focus acknowledgement, clears its
prompt, physically types `Welcome`, and waits until td-term reports the exact
rendered target cells in the live viewport. It selects those cells,
waits until their highlighted frame is visible, then waits for the seven-byte
core-selection marker. The clipboard stage's own browser-chrome session then
announces that it is open, and only then does the host inject `Control+L`:
opening a Marionette session moves Firefox's focus into the page, so a chord
sent before it is undone. The host waits for a privileged focus
acknowledgement before injecting `Control+V`. If the URL bar has not taken
focus within one bounded wait, the same session emits its ordered exact retry
gate and waits again; the host consumes that gate only while it is still
awaiting URL-bar arm and injects one additional physical `Control+L`. A third
unsettled wait fails the stage, and the guest input unit announces any stage it
gives up on so the host ends the boot at once. Connection, protocol, parser,
or later-stage failures therefore cannot be mistaken for successful URL-bar
focus. The final privileged observation accepts
one through four events from the paste command to tolerate bounded key repeat.
If the first paste-command boundary exposes only empty paste data while leaving
the selected URL unchanged, the guest emits one exact paste-retry gate and the
host may inject `Control+V` once more.
Across both bounded commands, every nonempty event must carry exact `Welcome`
text and no other text is accepted. Firefox may expose empty event data while
its default action asynchronously consumes the Wayland transfer, so the URL
bar must contain one or more exact `Welcome` copies, no more than the paste
event count and no fewer than the count of events that expose exact data.
td-term's independent record proves it wrote the exact payload to Firefox's
requested endpoint. A
separate harmless Shift tap follows each paste command; Firefox must observe
that ordered keyup boundary before it may request the retry or publish success,
so a delayed event cannot be assigned to an unobserved command. The
terminal's grid scans, focus/selection
markers and repeat suppression are enabled only by the exact
`td.firefox-input=1` boot token; ordinary boots retain normal repeat and do no
clipboard-proof scanning.

Firefox also materially increases the first profiler report's symbolization
work: the initial 60-second capture can finish sampling before its immutable
report is published. The exact attribution token therefore selects
`td-profiler evidence`'s compiled maximum 900-second wait, with a
distinct 915-second service backstop. Ordinary boots retain the
300-second evidence wait and never run the synthetic attribution
workload. The accepted capture must still have complete bounded reports,
zero loss, corruption and omitted diagnostics, and the exact function
attribution sample. The longer proof-only window accommodates report
latency rather than accepting weaker evidence.

The inspected Firefox entry is a short `#!/bin/bash` wrapper that sets
`TMPDIR=$XDG_CACHE_HOME/tmp` and execs `/app/lib/firefox/firefox`. Its ELF
interpreter is `/lib64/ld-linux-x86-64.so.2`, supplied by the platform under
`/usr/lib64`. Therefore dynamic Flatpak packages require a reviewed
runtime-major environment policy, synthetic `/bin`, `/lib`, `/lib64` and
`/sbin` aliases into `/usr`, and a bounded `/etc` assembled from td policy plus
selected runtime data.
Runtime links into Flatpak's `/run/host` are never allowed to recreate that
host view; DNS, certificates, fonts, timezone and machine identity receive
td-owned paths from `applications/app-environment.md`. Those are
jail/runtime tasks, not reasons to reshape the imported trees.

### The Firefox platform stop line

The fidelity and service bullets below are live requirements for the
corresponding features and for `applications/testing.md`'s complete
proof. The exact `applications/testing.md` Firefox oracle remains.
Session-producing `td-portal` interfaces, consent UI, file mediation and
the other service-side interfaces remain separate platform
prerequisites. None of those obligations is discharged by the
bus/compositor list below.

For `td-busd`, full Firefox fidelity needs:

- the per-caller policy and per-jail identity handshake, so Firefox cannot
  borrow the fixture, portal or another application's names and quotas;
- `RequestName`/`ReleaseName` with the bounded owner queue for
  `org.mozilla.firefox.*` and `org.mpris.MediaPlayer2.firefox.*`
  (`applications/bus.md`). `td.Jail1`'s registration carries the
  permission file's `[Session Bus Policy]` `own` entries, and a
  sandboxed application holds exactly the names they list. Both starred
  families carry a suffix the application picks at run time: MPRIS
  appends a per-instance number, and Firefox's remote-control name
  appends an encoding of the profile.
  `applications/packages.md#what-a-package-is`'s `own`-only `BASE.*`
  suffix grant expresses both, and the Firefox package grants
  `org.mozilla.firefox.*` beside the bare name so that its
  remote-control name, which `OpenURI` (`applications/portals.md`)
  calls, can be held. MPRIS is not granted; media keys and player
  integration remain unbuilt;
- `AddMatch`/`RemoveMatch`, authenticated sender stamping and
  per-recipient broadcast filtering (`applications/bus.md`). Portal,
  MPRIS, file-manager and accessibility delivery depends on the
  corresponding service and grant;
- bounded `SCM_RIGHTS` forwarding for directed and matched-broadcast
  traffic between peers that negotiated `UNIX_FD`. Descriptor indices and
  counts stay tied to their message even when several descriptor-bearing
  messages share one `recvmsg`;
- per-instance portal activation and Request/Session handle routing. The
  portal namespace remains reserved even while the portal is restarting.
  Settings consumes activation in the image, and the service exports
  bounded caller-owned Request objects before their replies. Session
  routing is ready at the broker and object-table layers, but no shipped
  portal creates a Session yet;
- a deliberate decision for the imported requests to
  `org.a11y.Bus`, `org.gtk.vfs.*`, `org.freedesktop.FileManager1` and the
  system-bus `org.freedesktop.NetworkManager`. They are not silently granted.
  Accessibility additionally needs `applications/accessibility.md`'s
  second AT-SPI bus; NetworkManager either gets a narrow mediated status
  interface or Firefox runs without that integration.

The broker resolves a confined connection to its instance and answers it
accordingly, so all of that instance's processes share one admission key
and it cannot see or ADDRESS the fixture or another application's peers.
Not "reach": the bus's descriptor ceiling is still a way to affect a peer
this filter will not name, though only with several keys' shares held at
once. It can see and reach the portal namespace, which is the grant the
first bullet exists to scope rather than something withheld. The
connection table does not grant one share per process, and the
descriptor budget is charged to the admission key holding each
attachment.

The filter decides who may be addressed; `applications/bus.md` decides
what may be sent: pending-reply ownership makes a reply's origin
enforceable, and message-type policy refuses a confined peer's directed
signals, so a sandboxed peer permitted to call the portal cannot send it
a signal or a forged method return.

The image asserts its bus-holding applications. The second, web's link
intake (td-web/DESIGN.md §7), and the third, td-pdf-view's document
intake (td-pdf/DESIGN.md §8.5), each have their reviewed service decision,
their exact `org.td.web.*` or `org.td.pdf.*` grant and their boot oracle; a
fourth needs the same and must not weaken the assertion merely because
the broker mechanisms exist. The other applications, mail and news, hold
no name
(`applications/bus.md`).

For `td-compositor`, the minimum useful Firefox target is Software WebRender
over `wl_shm`; dmabuf must remain unadvertised until it works. The platform
gap is:

- add primary selection, then bounded drag and drop;
- add `wp_viewporter` and `xdg_activation_v1` for correct scaling and launch
  focus, and relative-pointer plus pointer-constraints for pointer lock;
- add text-input/input-method only with an actual IME, and fractional-scale and
  presentation timing when td supports non-unit scale;
- before admitting a browser trace, replace the fixture-sized shm/object
  assumptions with `applications/wayland-gap.md`'s per-client pool,
  aggregate-byte, surface-dimension, hidden-subsurface and
  callback-queue bounds. A 1080p browser copying through fbdev is a
  functionality proof, not a video-performance claim;
- treat `zwp_linux_dmabuf_v1` and DRI as later
  hardware-rendering increments (`applications/hardware-rendering.md`). They are required for full GPU and hardware
  video fidelity, not for the first offline page painted by Software
  WebRender.

Flatpak's authored context is intentionally not the td policy: it asks for
X11/fallback-X11, `devices=all`, `features=devel`, PulseAudio, PC/SC, CUPS,
network, persistent `.mozilla`, and several filesystem and bus grants. td
refuses X11, blanket devices and devel; uses the private application home,
Wayland, network and narrowly resolved download grant; and adds audio,
printing, smart cards and broader integration only in their own reviewed
increments.

**Replacing a seed with a source build changes nothing above the
recipe.** The manifest, identity, permissions, jail, store path shape and
every consumer stay as they are; the recipe stops consuming a pinned
archive and starts building from source, and `provenance` flips to
`source`. This is the property to protect in review: any design that
makes a seeded package *structurally* different from a source-built one
has broken it.

## Writable state stays in the home directory

Packages are shared between an application's runs; an application's own
data is not. Per-application state lives at:

```
~/.td/app/<name>/{home,config,cache,data,state}
```

bound into the jail as `$HOME` and the `XDG_*` directories
(`applications/jail.md`). td spells this itself rather than borrowing
upstream's `~/.var/app`, because nothing reads it from outside the jail.

Keeping state in `$HOME` survived a falsification attempt worth
recording, because it is the argument someone will re-make: moving it to
a read-only volume was proposed on the ground that `$HOME` would
otherwise be the only user-writable persistent execution on an immutable
td. That is false — `td-sh`'s `read_profiles` sources `$HOME/.profile` on
every login shell (`td-sh/src/main.rs:298`), on the writable Btrfs
`/var`. uid-1000 persistence already exists, so moving application state
would not change whether an attacker can persist.

**Per-app uids (`applications/privilege-separation.md`) are what change
who can reach it.** Once each application runs as its own uid,
`~/.td/app/firefox` is owned by that uid at mode 0700, so one
application's escape no longer reads another's cookies. It is **not free
of privilege**: an unprivileged process may write only an identity
`uid_map`, so a distinct uid needs `CAP_SETUID` in the parent namespace,
and uid 1000 cannot `chown` a state directory to an unrelated uid
without `CAP_CHOWN` or idmapped mounts. `td-authd`
(`applications/privilege-separation.md#elevation`) is the natural home
for both as enumerated operations — `map-subuid` over a namespace the
caller already created, and the state chown — authorized once at
**enrollment** rather than prompting per launch, since a prompt on every
application start is exactly the fatigue
`applications/privilege-separation.md#elevation`'s threat table refuses.

The state root is a **configuration value**, never a path baked into a
manifest or into jail policy, so relocating it later is not a migration.
`applications/host-mode.md` relies on that, and so does the package
root. The immutable `/etc/td-app.conf` records the version-1 image
contract:

```ini
format=1
package-root=/td/store
state-root=.td/app
registry=/etc/td-applications.tsv
launcher-table=/etc/td-launcher.tsv
```

The relative state root is resolved beneath the real user's home.
`td-jail` creates that writable directory on first launch. One exception is
deliberate: for a program that cannot start without a configuration (mail
and news, `applications/bus.md`), `td-firstboot` creates the application's
`config` directory ahead of its first launch, at sysinit, in exactly the
shape the jail requires — 0700 directories and 0600 files owned by the
user, handed over through their own descriptors, written once and never
rewritten. The jail's ownership rules are unchanged: it still refuses state
that is not the user's.

The application-identity preparation supports private account homes at
`/var/lib/td/applications/APP_UID`, retaining the same relative jail layout.
Only an installed, validated application account consumes its reservation.
Firstboot moves existing state behind a root-owned home, converts ownership,
then publishes that home to the app; it preserves credential-store ownership
and the logical human identity. The restart, refusal and startup assumptions
are specified in `td-authd/DESIGN.md` under Application state preparation.
The stock image activates application accounts together with launch,
cgroups, grants and socket authorization
(`applications/privilege-separation.md`).

## Activation and state

There is no install step and no installer binary for the packages in
the image (a Flathub application's cache is
`applications/updates.md#flathub-applications`'s and td-software's):
they are in the image; nothing is fetched, materialized or verified at
install time because there is no install time. What an installer would
do happens elsewhere:

| job | where it happens |
|---|---|
| identity allocation | build time, in the recipe |
| the permission defaults | build time — part of the jail spec (`applications/architecture.md#the-launcher`) |
| the launcher and resolver tables | build time, compiled from every shipped package's builder-authenticated metadata |
| the state directory `~/.td/app/<name>/` | first launch, by `td-jail`; or at sysinit, by `td-firstboot`, for a program that needs a first configuration before it can start (`applications/packages.md#writable-state-stays-in-the-home-directory`) |
| the per-user permission *override* | on demand, at first edit — a separate file, so the default stays immutable |

**Widening a grant must stay visible.** A default that is immutable does
not make an override safe, so a launch reports any grant beyond the
package's declared defaults. A permission model whose widening is silent
is not a permission model.

**Every account sees the same applications**, which follows from one
shared store. Where one account should not see one application, the
answer is a per-user hide list read beside the launcher table — not a
per-user package tier.

**Collection** is the store's, not this design's: a package is reachable
while a deployment names it, and deployments are retained two deep.

`verify` and `fsck` verbs do not exist. The deployment's payload digests
are checked at publish and at boot, and the payload is a read-only
image; a userspace hash sweep would re-check it with a weaker mechanism.
That is a statement about *publish-time* integrity, and it is worth
being exact: plain EROFS is not dm-verity, so nothing authenticates each
read at run time, and a process that can rewrite the backing file
defeats it. Applications are in exactly the position of the kernel, the
initramfs and td's own userland in that respect — an attacker who can
rewrite the image has already won more than an application — so a verb
that singled applications out would be theatre rather than defence.

## Deliberately not built

Recorded as refusals with their reasons, so that a later reader reaching
for one has to argue past this rather than rediscover it:

| not built | why |
|---|---|
| **target-side OSTree client** (repo modes, `.filez`/`.dirtree`/`.dirmeta`, GVariant) | Refused in general. `applications/packages.md#the-firefox-deploy-tree-proof` selects a bounded deploy importer; `applications/updates.md#flathub-applications` runs the same bounded reader on the target for signed Flathub applications only, with no repository modes, summary or installation machinery. |
| **runtime summary browsing, refs and updates** | Summary browsing stays refused. A mutable ref is never derivation input: no build reads a Flathub ref. `applications/updates.md#flathub-applications`'s applications follow one declared ref per application and runtime, as a hint whose answer must pass its admission rules. |
| **OpenPGP verification** | Not in any application, launcher or service. td-app (`applications/updates.md#flathub-applications`), an applet run as an application's account, verifies each Flathub commit with the bounded single-packet verifier of `applications/packages.md#the-firefox-deploy-tree-proof` against the key compiled into td-net; nothing reads a keyring, armor, summary signature or trust database. |
| **HTTP/TLS on the target** | What fetches on the target is all applets of the target-built `td-net`, among them `td-fetchd` (`applications/updates.md#td-mail-and-td-news`), which a jailed application reaches over a socket under `sockets=fetch`; td-app (`applications/updates.md#flathub-applications`), which fetches an account's Flathub applications outside any jail; `td-rust` (`applications/app-environment.md`), which downloads the pinned toolchain into an account's cache; Git's `git-remote-http` and `git-remote-https` helpers; and `td-curl`, a small download client also linked as `/bin/curl`, which says it is not curl. The applications themselves carry no TLS, resolve no names and hold no network; the control plane's `td-net` does this under the existing dependency exception, and the target's copy is the same tier rebuilt on the target toolchain. |
| **a target-side `fsck`/`verify` verb** | Refused. A package is in a read-only image admitted by a deployment manifest, so a userspace hash sweep would re-check it with a weaker mechanism (`applications/packages.md#activation-and-state`). **A refusal argued from a layout is only as settled as the layout.** |
| **OCI / container registries** | A second foreign format with the same objection as the first. td uses Flathub's signed OSTree commits directly; an OCI translation would add a second parser without removing the first. |

## Reuse from the control plane

| source | decision |
|---|---|
| `builder/src/sandbox.rs` | **rewrite** as `td-jail` — the namespace mechanics are the model, but its build-user ids, offline network, `/gnu/store` paths and trust model are all wrong here |
| `builder/src/store.rs` | **read, do not port** — the store semantics are the control plane's, and with packages in the store there is nothing on the target that creates a store path |
| `builder/src/elf.rs` | **never** — see `applications/app-environment.md`. Its debug handling stays in the builder; the read-only half (header parser, `PT_INTERP`, run-path and `DT_NEEDED` readers, the bounded link search, executable and static assertions) is `engine/src/elf.rs`, shared with the image build |
| `engine/src/rust_dist.rs`, `engine/src/elf_edit.rs`, `engine/src/tar.rs` | **reuse for pinned Rust downloads only** — `applications/app-environment.md`; application admission never invokes the ELF writer |
| `engine/src/dynamic_application.rs`, `engine/src/ostree_deploy.rs`, `engine/src/elf.rs` | **reuse on the target for `applications/updates.md#flathub-applications` alone** — the dynamic validator, the deploy materializer and the read-only ELF inspection they use; the materializer's no-replace publication is a parameter, so td-engine gains no syscall |
| `td-inflate/src/gzip.rs` | **shared bounded inflater in the control plane and target** — builder source extraction and the bounded deploy importer share this dependency-free, `no_std` gzip/raw-DEFLATE implementation; target callers also include td-util, PNG consumers and td-fetchd; the deploy importer decodes only authenticated Flathub objects |
| `net/src/http.rs`, `td-feed` | **reuse in the control plane, and on the target through `td-fetchd` and `td-app`** — exact immutable OSTree objects use td-net's bounded HTTP/TLS fetcher and a commit-specific authenticated local cache; the target's network clients are the same tier's fetch service (`applications/updates.md#td-mail-and-td-news`) and td-app's bounded Flathub reader (`applications/updates.md#flathub-applications`), and there is no target repository client |
| `engine/src/xz.rs`, `engine/src/bzip2.rs`, `builder/src/erofs.rs`, `builder/src/tar.rs` | do not port — these serve source extraction or the image writer on the control plane |
| `engine/src/nar.rs` | **needed, but only in the control plane** — `read_nar` is how host mode materializes a package (`applications/host-mode.md#what-it-is`). Nothing on the target extracts an archive. |
| `engine` SHA-256 | **not needed** — nothing on the target hashes a package; the deployment's manifest is the integrity check |

## The sandboxed-application marker

A foreign prebuilt payload is admitted to the store by a **type**, not by
a location. The type exists because the safeguards it must not weaken
were built for a different threat, *undeclared* host ingress —
build-host bits leaking into recipes — which `AssertStatic`
(`recipes/src/types.rs:201`) reds by refusing a regained `PT_INTERP` or
`DT_NEEDED` on the pre-libc rungs. A reviewed pin is *declared* ingress.
A rule that cannot tell the two apart will either admit the leak or
refuse the pin.

**It is a recipe-level marker**, because there is nowhere else to put it:
`Recipe.outputs` (`recipes/src/types.rs:781`) is names-only and no recipe
calls it. It must also reach `Recipe::to_json`, or the rule is enforced
in only one of the two places a plan is built — `td-builder`'s own
`build_plan_auto` sees the emitted JSON and nothing else.

**It cannot reach it by riding the source pin, and that is a real
constraint rather than a detail of where to write the field.**
`Recipe::to_json` (`types.rs:1012`) deliberately drops `source_pins`, and
a test named `source_pins_are_recipe_metadata_not_build_json`
(`types.rs:1108`) exists to keep it dropped: a pin is how a recipe was
authored, and the build JSON is what a derivation hashes. Emitting pins
into it would change every derivation hash in the tree for a metadata
reason. So the taint still ORIGINATES at the pin —
`applications/packages.md#the-sandboxed-application-marker` needs that,
for the reasons below — and what crosses the boundary is a **derived
recipe-level flag**, computed from the pins during evaluation and
emitted as its own key. The pin is the source of truth; the flag is its
shadow on the side of the wall where `build_plan_auto` lives.

`SourcePin` carries `foreign`, `Recipe` derives its own flag from the
pins at the single funnel every pin reaches a recipe through, and
`to_json` emits `"foreign": true` — only when true. Three things about
the shape are worth recording because each was a choice with an
alternative:

- **The recipe's answer is COMPUTED from its pins, not cached beside
  them.** A builder method would be a second source of truth for a
  trust answer; so would a cached field, because `source_pins` is
  public and consumers hold it — appending to that vector, or flipping
  a mark on a pin already in it, desyncs a cache silently. There is one
  source of truth and `is_foreign()` reads it.
  The taint is also STICKY under the pre-existing dedup: two pins under
  one key disagreeing about the answer is a conflict either arrival
  order could hide, so the mark joins the pin that is kept.
- **The pins name their marks in a ROSTER** rather than carrying
  `foreign: false` on all fifty-odd `PinDef`s, for UNSAFE.md's reason —
  the count is what a reviewer reads. A name-keyed roster has a hole, a
  declaration that reaches nothing reading as enforcement, so the
  roster is checked to name pin KEYS and
  never aliases: `materialize` marks on the pin's own key, and a pin
  foreign under one name and ordinary under another is the same bytes
  admitted twice under two trust answers.
- **What the marker defends against is MISTAKE, not a hostile recipe
  author.** Recipes are compiled Rust in this tree, so anyone able to
  clear a mark could equally not declare the pin. The mark is a review
  artifact and a machine-checkable one; it is not a sandbox around the
  catalog, and reading it as one would be the same overclaim
  `applications/packages.md#the-sandboxed-application-marker` corrects
  elsewhere.

An empty roster is exactly the condition under which every test over it
passes with the rule inverted. The decision functions therefore take
their roster as an argument and are driven with fixtures, including
through the production lookup over a real pin key. The real roster
contains exactly `ripgrep-seed-source`; tests assert both the count and
that it is the only marked pin. The wiring that supplies that roster
remains pinned in source, so replacing `FOREIGN` with an empty slice
cannot silently return the seed to the ordinary trust class.

The planning-time refusal that reads this mark, the containment edge and
the closure query are described below. One thing none of them closes:
the mark does not cross into the four-column source-pin TSV that
`td-feed` and the control-plane bootstrap parse into their own pin
types, so the fetch/warm side cannot yet tell a foreign pin from an
ordinary one.

**The taint starts at the source pin, not at the output.** Marking only
the finished package would leave the packaging recipe free to execute the
pinned foreign binary while building it, and would let a second recipe
consume the same archive and emit an *unmarked* output. So `foreign` is a
property of the fixed-output source pin, it propagates to every output
derived from it, and an unmarked descendant of a marked source is a
planning-time refusal in the shape `seed_digests.rs` already uses for
`provenance rejected`.

**The refusal is enforced in both places a plan is built**, and what it
enforces is the table below rather than the sentence above — because
those say different things. "An unmarked descendant of a
marked source" suggests the taint should SPREAD to the consumer; the
table says a marked path on `inputs`/`native_inputs` is *refused*, which
means there is no unmarked descendant to catch. A consumer that names a
payload as a tool does not become foreign, it does not build. The
sentence describes what would be needed if the tool channel admitted a
payload; the table is why it does not.

So marked-ness travels by RECIPE and the refusal reaches as far as the
graph does: `mid` naming a payload in `inputs` is refused, and so is
`top` naming `mid`, because `mid` never builds. Both plan builders
enforce it, which is the reason the derived flag had to reach the build
JSON at all: at eval, `classify_graph_inputs` refuses in the
`provenance rejected` shape; in `td-builder`, `auto_topo` refuses while
walking the emitted JSON, which is all that side ever sees. A `foreign`
key present but not a boolean is an ERROR there rather than "not
marked" — a restriction read from a damaged declaration must not fail
open.

The two channel rosters are named constants and asserted to partition
the same set, so a fourth declaration channel cannot be added to one
alone: added to the walk only, it is a path the table never rules on;
added to the refusal only, it is a path the plan never resolves.

**A marked PIN named as a tool is refused too**, because a recipe-level
check alone misses the case this section names FIRST. A recipe writing
`.inputs(&["app-archive"])` for a marked pin has the payload's own bytes
staged as a seed source and builds from them — and the pin attaches, so
the recipe is marked for it. A recipe-level check refuses only a
*consumer* of it, and there need not be one. That is precisely "the packaging
recipe free to execute the pinned foreign binary while building it",
arriving through the tool channel rather than through the output. So the
question asked per edge is "is this name a marked recipe OR a marked
pin". `source_input` is admitted only for the owning packaging recipe:
the recipe JSON carries a separate `foreignSource` mark, the assembler
withholds that archive from `TD_INPUT_MAP`, and `Unpack.input` reads it
through the local `{payload:<recipe>-source}` entry. That name is distinct from
the `sourceInput` pin key when a recipe renames or shares a source. The
entry may not also be listed explicitly in `payloadInputs`; only the
source-specific mark moves it to DATA. The aggregate `foreign` mark cannot make
that decision because it may come from some other attached pin.

That half is enforced where the CATALOG is known — at eval, plus a
catalog sweep — and **not** in `td-builder`, which cannot enforce it: a
pin's mark does not cross into the build JSON, so a non-owned input is
just a name the map resolves. It is the same gap as the source-pin TSV
above and closes with it. Until then the division is: `td-builder`
refuses a marked RECIPE on the tool channel, and the pin case is refused
before any recipe JSON exists.

**"Propagates to every output derived from it" cannot be read over the
`payload_inputs` edge.** The image recipe consumes an
application through that channel by construction, so unrestricted
propagation makes `root.erofs` — and therefore the deployment, and
therefore td — a marked foreign output, which is both absurd and the end
of the closure query that was the point. The distinction is real rather
than a carve-out: **a derived output is one built FROM a payload, and an
image is one that CONTAINS it.** Deriving takes the taint; containing
takes a different mark, `contains_payloads: {paths}`, which is what the
closure query reads for its provenance claim, "built from pinned sources
by the declared trust roots, apart from these".
A containment edge is exactly `payload_inputs` and nothing else: the
graph could not otherwise tell the two apart, and neither could a
reader.

The closure query over the recipe graph is `td-recipe-eval
payload-closure [TARGET…]` (default `system-x86-64`). It is PURE — it
reads the catalog and builds nothing — so it is a question anyone can ask
of a checkout. The complementary built-byte query is `td-recipe-eval
application-closure TARGET`; the distinction is important because only
the latter can prove a store edge created by `spec`.

`contains_payloads` is the ANSWER rather than a declared key — no output
carries a `{paths}` field, and grepping for one finds this paragraph and
the Rust function that computes it. It is COMPUTED from the graph for the
reason `is_foreign` is: a declared set is a second source of truth for a
trust answer, and the graph already carries the edge. What it names are
recipe NAMES, not store paths — a name resolves to a path only in a plan,
and a query that had to build one would not be answerable of a checkout.
The answer is two counts and a line per marked path, TAB-separated and
fixed-arity — shown aligned here, and a parser should split on tabs:

```text
members	66
unmarked	66
audited-seeds	59
payload	recipe	firefox
payload	pin	firefox-archive
```

The counts come out of one walk on purpose. With nothing marked the list
is empty, which is exactly what a query that walked nothing prints — so
`66 of 66` is what tells a true answer from a broken one, and `0 of 0`
is the shape a test refuses. It is the same empty-roster trap the mark
itself had, answered with a number rather than with a fixture.

**The second line is NOT spelled `source-bootstrapped`, and that is not
a wording preference.** The count is
members minus marked payloads, and members of this very closure are
prebuilt or built by prebuilt tools: `rust-toolchain` is the upstream Rust
release, the Debian build root compiles the source-built C members, and
`glibc-x86-64` and `gcc-runtime` import Debian runtime bytes. Both are td's
declared trust roots, which TRUST.md's claim names as its own exceptions —
"no foreign binary other than the Debian build root's tools and reviewed
runtime exports, the upstream Rust toolchain, the non-executable pinned
upstream data below and the device firmware after it" — and
`applications/packages.md#the-sandboxed-application-marker`'s mark is
about APPLICATION payloads and says nothing about them. A line spelled
`source-bootstrapped 66` would therefore deny something td declares, and
a reader parsing it as "nothing prebuilt is in here" would be wrong. So
the wire says `unmarked`, the design sentence stays what it is, and
`audited-seeds` — the distinct seed inputs the planning pass classified
— is printed beside it so the seeds are visible rather than absent.

A member built or imported in the Debian build root (TRUST.md, "Debian
build root") uses tools or bytes td did not build, so the answer names
the root beside it as a build-tool trust root, one fixed-arity line per
such member, after the payload lines:

```text
build-root	debian	linux-x86-64
```

It is still counted as `unmarked`: the mark is about application
payloads, and the kernel is compiled from its pinned source.

The two imported Debian runtime members additionally report
`upstream-runtime\tdebian\t<stem>`. They remain unmarked, like the
upstream Rust toolchain, but are not source-built. Static consumers inherit
their prebuilt code; a closure's runtime lines make that dependency visible.

Device firmware (TRUST.md, "Device firmware") a member stages is named
next, one `device-firmware\tlinux-firmware\t<pin>` line per pin; only
the `device-firmware` recipe may stage it. It is
unmarked and counted among the audited seeds, like pinned data, but it
is code a peripheral runs, so the answer says so rather than leaving it
inside the count. CPU microcode (TRUST.md, "CPU microcode") follows it,
one `cpu-microcode\tvendor\t<pin>` line per pin, staged only by the
`cpu-microcode` recipe, on the same terms for code the host CPU runs.

A marked pin is reported BESIDE the output built from it rather than
instead of it: the archive's bytes are a store path of their own, so the
two are two paths the claim does not cover. Neither is a closure MEMBER
in the count — a pin is bytes, not a recipe — so pins are listed and
members are divided.

The query REFUSES rather than reports when a marked path reached the
closure over a tool edge, and it does so by RUNNING the planning pass
rather than by re-checking after it: the same `classify_graph_inputs`
that decides provenance also carries the tool-channel refusal, so
"everything reported here arrived over a containment edge" is
established by the pass the query runs first.

What keeps the taint off the containment edge is one absence, and it is
asserted rather than assumed: `inputs`, `native_inputs` and
`source_input` all attach the named key's source pin to the recipe, and
`payload_inputs` does not. An image naming a payload as DATA is
therefore marked for nothing, which is what stops `root.erofs` — and the
deployment, and td — being a foreign output. The test uses a REAL pin
key, because with a made-up one nothing attaches on any channel and it
could not tell a channel that attaches from one that does not.

`td-builder` has no equivalent: a pin's mark does not cross into the
build JSON, so that side cannot answer the pin half at all. The query
lives where the catalog is known.

### What "never a build input" can and cannot mean

Stated flatly it is **false**, and structurally so. The image recipe
declares everything the image contains in one input list and moves each
into the erofs tree by `{in:NAME}` template, so a shipped application
*must* appear there or it cannot be in `root.erofs`; `system-x86-64.rs`
states the rule itself — *"a store item reaches the erofs root by
CopyTree or StageRuntimeClosure; being a recipe INPUT only makes the path
resolvable at build time."* An application must likewise name its
runtime, or the spec cannot spell it.

Worse, those edges **cannot express the distinction**: `inputs`
and `native_inputs` are `.chain()`ed into one iterator by every consumer
(`check_runner.rs`'s `classify_graph_inputs`, `catalog_seed_universe`,
`builder/src/main.rs`'s `inputs_from_recipe_json`), and edges carry no
label saying *why* an input is there. A check would see "image recipe →
firefox" and be unable to tell payload from compiler.

So the marker adds a **separate declared channel** rather than a
predicate over the existing one:

| channel | permitted for a marked path | meaning |
|---|---|---|
| `payload_inputs` | **yes** | staged as data — copied into an image, or named as a runtime to be mounted. Never executed, never linked against |
| `inputs` / `native_inputs` | **refused** | the tool, compilation and execution channel — where undeclared ingress would enter |

and the enforceable claim is **"never a tool, compilation or execution
input to a source-built output"**. The image-assembly and
runtime-reference edges are then ordinary `payload_inputs`, not exceptions
carved out of a rule they would otherwise break.

**Execution is not a graph property, and an argv scanner is not the
answer to it.** A step can name a payload legitimately and still run it:
`Step::Run`'s argv expands `{in:NAME}`, and the image recipe already
executes declared inputs this way. A scanner over every recipe's argv
and templates, refusing any `payload_inputs` path that reaches one, is
SYNTAX. A build tool that can see the payload can concatenate the path,
read it out of a file, walk the store to find it, or exec something an
earlier step already copied. Every one of those satisfies the scanner.

**The argv/template scan** is therefore only what it is worth: a
cheap pure pass in `classify_graph_inputs` that catches the honest
mistake — a recipe naming a payload where it meant a tool — and reports
it at planning time with the recipe, step, field, payload name and line,
rather than as a step that fails inside a sandbox for no visible reason.
It is deliberately described as an audit rather than enforcement: the
separate input map and the `noexec` bind below remain the boundaries.
The pass is at `td-recipe-eval`'s production planning boundary; invoking
the runner-private `td-builder build-plan --auto` backend directly is
outside that boundary and still gets the expander's fail-closed error.

**A marked payload cannot simply be kept out of every `Step::Run`
sandbox**: every step of a build runs inside ONE sandbox invocation, and
`Unpack`/`CopyTree`/`StageRuntimeClosure`/ `CompileApplicationTables`
are performed by `td-builder` *in that same sandbox* — so a payload the
data operations can read is necessarily mounted while a `Step::Run` also
runs. Per-step mount manipulation would close that, and it would mean a
new `unsafe` call site in `build.rs` outside the one the control plane
records. So the enforcement is split in two, and neither half is a scan:

- **Resolution.** A payload is withheld from `TD_INPUT_MAP` at assembly
  and placed in `TD_PAYLOAD_MAP`. The outer spec compiler resolves an
  application's runtime through the declared payload set for every
  application-capable build system, then the sandbox strips the map before a
  non-mesboot package process starts. Such an application may declare exactly
  that runtime payload and no extra; mesboot reaches other payload data by a
  template token of its
  own, `{payload:NAME}`, which resolves ONLY in `Unpack`'s `input`,
  `CopyTree`'s `from`, `CopyFile`'s `file`, `StageRuntimeClosure`'s
  `roots`, and `CompileApplicationTables`' `packages` and `runtimes`. A
  command-bearing step has no name
  for a payload — `{payload:…}` there is an error, not a miss, and
  `{in:PAYLOAD}` is an error naming the rule rather than the ordinary
  "no such input", which would send a reader hunting a lock entry that
  was withheld on purpose. **A `glob:` argv element is confined to the
  build's own tree** as part of the same half, because `glob:` splices
  directory entries straight into argv, and `{in:<any input>}/..` is the
  store directory — so `glob:{in:zlib-x86-64}/../*-firefox-140` names a
  payload on a command line with no `{payload:}` and no `{in:PAYLOAD}`,
  defeating this bullet through a template that resolves something else
  entirely. Every `glob:` in the tree already reads `{root}`, so the
  confinement costs nothing; what it shows is that "has no name for a
  payload" is a claim about EVERY way argv is built, not only about the
  expander.
- **Execution.** A declared payload's sandbox bind is `ro,noexec`. That
  is the half the scanner could not be for DIRECT execution:
  concatenating the path, reading it out of a file, or walking the store
  all still find the bytes, and the kernel refuses to run them from
  there.

**`noexec` is not the whole property, and saying so is the point of
writing it here.** A `Step::Run` can copy the payload into `{out}` or
`/tmp` — both writable and executable — and run the copy; a script can
be handed to an interpreter, which never execs the file at all. So the
enforceable claim is *narrower* than "cannot be executed": it is that a
recipe cannot NAME a payload in a command, and cannot execute one where
it lies. What defeats the copy is the payload not being in the
filesystem during a Run step at all, which needs the per-step mount
masking above and a new `unsafe` call site to implement. Until that
lands, the three mechanisms are in DEPTH rather than complete:
resolution stops the accident, `noexec` stops the shortcut, and the
marker plus the closure query are what make the remaining case
auditable rather than prevented. This is the same shape as
`applications/packages.md#the-sandboxed-application-marker`'s own
"direct execution outside a jail is not prevented" — a claim about the
path td provides, not about what the bytes cannot be made to do.

Refusals hold the channel shut at both ends, and they are at both ends
because a rule enforced only where a recipe is WRITTEN is a rule a
damaged derivation walks around. At declaration: a name in both
`payloadInputs` and `inputs`/`nativeInputs` is refused outright rather
than resolved by precedence. An explicitly duplicated `sourceInput` is
also refused: a marked source joins the data map from `foreignSource`,
while an ordinary source would still reach the build as `TD_SRC` — the
same channel through another door. A `payloadInputs` that is not an
array, or holds a non-string, is
refused rather than filtered, since a malformed declaration of a
restriction must never be read as an absent one; and an entry no lock
entry resolves is refused, because a declaration that reaches no path
reads as enforcement and is none. At the builder: a `TD_PAYLOAD_MAP`
present but malformed is an error rather than "no payloads", an entry
matching no closure item is an error, and the two maps are checked
disjoint by PATH — a payload aliased under an input name would resolve
for a command-bearing step, since the runtime resolver compares names.
The drv's environment is refused outright if any key repeats, because
its readers disagree about which copy wins: a variable asked for by
name answers with the first, while the environment handed to the build
keeps the last, so a `TD_PAYLOAD_MAP` written twice would plan the
mounts from one map and resolve `{payload:…}` from the other. The
Mesboot alone exposes the map through typed data steps. Other build systems may
declare exactly one payload only for an application's outer spec compiler, and
the map is stripped before their package process starts.

State the limits, since this section's whole method is to. `noexec`
stops execution and NOT linking — a compiler handed the path could still
link against what is there, which is why the mount plan
(`applications/jail.md`) rather than this is what makes "never linked
against" true at run time. Only the DECLARED payload roots are marked,
not their transitive closure:
`applications/packages.md#the-sandboxed-application-marker`'s case rests
on a foreign payload being self-contained, carrying none of td's store
hashes, and a marked runtime being its own declared payload — a payload
that did drag td-built dependencies in would leave those binds
executable. And the payload set travels in the drv's own `env`, so it is
hashed derivation data and cannot change without changing the
derivation; every payload key is omitted when unset.

The pass does not borrow `shared.rs`'s `command_texts`: that helper
covers four of eighteen `Step` variants, is `#[cfg(test)]`, and omits
`Step::Run`'s `env` — exactly where an image recipe supplies `PATH`.
Instead an exhaustive match visits every field the builder's template
expander visits, including environment values, and deliberately skips
literal labels and `SubstituteText` edit text that the builder does not
expand. `{payload:NAME}` is admitted only in `Unpack.input`,
`CopyTree.from`, `CopyFile.file`, `StageRuntimeClosure.roots`, and
`CompileApplicationTables.packages` and `runtimes`; `{in:NAME}` cannot
launder a declared
payload through those fields either. That exhaustiveness makes a new
`Step` variant or field a compile failure until its template visibility
is decided, and the test table is checked against the production field
visitor and the builder's ordinary/data expansion-site counts. It is
still syntax; the point of the paragraph above is that it does not have
to be the mechanism.

### Direct execution outside a jail is not prevented

A marked payload sits at a readable store path, so nothing stops
`execve` on it — a launcher is a convention, not a boundary, and
`/td/store` cannot be mounted `noexec` because td's own binaries are
there too. Closing that with the payload's own interpreter is refuted;
the argument is recorded because it is seductive and because the
refutations are what any attempt has to beat.

*The argument.* A seed's `PT_INTERP` is `/lib64/ld-linux-x86-64.so.2`,
which resolves only inside the jail, where mount step 5 links `/lib64`
into the runtime at `/usr`. It does not resolve on td's image root
(only a devbox's boot links a server's, td-forge/DEVBOXES.md, "Foreign
glibc programs"):
dynamically linked td userland and the on-demand Rust toolchain
executables carry td glibc's store loader as `PT_INTERP`, never
`/lib64`, so no seed's `/lib64` interpreter resolves on the image root.
So — the argument goes — a payload exec'd outside a jail fails `ENOENT`
before one instruction of its code runs.

*Four ways it does not hold.* **The loader is a program, and it is in
the store.** `ld-linux-x86-64.so.2 --library-path <runtime> <app>` loads
and runs an executable whose own `PT_INTERP` is never consulted; the
runtime ships that loader at a readable store path, so the bypass needs
nothing the payload does not already ship with. **A static executable
has no `PT_INTERP` at all** — `binfmt_elf` needs no interpreter for one,
so a Go binary or anything against musl runs with nothing to fail on.
**The kernel prerequisite (`applications/kernel-prerequisite.md`) hands
every uid-1000 process the jail's own first move**: with `USER_NS` on
for the machine, anything can `unshare(CLONE_NEWUSER | CLONE_NEWNS)` and
bind a `/lib64` of its own, so "absent from the image
root" stops being a property of the machine and becomes one of a
namespace the attacker picks. And **a source-built package is strictly
worse off**, because its interpreter is a store path that exists by
construction.

**So the honest statement is the one
`applications/packages.md#the-sandboxed-application-marker` closes with:
a marker is a claim about provenance, and a jail is a claim about
reach.** What runs outside the jail is a uid-1000 process with exactly
the authority the invoking user already had — it reads that user's files
because it IS that user, not because confinement failed. td loses
nothing it had; what it does not get is a guarantee that the bytes
cannot run except behind `applications/jail.md`, and no sentence
anywhere may assume one. The `PT_INTERP` property is still worth
asserting, demoted to what it actually is: **a check that the ordinary
path is the jail** — the supervised launch reaches
`applications/jail.md` or fails, rather than half-working outside it and
leaving an operator to wonder which happened.

*What would make the strong claim true*, so a later landing amends a plan
rather than inventing one: per-app uids with each payload readable only
to its own, or a payload subtree bound `noexec` that td's own binaries do
not live under. Both are real mechanisms and neither is here. Until one
is, **say that td's supported run path puts applications behind its
boundaries, never that they "can only run" behind them.**

Deliberately **not** done: retargeting a payload's interpreter into the
store the way the upstream Rust toolchain's is. That would make the
payload no longer the pinned bytes, and it is the jail's job to supply
the runtime.

### The library check is a smoke test, and is stated as one

`DT_NEEDED` holds sonames, not paths. Resolution depends on
`RPATH`/`RUNPATH`, `$ORIGIN`, the loader cache and the mount namespace,
and `dlopen` is invisible to any static scan — Firefox dlopens ffmpeg and
NSS, glibc dlopens NSS modules driven by the `/etc/nsswitch.conf` the
mount plan writes, and `StageRuntimeClosure`'s own documentation already
records that *"script interpreters and data-only `dlopen` paths are
outside this step's graph"*.

So the check is: every `DT_NEEDED` soname is satisfied somewhere in the
**application ∪ runtime** closure — not "inside the runtime", since
application-private DSOs under `/app/lib` are ordinary and legitimate.
The *guarantee* comes from the mount plan, not the scan: inside the jail
there is no host filesystem and no td `/usr`, so there is nothing else
the loader could bind to. The scan catches a package that would fail at
launch; the namespace is what makes it safe. Calling it "`AssertStatic`'s
inverse" would overstate it by an order of magnitude — that is a per-file
header check with no graph view.

### The closure query, and the edge it would otherwise miss

Assertion 3 — that a closure query can answer *"built from pinned sources
by the declared trust roots, apart from these marked paths"* — uses
`store_db_read.rs`'s `closure`/`closure_roots` as the machinery.

One gap has to be closed for it to be true. td discovers closure edges by
**scanning output bytes for store hashes** (`builder/src/scan.rs`), and a
self-contained foreign payload contains none of td's. The
application→runtime edge therefore exists only if the recipe-generated
spec spells the runtime's **full store path** — so it must, and
`applications/architecture.md#the-launcher` says so. A spec naming the
runtime by short name would leave the closure under-reporting and a
future collector free to reclaim a live runtime.

`payload-closure` walks declared edges in the catalog; it never opens
the store DB and never scans a byte. Everything that follows from that:

- It is answerable of a checkout, with nothing built.
- It cannot see the edge above. A spec that named its runtime by short
  name would still be *declared* as a `payload_inputs` edge, so this
  query counts the runtime while the built closure omits it. The recipe
  answer and the store answer would disagree, and only the store one is
  about what a collector will do.
- It is therefore not the collector proof. `application-closure TARGET` builds
  an application, reads its canonical `spec`, asks `td-builder store-closure`
  for the root in the accumulating td store DB, and refuses unless the app root
  and the exact runtime output selected by the declared payload edge are both
  present. It also binds every graph-marked recipe and pin to the output or seed
  path the same plan selected, reporting each as `retained` or `build-only`.

For the first seed the result is two retained store members: `ripgrep-seed` and
`empty-runtime`. The foreign recipe output is retained and the pinned upstream
archive is correctly `build-only`: the recipe copied its authenticated bytes
into the package, so the archive remains a provenance input but is not a live
runtime reference. This distinction is why the query prints both the registered
store closure and the reviewed graph marks instead of pretending every build
input is a collector edge. A short runtime name, a mismatched store output, a
missing DB edge, or a missing reviewed pin mapping is a refusal.

Its output is TAB-separated and exposes both answers explicitly:

```text
members	2
unmarked	1
recipe-members	2
audited-seeds	1
application	ripgrep-seed	/td/store/<hash>-ripgrep-seed-16.0.0
runtime	empty-runtime	/td/store/<hash>-empty-runtime-1
store	/td/store/<hash>-empty-runtime-1
store	/td/store/<hash>-ripgrep-seed-16.0.0
payload	recipe	ripgrep-seed	/td/store/<hash>-ripgrep-seed-16.0.0	retained
payload	pin	ripgrep-seed-source	/td/store/<hash>-ripgrep-seed-source	build-only
```

A closure member built in the Debian build root adds the same
three-field `build-root	debian	<stem>` line the closure query prints,
after the payload lines.

### Metadata, exports, and what the marker does not do

The payload's metadata is normalized at build: no setuid or setgid bits,
no file capabilities, no security xattrs, no device nodes, no symlink
escaping the tree. Foreign `exports/` bytes are not trusted. The launcher row
is the first exception only because the outer builder creates it from typed
recipe metadata after the package namespace has gone; its name is checked
against reserved names and the `/bin` applet farms
(`applications/architecture.md#the-launcher`), so a foreign package
cannot claim `sh`.

The fourth assertion is the ordinary one: a **reviewed pin with a
compiled expected digest**, so adding an application is a reviewed line
like every other seed.

**The marker does not make the payload trusted, sandboxed or safe** —
`applications/jail.md` does that at run time, and a marker is a claim
about provenance where a jail is a claim about reach.

**And it does not make a seeded package structurally different from a
source-built one**, which `applications/packages.md#the-seed-path`
requires. The marker is *metadata on the recipe*: the manifest, spec,
layout, identity, permissions and jail are identical either way. A
source-built package satisfies neither the interpreter assertion nor the
payload-channel restriction, and does not need to — it is not foreign.
What `applications/packages.md#the-seed-path` protects is the shape of
the package and everything above it, and that is untouched.
