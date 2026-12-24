# Service bundles on the generic td server

**Status: proposal, reviewed.** The owner has settled the decisions
listed under "Decisions". The manifest model
(`engine/src/service_bundle.rs`), the `forge-bundle` recipe and the
`td-builder bundle` export are built ("Building a bundle"), and so are
service accounts' ledger rows, table and boot publication ("Accounts"),
td-svc's bundle table, bundle rules, `listen=` and `services-prepare`
with the manifest's renderer ("Listening ports", "Boot"), and td-admin's
service verbs ("Operations"). The forge still runs from its own image
("Moving the live forge"). The normative documents it names
(`TRUST.md`, `td-svc/DESIGN.md`, `td-update/ADMIN.md`, `AGENTS.md`) are
amended in the increments that build each part, not by this document.

A **service bundle** is a self-contained tree of td-built programs and
data that runs a network service, such as the forge or the mail server,
on a generic td server. The trusted build machine builds it with
td-builder from the pinned recipe graph. An operator copies it over the
admin SSH key, and td-admin installs it under `/var/opt/<service>/`.
td-svc then runs it from there. A service update then needs no
`update-from-source` and no reboot. The server image itself knows
nothing about any particular service.

Bundles add a third tier beside the two the principles already name.
The system deployment is one thing, booted from `current` or
`previous` (principle 6). Applications run many, side by side with a
pointer. Services work the way the application tier was meant to:
versions side by side under `/var/opt/<service>/`, with `current` and
`previous` pointers, outside the deployment and outside `/td/store`.

`/td/store` is a read-only part of the booted deployment, and only
td-update's builder adds to it, so a bundle cannot go there. Bundles
live on the persistent `@var` subvolume, which is mounted
`rw,nodev,nosuid`, so bundle programs can run there but can never be
setuid.

## The model in brief

- The forge VM runs `server-x86-64`, the same image every td server
  runs. It holds no td-forge, no td-db-server, no td-https and no forge
  account.
- `td-builder bundle forge` on the trusted build machine builds the
  `forge-bundle` recipe and writes `forge-<sha256>.nar`.
- `ssh td-admin@HOST service-install forge SHA256 < forge-SHA256.nar`
  stages, verifies and installs it, then starts its units.
- `service-update`, `service-rollback`, `service-remove`,
  `service-status` and `service-config` cover the rest of its life over
  the same key.
- Every bundle executable is a static PIE, so it runs the same on any
  image, whatever commit that image was built from.
- The manifest declares accounts, directories, units, ports, readiness
  probes and state versions. It keeps mistakes out, but it is not a
  boundary against the operator: the admin key already decides what
  runs on the machine.

## Bundle layout and identity

### Recommendation

```text
/var/opt/forge/                     root:root 0755
  bundles/<sha256>/                 root:root, read-only tree
    manifest                        what the bundle asks for
    provenance                      commit, recipe output hash, claims
    bin/td-forge                    static PIE executables
    bin/td-db-server
    bin/td-https
    lib/debug/bin/td-forge.debug    debug companions, as in recipe outputs
    lib/debug/.td-assembly-exception
    share/forge.tdb                 data the programs read
    share/forge-db.conf
  current -> bundles/<sha256>
  previous -> bundles/<sha256>
  selection                         root-only transition record
  config/                           root-owned operator inputs
  state/                            service-owned directories
  backups/                          pre-migration backups (optional)
```

- **The service name**: lowercase ASCII letters, digits and `-`, 1 to
  32 bytes, starting with a letter. Names in use: `forge` and `mta`.
- **Identity**: a bundle's ID is the SHA-256 of its NAR serialization,
  written as 64 lowercase hex digits. NAR is the canonical form
  td-builder already hashes store paths with. It records no timestamps,
  owners or ordering accidents, so two machines that build the same tree
  get the same digest. The digest names the directory, the operator
  types it on the command line, and the installer checks against it.
  `service-status` shows the first 12 digits.
- **Source commit**: `provenance` is part of the hashed tree. It holds
  the full source commit and whether the checkout was clean, the bundle
  recipe's name and version, the recipe output's own NAR hash, and the
  provenance claims the closure query gives for that output (the
  `upstream-rust` and `upstream-runtime` lines, and any others). Because
  the file is inside the hash, the digest binds the commit claim. That
  claim is the build machine's word, exactly as a source-built
  deployment's embedded commit is (`td-update/ADMIN.md`, "Job
  lifetime"). The recipe output hash is what a second builder compares
  to confirm the build. The file is line-oriented printable ASCII, at
  most 64 KiB: `format=1`, `service=`, `recipe=`, `version=`,
  `output-nar-sha256=`, `commit=` and `tree=clean` or `tree=dirty`, in
  that order, then one `claim=` line per line of the closure report,
  its tabs written as spaces. `parse_provenance` in
  `engine/src/service_bundle.rs` is the reader.
- **Contents**: everything a running instance executes or reads, apart
  from the kernel and the few image tools the manifest names ("Image
  interface" below). The tree is root-owned. Directories are 0555,
  executables 0555 and other files 0444, and no service account can
  write any of it.
- **Shape**: the top level holds only `manifest`, `provenance`, `bin/`,
  `lib/` and `share/`. `bin/` holds only the executables, each named
  as a manifest command's program may be and each a static PIE. `lib/` holds only `debug/`,
  which holds only `bin/` (one `NAME.debug` per executable, matched by
  build ID) and the profiler's assembly marker. `share/` holds
  directories and non-executable, non-ELF files. The tree holds no
  symlink, device, socket or FIFO anywhere, so nothing in it can point
  out of it.
- **Pointers**: `current` and `previous` are relative symlinks into
  `bundles/`. A switch writes `current.new`, renames it over `current`,
  and syncs the directory, so a reader sees either the old pointer or
  the new one, never neither.
- **Retention**: at most three trees: `current`, `previous`, and the one
  an operation is installing. After a successful install or update,
  every other tree under `bundles/` is deleted. Rollback swaps
  `current` and `previous` and deletes nothing.
- **State is never inside a bundle.** Durable state lives in declared
  directories under `state/` or in a declared account's home
  (`/var/home/<account>`, the convention the forge's accounts already
  use). A bundle switch does not touch state. State has its own version
  ("State versions and migrations").

### Alternatives

- *Directories named for version or commit* (`forge/2026-12-20-abc123/`)
  read more easily but are not unique: two builds of a dirty tree, or of
  one commit with different pins, would share a name. The digest is
  exact, and `service-status` shows the commit.
- *A second store* (`/var/td/store`), with store-path names and a
  profile pointer, looks like Nix profiles. But td's programs bake
  `/td/store/...` paths in when they are built, so a second root only
  helps after a path rewrite, which td refuses to do ("Target artifact
  graph"). It adds a store without solving the runtime question below.
- *Bundles in `/var/lib/td-services/`.* `/var/opt` is what the owner
  asked for, and it matches the FHS meaning of add-on software with
  variable data beside it.

## Runtime libraries

### What a td binary needs today

Every Rust output links through td-link. By default the output is
dynamic. Its `PT_INTERP` names td glibc's loader at
`/td/store/<hash>-glibc-x86-64-<version>/lib/ld-linux-x86-64.so.2`, and
its run path names that glibc output and the gcc-runtime output, all
fixed when it is built (`td-link/DESIGN.md`, "What it links"). The
hash in that path is input-addressed. Any change to the glibc recipe,
the `debianRuntime` transform version or the Debian root lock gives a
new path. A dynamic binary built from newer main therefore fails to
exec with `ENOENT` on an image whose glibc path differs. That happens
even when both glibc builds are the same upstream release.

With `.static_link()`, a recipe builds a static PIE instead:
`+crt-static`, which makes td-link link with `-static-pie`, so there is
no `PT_INTERP`, no `DT_NEEDED` and no run path. The kernel still
randomizes the load address. td-builder's install loop asserts that
shape for every listed binary (`builder/src/build.rs`). The forge's
three programs, `td-forge`, `td-db-server` and `td-https`, are already
built that way.

### Recommendation: every bundle executable is a static PIE

The bundle recipe accepts an ELF only in the shape
`assert_static_pie` already checks, by `static_pie` in
`engine/src/service_bundle.rs`, which the installer shares. It refuses
an interpreter (`PT_INTERP`), a needed library (`DT_NEEDED`), a run path
(`DT_RPATH` or `DT_RUNPATH`), an executable loaded at a fixed address
(`ET_EXEC`) and a shared object (`ET_DYN` without `DF_1_PIE`), each
with its own error naming the file. Anything but a whole x86-64 ELF64
of the current version, with at most one dynamic segment of whole
entries ending in `DT_NULL`, is refused as malformed. The installer
checks again on the target, after unpacking. Under this rule a bundle's
code depends on the image for only three things: the kernel's
system-call interface, the files it opens, and the image tools it
executes. So an image and a bundle from different commits keep working
together, in either order.

Static glibc keeps two edges, and both are already true of the forge's
static programs:

- Name lookups: glibc 2.34 and later build the `files` and `dns` NSS
  services into libc itself, and the imported glibc is 2.41. So
  `getaddrinfo`, and the passwd lookups Rust's standard library makes,
  load no module. An `nsswitch.conf` naming any other service would make
  static glibc try to `dlopen` one. td's images ship no `nsswitch.conf`,
  and glibc's built-in default uses only `files` and `dns`.
- `iconv`, locales and `dlopen` are unavailable in the usual way. td's
  Rust services use none of them.

A bundle program finds its siblings and data through its own path,
`std::env::current_exe()` (`/proc/self/exe`), never through `/bin` or
`/etc`. td-svc starts units by their versioned path
(`/var/opt/forge/bundles/<sha256>/bin/td-forge`), so a running
instance keeps using its own version's `td-db-server` and `forge.tdb`
even after `current` moves. A process started after the switch uses
the new version.

### Alternatives

- *Building against the image's runtime.* This works only when the
  bundle and the image share a glibc store path, which ties every
  bundle to one image commit. That defeats the purpose. Rejected.
- *Carrying the runtime closure and starting through its own loader*
  (`bundle/store/...-glibc/lib/ld-linux-x86-64.so.2 --library-path ...
  bin/prog`). An explicit loader works for the first exec only. When
  the program executes a sibling by path, the kernel reads that
  sibling's `PT_INTERP` and fails. Rewriting interpreters is the
  post-hoc prefix rewrite td refuses.
- *Carrying the closure and binding it at its own name.* Each store path
  the bundle carries is bind-mounted read-only at its own
  `/td/store/<name>` inside a private mount namespace for the unit,
  which td-jail already knows how to build. This is the only option that
  runs unmodified dynamic programs, such as PostgreSQL or git. Store
  names are input-addressed, so a path the image also holds has the same
  derivation, and the installer can compare NAR hashes. It needs a
  td-jail profile for services and an `UNSAFE.md` amendment for the
  mount surface. It is the defined extension for when a dynamic program
  must ride in a bundle. Only the PostgreSQL option for td-mta needs it
  ("td-mta").

## The service manifest

The installer holds the admin key, and installing a bundle means
running the operator's code. The manifest is therefore **not a security
boundary against the operator.** It exists for clarity: one file says
everything the service needs from the machine. It also prevents
accidents: a mistaken bundle cannot take over the console, a system
account, the SSH port or the boot health chain. The rules are enforced
once, in the shared validator that both td-builder (at build) and
td-admin (at install) run, and td-svc checks the structural ones again
when it loads the table.

### Format

The format is the stanza syntax of `/etc/td-svc.conf`, so unit stanzas
read almost exactly like the table they become. A `[service]` stanza
comes first, then account, directory and unit stanzas. Unknown keys,
keys that do not apply, repeated keys and lines that are not
`key=value` are all refused, as td-svc's own table refuses them
(`td-svc/DESIGN.md` §3, "Nothing is accepted-and-ignored").

The syntax is stricter than td-svc's own table, so that a manifest is
spelled one way and its unit stanzas render into the table unchanged:

- The manifest is printable ASCII and line feeds, at most 64 KiB, with
  lines of at most 4096 bytes. Blank lines and lines starting with `#`
  are skipped, and spaces around a line, a key and a value are trimmed.
- Headers are exactly `[service]`, `[account NAME]`,
  `[runtime-dir NAME]`, `[state NAME]` and `[unit NAME]`, with one space.
  Stanzas come in that order: the service, then accounts, then
  directories (runtime and state in any order), then units.
- Every key needs a value. `after=` and `requires=` are comma lists, as
  in td-svc. `image-tools=`, `config=` and `listen=` are space-separated
  lists without repeats. A command (`exec=`, `ready=`, `backup=`,
  `restore=`) is words separated by spaces, with no quote or backslash,
  since td-svc's argv splitter would interpret them.
- Numbers are canonical decimal, with no sign and no leading zero.
  Deadlines (`ready-timeout=`, `timeout=`, `stop-timeout=`,
  `install-timeout=`) are whole seconds from 1 to 3600. `memory-max=`,
  `pids-max=` and `cpu-weight=` take td-svc's values.
- A bundle declares at most 16 accounts, 32 directories and 32 units,
  and at least one unit. A command or list has at most 64 words.
- Account, directory and config names follow the service name's rule.
  A unit name is the service name, `-`, then lowercase letters, digits
  and `-`, at most 64 bytes in all.

The validator runs in two steps. Parsing decides everything the
manifest alone can: its syntax, its names and values, the references
between its own stanzas, and every refusal below that needs no machine.
Admission then checks the manifest against the machine it is installed
on: the image's interface version, accounts and `/run` names, and the
units, accounts and ports other installed bundles hold. An update leaves
out what the service it replaces holds.

```text
[service]
name=forge
interface=1
state-version=14
image-tools=/bin/git /bin/ssh /bin/ssh-keygen
config=operator-keys primary backup known-hosts review
backup=bin/td-forge appliance backup
restore=bin/td-forge appliance restore
install-timeout=900

[account td-git]
ssh=operator-keys

[account td-publish]

[account td-review-https]

[runtime-dir td-forge]
owner=td-git
mode=0700

[runtime-dir td-publish]
owner=td-publish
group=td-git
mode=2750

[runtime-dir td-review-web]
owner=td-git
group=td-review-https
mode=2710

[state acme]
owner=td-git
mode=0711

[unit forge-db]
type=daemon
account=td-git
exec=bin/td-forge appliance database
ready=bin/td-forge appliance database-ready
ready-timeout=600
restart=always
after=netup

[unit forge-review-https]
type=daemon
account=td-review-https
condition=config/review
listen=0.0.0.0:80 0.0.0.0:443
exec=bin/td-forge appliance review-https
after=netup
restart=always
```

The example shows every kind of stanza. The manifest the forge bundle
ships is `recipes/src/recipes/forge-bundle.manifest`: its
`state-version` is `forge.tdb`'s schema version, and it declares no
`backup` or `restore` until td-forge has those commands, so a forge
update that changes the state version needs `--forward-only`.

### What a bundle may ask for

- **Units** (`[unit NAME]`): `type`, `exec`, `ready`, `ready-timeout`,
  `restart`, `timeout`, `after`, `requires`, `stop-timeout`,
  `memory-max`, `pids-max` and `cpu-weight`, with td-svc's own meanings.
  `exec` and `ready` name a program `bin/NAME` relative to the bundle
  root, followed by literal arguments; `backup` and `restore` do too.
  Every unit name starts with the service name and `-`. `type`,
  `account` and `exec` are required. As in td-svc, `ready`,
  `ready-timeout`, `restart` and `listen` apply only to a daemon and
  `timeout` only to a oneshot, and `ready-timeout` needs `ready`.
- **The account a unit runs as** (`account=`), which must be one of the
  bundle's own. The renderer wraps the command in td-login's existing
  credential switch: `exec-service-as` for a service-only account, and
  `exec-as` for one with an SSH entry. The readiness probe runs the same
  way.
- **Accounts** (`[account NAME]`): a name only. td-admin allocates the
  UID ("Accounts"). An optional `ssh=CONFIG` turns the account into an
  SSH entry point. Its login shell is then the bundle's first `bin/`
  program named in the manifest, reached through `current`, and its
  authorized keys are the named config file plus the account's own
  `~/.ssh/authorized_keys`. It has no TTY and one session, the policy
  the forge's `td-git` has today.
- **Directories**: `[runtime-dir NAME]` is created under `/run` with the
  declared owner, group and mode by `services-prepare`, at boot and after
  an install ("Boot").
  `[state NAME]` is created once under `/var/opt/<service>/state/` and
  never removed by an update. Each takes a required `owner=` and
  `mode=` and an optional `group=`, naming the bundle's own accounts.
  The mode is four octal digits and may set setgid, but not setuid,
  sticky, or group or other write. Account homes are
  `/var/home/<account>`, created at 0700 when the account is first
  published.
- **Configuration** (`config=`): names of operator-supplied files under
  `/var/opt/<service>/config/`, which are root-owned, 0644, and written
  only by `service-config`. `condition=config/NAME` maps to td-svc's
  `condition-path=`, so a unit waits for its enrollment exactly as the
  forge's review pair does today.
- **Listening ports** (`listen=`): one or two TCP addresses, privileged
  or not ("Listening ports"), each spelled as Rust displays it
  (`0.0.0.0:443`, `[::]:25`). A bundle listens on each port number once:
  `[::]` already accepts IPv4 on a dual-stack host, and binding `0.0.0.0`
  and `[::]` to one port would fail.
- **Dependencies**: `after=` and `requires=` may name the bundle's own
  units and the base units `hostname`, `td-firstboot`, `rootcheck`,
  `netup` and `network`. `after=` alone is ordering: an update stops the
  units it keeps, and td-svc counts a stopped unit as settled, so a new
  unit with only `after=` starts beside them. One that must not run before
  another is ready, because it migrates the state for instance, names it
  in `requires=` too. A database such as td-db is the bundle's own
  unit, as `forge-db` is.
- **Image tools** (`image-tools=`): the image executables the bundle
  runs, each `/bin/NAME`. The installer requires each to exist and be
  executable. td-login is implied and not listed.
- **State version, backup and restore** ("State versions and
  migrations"). `backup` and `restore` are declared together or not at
  all, and `install-timeout` defaults to 300 seconds.
- **An interface version** (`interface=`): the manifest format and the
  set of td-svc keys, td-login verbs and base units the bundle relies
  on. The image advertises the highest version it supports in
  `/etc/td-service-interface`.

### What is refused

- root, and any account the image's own tables name. A bundle cannot
  run as `td-admin`, `td-admin-build`, the primary account or another
  bundle's account, nor declare a name of the workload ledger's reserved
  forms (`tda` or `tdw` and digits).
- `tty=`, `activate=`, `cgroup=session`, `pair-exec`, `console=`,
  `unless-exists=` and a raw `condition-path=`: the console,
  primary-session activation and session handoff all belong to the
  image.
- Any `exec` or `ready` outside the bundle tree, apart from the implied
  td-login wrapper. A unit also cannot choose `log=` or `stop=`: every
  bundle unit logs to `/var/log/svc/<unit>.log` and uses `stop=leaf`,
  so a stop always ends everything the unit started.
- A port the base image uses (22), a port another installed bundle has
  declared, port 0, a port the bundle declares twice, more than two
  `listen=` addresses on one unit, and anything but TCP.
- A runtime directory name the image or another installed bundle uses
  under `/run`.
- Capabilities, setuid (also impossible on `@var`), device access and
  namespaces. The manifest has no key for any of them.
- A unit name that collides with any base or installed unit, a
  dependency on any base unit outside the list above, a dependency on
  another bundle's unit, and a dependency cycle among the bundle's own
  units. Each service stands alone.
- Any ELF in the tree that is not a static PIE, and a program over
  128 MiB, which every check of the tree reads whole.
- An `interface` newer than the image supports.

No base unit can depend on a bundle unit, and `bootsuccess` never waits
for one. A failing service therefore never fails a boot's health check
or rolls the system deployment back, and a system rollback never touches
`/var/opt`.

### Accounts

Bundle accounts come from the existing root-owned account ledger,
`/var/lib/td/accounts.tsv`, under a new kind, `service`. Each row is
`service<TAB>NAME<TAB>UID`, keyed by the account name, and sorts
between the `sandbox` and `workspace` rows. New service UIDs come from
50000 through 59999. That range lies above the human UIDs and below the
application range that starts at 65536. As for every ledger kind, a UID
is never reused, and removing a service keeps its rows, so a reinstall
runs as the same accounts and finds its state. The forge's current
accounts carry over as rows outside the range: `td-review-https` 979,
`td-git` 980 and `td-publish` 981. This carried list is compiled in,
like the application carried block, and applies only when the forge
bundle's accounts are first recorded: no machine is seeded with it. It
means the forge's state needs no `chown`. A service row is no
workload's: the ledger's readers keep it apart from the workload kinds,
so no workload lookup answers for one, and passwd, not the ledger
reader, publishes it.

A ledger holding a service row is `td-accounts-v2`; one without stays
`td-accounts-v1`, byte for byte as before (td-authd/DESIGN.md,
"Workload account ledger", states the rule). Only a server records
service accounts: recording refuses a ledger that holds any workload
row, so a desktop's ledger is never rewritten in a format its retained
deployment cannot read. A server seeds no ledger and reads one only to
answer for a `tda`/`tdw` name, so a retained deployment there is not
stranded by the newer format.

`/var/lib/td/service-accounts.tsv` (root, 0644, a bounded single-link
regular file in the root-controlled `/var/lib/td`) holds one row per
account of a currently installed service, after the line
`td-service-accounts-v1`:

```text
ACCOUNT<TAB>UID<TAB>SERVICE<TAB>PROGRAM<TAB>KEYS
```

sorted by account, one UID to an account. `PROGRAM` and `KEYS` are the
SSH entry account's login program below the bundle's `bin/` and the
service config file holding its operator keys; both are `-` for an
account without an SSH entry. Everything else boot publishes is derived,
so the table cannot name a home, a shell or a keys path of its own:

- passwd `ACCOUNT:MARKER:UID:UID:SERVICE:/home/ACCOUNT:SHELL` and group
  `ACCOUNT:x:UID:` with no member;
- an account without an SSH entry has the marker `!td-service` and the
  shell `/bin/false`, so td-login admits only `exec-service-as` for it;
- an SSH entry account has the marker `td-service-key-only`, an
  unsupported hash, so td-login refuses it every interactive login and
  `exec-service-as`, and td-sshd admits it by key alone; its shell is
  `/var/opt/SERVICE/current/bin/PROGRAM`, the forced program, as the
  forge image's `td-git` has `td-git-key-only` and `/bin/td-forge`;
- its home `/var/home/ACCOUNT` is created 0700, owned by the account,
  when first published; an existing one must be a real directory the
  account owns, and keeps its contents.

td-admin records accounts through two td-firstboot operations:
`record-service-accounts MANIFEST` takes or matches every
account's ledger row and replaces the service's table rows under the
principal lock, publishing the ledger first, and reports each account
`published` or `pending`; `drop-service-accounts SERVICE` removes a
removed service's table rows. An account is `published` only when the
live passwd and group hold exactly its records and, for an SSH entry
account, this boot's SSH policy holds its block, so a changed keys file
or program is `pending` until the next boot. Recording refuses, and
changes nothing for, an account that takes `root` or a name of the
deployment's reserved forms (`tda`, `tdb`, `tdc`, `tdi`, `tdp`, `tdv`,
`tdw` and digits), that another service's row holds, that a group lists
as a member, or whose name or UID an account or group of the live
passwd and group already holds. The one exception is the service's own
account: the single passwd line and single group line naming it are
exactly the records boot publishes for an account of this service, at
the UID the table's row, or without one the ledger, gives the name. The
record names its service, so no image account and no other service's
passes. A service can therefore record its account again in the boot
that dropped its row: a removal and then a reinstall, or an update that
left an account out and then a rollback. A malformed line naming the
account counts as held. A carried UID someone else holds is refused,
never replaced.

At boot, a server's `td-firstboot prepare-primary-profile --services`
appends each table row to the read-only account projection it already
publishes before consumers start (`td-install/INSTALLER.md`, the
saved-name projection), if the ledger holds the account at that UID,
the name is of no reserved form, the deployment's complete account
admission accepts the tables with the row added, and the home can be
prepared. A desktop passes no `--services` and publishes none. Then
`render-primary-sshd` renders, for each SSH entry account whose record
the published passwd holds exactly, a `Match User` block with its keys
(`/var/opt/SERVICE/config/KEYS` and `.ssh/authorized_keys`), no TTY and
one session, and names it on the `AllowUsers` line where the form
renders one, as it renders the forge's `td-git` block. A refused row,
or an unreadable table or ledger, is reported on the console and costs
only those rows. It never refuses the boot. Both read the table, and
the projection the ledger, through `var`, `var/lib` and `var/lib/td`,
opened one component at a time without following links, each
root-owned and writable by no one else; an absent `var/lib` or
`var/lib/td`, as on a fresh server, means no rows.

**New accounts take effect at the next boot.** td-login's threat model
states that account-table publication happens before consumers start,
and that live rewriting while readers run is outside its model
(`td-login/THREAT-MODEL.md`). A `service-install` that adds accounts
therefore installs the bundle, writes the ledger and account rows, and
requests the ordinary orderly reboot, unless `--no-reboot` is given.
The service's units start on that boot. An update that adds no account,
which is the usual case, never reboots. The forge's migration adds no
account ("Moving the live forge").

### Listening ports

td-svc has one key for this, `listen=`, available to bundle units and to
the base table alike, on a daemon that stops its leaf (`stop=leaf`) and
has no `tty=` or `pair-exec=`. Such a leader starts through td-svc's
start gate, the `leaf-exec` trampoline, which td-svc spawns as root with
the grant pipe on its stdin and the unit log on its stdout and stderr.
td-svc passes the addresses on the trampoline's command line. Once the
grant arrives, the trampoline, still root and already in the unit's
leaf, binds each address with `std::net::TcpListener::bind` and execs
the unit's command with the first listener as stdin and the second, if
any, as stdout; stderr still goes to the unit log. td-login's credential
switch passes stdin and stdout through. This is exactly the contract by
which `td-forge appliance start-review-https` hands 80 and 443 to
td-https today (`td-https --inherited`), moved out of the forge's root
launcher and into the supervisor. td-svc and sibling units never hold a
copy: std's sockets are close-on-exec, and `Stdio` places a copy only on
the program's own descriptors. A refused start binds nothing, and a
failed bind fails the start without running the program, so the unit's
restart policy applies. It needs no new `unsafe` (I1) and no `pre_exec`
(I2).

The trampoline binds rather than td-svc because the trampoline's own
stdin is the grant pipe: a listener td-svc bound could only reach it as
a descriptor above 2, which std cannot place without `pre_exec` or a raw
`dup2`.

`listen=` takes at most two addresses, each spelled as Rust displays it
and on a nonzero port, and one port only once. td-svc refuses two units
of one table, base or bundle, listening on one port.

Two listeners per process covers every service in view. The forge's
gateway needs 80 and 443. td-mta's processes are each one profile: the
HTTPS frontend takes 443 and 80, the SMTP receiver takes 25.

Alternatives: lowering `net.ipv4.ip_unprivileged_port_start` to 0 on
servers is simpler still. But then any local account can take 25 or 443
first, and nothing records which service owns a port. Granting ambient
`CAP_NET_BIND_SERVICE` would need td-login to keep capabilities across
its switch, which means new syscall surfaces. Passing more than two
descriptors would mean descriptor numbers above 2, which std cannot
place without `pre_exec` or a raw `dup2`.

## Delivery and installation

### Building a bundle

A bundle is a recipe, named for its service with `-bundle` appended.
`recipes/src/service_bundle.rs` declares one from its programs (each a
`.static_link()` recipe and the binary it installs), its manifest, its
share files and the share file holding its state schema; a service's
recipe file, such as `recipes/src/recipes/forge-bundle.rs`, holds only
that declaration. `forge-bundle` has the static `td-forge`,
`td-db-server` and `td-https` outputs as inputs. Builder-native steps
copy each program's `bin/` entry and debug companion, write the
assembly marker covering them, write the manifest from a committed file
(`recipes/src/recipes/forge-bundle.manifest`, kept beside the recipe so
that it is not part of td-forge's source tree) and write `share/`
(`forge.tdb` and `forge-db.conf`). The tree is the output's `bundle/`
directory, because a store output's top-level `manifest` is reserved
for an application package's builder-written metadata.

The last step, `validateServiceBundle`, holds the tree to the bundle
rules inside the build, so a recipe output that breaks them is never
produced: the shape under "Bundle layout and identity", every ELF a
static PIE with a build-ID-matched companion, the manifest parsed by
the shared validator and naming the recipe's service, every `exec`,
`ready`, `backup` and `restore` program present in `bin/`, and
`state-version` equal to the schema version the packaged schema's
`store NAME version N;` header states. Like any recipe output, it is
zone one. The recipe's build-only check builds it.

`td-builder bundle NAME [--out DIR]` builds `NAME-bundle` from the
checkout with td-recipe-eval, as `build-run` does, and refuses a
recipe whose closure query reports a marked foreign payload. It copies
the output's `bundle/` tree, adds `provenance` (the commit from
`git rev-parse HEAD`, `tree=dirty` when `git status --porcelain` lists
anything, the output's NAR hash and the closure report), holds the
result to the same rules again with `provenance` required, and writes
its NAR to `DIR` (the current directory by default) as
`NAME-<sha256>.nar`. It works in a fresh staging directory in `DIR`,
renames the NAR into place only when complete and removes the staging
directory whatever happens. It prints the service, the digest, the
commit with its cleanliness, and the file. A dirty checkout is
allowed, and `provenance` says so.

Any machine that can build the graph can build a bundle: the
development machine, a builder server, or the target itself with an
ordinary account's checkout. The target never needs to build.

### Operations

All of these are new words in td-admin's fixed SSH vocabulary. None
accepts a path, a command, a shell or a revision. Bundle bytes arrive on
the SSH channel's stdin.

| Command | Effect |
| --- | --- |
| `service-install NAME SHA256 [--no-reboot]` | Install a service that is not installed. |
| `service-update NAME SHA256 [--forward-only] [--no-reboot]` | Replace an installed service's bundle. |
| `service-rollback NAME [--restore]` | Swap `current` and `previous` and restart. |
| `service-remove NAME` | Stop the units and delete the bundles. State, config and accounts stay. |
| `service-status [NAME]` | Services, their current and previous IDs and commits, state versions and each unit's td-svc state. |
| `service-config NAME FILE` | Replace one declared config file with stdin's bytes. |
| `service-logs NAME UNIT` | The last 64 KiB of that unit's log. |

The two verbs that take a bundle, and `service-config`, read stdin
into `/var/lib/td-admin/incoming/`, a directory owned by UID 986 with
mode 0700, up to 1 GiB for a bundle and 64 KiB for a config file. They
then submit a job to the root service and return its ID. Job lifetime,
`status`, `logs`, `cancel` and the one-job-at-a-time rule are
td-admin's existing ones (`td-update/ADMIN.md`, "Job lifetime"). A
service job and a system update never run together: a service verb asked
for while a job runs is refused. A lost reply is resolved with `status`.

`service-config` replaces the file and restarts nothing: a unit reads it
when it next starts. A service that is not installed has no manifest to
declare the file, so any valid config name is accepted for it. The two
verbs that only read, `service-status` and `service-logs`, are answered
at once and start no job. `service-status` lists installed services, not
what a removal or a `service-config` left in place, and says so when
td-svc cannot be asked for the units. A change that has not finished is
`in progress` while its job runs and `interrupted` after that.

### Install and update

The root service runs one job as follows. It refuses at once on an image
that runs no bundles, and while any installed service, the named one
included, has accounts that wait for a boot to publish them (it was
installed or updated with `--no-reboot`). Which wait is td-firstboot's
answer: the job has it record each current manifest's accounts again.
td-svc admits every service's units or none, so nothing new could start
until that reboot, and which of the waiting service's units run now is
not what its pointers say. A rollback is refused alike; `service-remove`
never is.

1. **Admit.** Open the staged file without following links, copy it
   into a root-private file without a name while hashing, and require the
   digest the request named. The UID-986 copy is never read twice.
2. **Unpack.** Unpack the NAR into
   `/var/opt/NAME/bundles/.<sha256>.partial`, make it root-owned and
   read-only, hash the tree again, and parse and validate the manifest
   and `provenance`. Check every ELF, the interface version, the image
   tools and that no runtime directory takes a name the image uses
   (`td-update/src/image-runtime.txt`, which a recipe test holds to what
   the images name), and rename the tree to its digest.
3. **Prepare.** Compare `state-version` with the installed one ("State
   versions and migrations"), allocate or match the ledger rows, refuse
   a runtime directory that exists other than as declared (unless a boot
   comes first, which empties `/run`) and a state directory another
   account owns, and run `td-svc check -f
   /etc/td-svc.conf --bundles` over the bundle table as it would be
   rendered, with the passwd the next boot would publish. Up to this
   point nothing running has changed.
4. **Stop.** On an update, ask td-svc to stop the service's units and
   wait for each to settle `stopped` (a `stop=leaf` stop proves its
   leaf empty), then run a declared backup the update needs, create the
   declared state directories, and run the restore a rollback asked for.
   When an account waits for the next boot, the units are stopped only
   for a backup or a restore.
5. **Switch.** Record `selection` as `pending <new> after <old>`, move
   `previous` to the old `current`, rename the new `current` into
   place, and render `/var/lib/td-svc/bundles.conf` from every
   installed service's `current` manifest. Have td-svc run
   `services-prepare` again (`td-svc restart services-prepare`) and
   wait for it to settle ready, so the new runtime directories exist
   and the supervisor's own unit, which every bundle unit requires, is
   ready even if an earlier table was refused. Then send td-svc
   `reload`. td-svc reloads transactionally, so a refused table changes
   nothing, and it starts the new units as soon as they are admitted.
   When an account waits for the next boot, the table is only
   published, step 6 is skipped, and after step 7 the job requests the
   reboot unless `--no-reboot` was given.
6. **Wait.** Start any admitted unit the reload left stopped, and poll
   td-svc's status until every daemon reports ready and every oneshot
   has exited 0, or until `install-timeout` passes (default 300
   seconds), and until all of them have stayed so for three seconds. A
   unit with `condition=config/NAME` may stay skipped while that file is
   absent: it waits for its enrollment. A unit skipped for any other
   reason, its file being there or none being declared, one that fails,
   such as one that requires a waiting unit, and one that falls into the
   capped hold fail the job at once.
7. **Commit.** Record `selection` as `current <new> previous <old>`,
   prune the other trees, and record the job's outcome with service,
   digest, commit, previous digest and state versions.

The job writes each record by writing a file, syncing it, renaming it
and syncing the directory, as td-admin's job records are written.

### Failure handling

What a failing job does follows from how far it got, whichever step
failed. A step counts as reached from just before it, so a lost answer
reads as the later row:

| Reached | State version unchanged | State version changed | `--restore` |
| --- | --- | --- | --- |
| Nothing that runs has changed: steps 1 to 3 | undo | undo | undo |
| Units stopped, state untouched: step 4 | undo, start the old units | the same | the same |
| Pointers or table moved, or a restore begun; no new unit has run | go back | go back | stay down |
| td-svc loaded the table, so a new unit may have run | go back | stay | stay |
| The new bundle runs, or waits for its boot: step 7 | stay, done | stay, done | stay, done |

- **Undo.** The new tree is removed and the account rows are recorded as
  the installed bundle needs them. The job fails, saying `nothing
  changed` once units had been stopped.
- **Go back.** The job stops the new units, renames `current` back,
  re-renders, prepares and reloads as in step 5, and waits for the old
  units as in step 6. It then fails with `restored <old>`, or `restore
  failed` if the old version also does not come up; the change then stays
  recorded as unfinished. A first install has
  nothing to go back to: its bundle, table section and account rows are
  removed, and the job fails with `restored none`. `services-prepare`
  failing and a reload td-svc refuses are here whatever the state
  versions, for neither starts a new unit.
- **Stay down.** The old bundle must not meet the state from before it.
  The pointers and the table are put back, `services-prepare` runs on
  them, and no unit of the service is started. The job fails with
  `restore failed`; the same command can be tried again.
- **Stay.** The migration may already have committed, and an older binary
  must refuse a newer state; after a restore, the restored units may have
  written to theirs. The new bundle stays `current`, its units stay as td-svc
  left them, and the job fails with `failed after state change`. The
  operator either installs a fixed bundle (`service-update`) or restores
  (`service-rollback --restore`, below).
- **Stay, done.** Only the record, the pruning or the reboot request
  failed, and the job says so.
- **Interrupted** (td-admin, td-svc or the machine restarted mid-job):
  as for system updates, nothing retries. At startup td-admin reads
  `selection`. If it finds `pending`, it reports the job as interrupted
  and names both digests, and it leaves the pointers as they are. On
  the next boot td-svc starts whatever `current` the rendered table
  names. The operator decides with `service-status`.

### State versions and migrations

`state-version` is a non-negative integer naming the layout of the
service's durable state. For the forge, that is the td-db schema
version of `forge.tdb`, which the recipe check ties it to. A bundle
must meet two requirements, which the forge already meets
(`td-forge/OPERATOR.md`, "Update the forge"):

- its migration runs forward only, as one transaction or resumably, and
  is complete only when its readiness probe passes. The forge's
  `forge-db` readiness probe is this migration;
- it refuses to serve a state newer than its own version and never
  writes to one.

An update that changes `state-version` needs one of the following:

- **a declared `backup`.** After stopping the old units and before the
  switch, the installer runs the *old* bundle's `backup` command as a
  oneshot, as the first declared account, with one argument: a fresh
  directory `/var/opt/NAME/backups/<old-sha256>/` that account owns, mode
  0700. Once the new bundle is current it keeps only this backup, so an
  update that fails before that leaves the earlier one to go back to. A
  bundle that runs again makes its own backup stale, and its next
  replacement removes that one, so `--restore` never puts back a state
  from before the bundle last ran. A backup serves the bundle that
  wrote it and no other. `service-rollback --restore` stops the units,
  runs the old bundle's `restore` with that directory, switches back, and
  starts the old units. `selection` says `pending` from before the
  restore until the units have started, so `service-status` names an
  unfinished one. A reboot before the retry starts the newer bundle's
  units on whatever state is there. Both commands are bounded by the old
  bundle's `install-timeout`. The account can change the backup at any
  time, so root removes one only through descriptors, following no link,
  and gives up on a tree more than 600 directories deep or of more than
  16 million entries.

  A limit: the restore runs as the old bundle's first account. An update
  that drops that account or changes its SSH entry goes ahead, and does
  not say that once the machine has rebooted, `--restore` is refused and
  changes nothing, so that td-admin can no longer put the backup back;
- **`--forward-only`**, by which the operator accepts that no automatic
  route back exists. The service's own documentation states the
  recovery, as `td-forge/OPERATOR.md` does today for a whole-disk
  backup. A declared `backup` is not run.

An update to a lower `state-version` is refused. An install over the
state a removal kept compares no version: td-admin does not know which
one wrote it, and the bundle itself must refuse a newer one.

`service-rollback` without `--restore` refuses whenever the versions of
`current` and `previous` differ.

### Rollback and removal

`service-rollback` swaps `current` and `previous` using the switch,
start, wait and commit steps above. A second rollback returns to where
it started. `service-remove` stops the units, drops them from the
rendered table, reloads, and deletes `bundles/`, `current`, `previous`
and the service's rows in `service-accounts.tsv`. It keeps `config/`,
`state/`, `backups/`, the account homes and the ledger rows. Deleting
state is a deliberate act outside this vocabulary: there is no
`--purge`.

### Boot

A generic server's td-svc runs `run -f /etc/td-svc.conf --bundles
/var/lib/td-svc/bundles.conf`; the forge image, whose forge is still
base units, and the desktop pass no `--bundles`. td-svc loads its base
table first and whole, then the bundle table if that file exists. It
requires the file to be root-owned and regular, single-link, writable by
no one else, with root-owned ancestors no one else can write and no
links, the checks `condition-path=` makes, and reads at most 1 MiB of
it. td-svc admits the bundle table whole or not at all, and only beside
a base table that parsed and resolved without a complaint. If the table
cannot be read, names an interface the image does not implement, or
breaks a bundle rule, td-svc reports one line carrying
`TD-SVC-BUNDLES-REFUSED` and runs the base table alone. A bad bundle
table never costs the base boot (I5 and the server's health contract
keep their meaning).

The installer renders the table from each installed service's `current`
manifest (`Manifest::render` in `engine/src/service_bundle.rs`). Each
service is one section, a header and then its units as td-svc stanzas,
and a second section for one service refuses the table.

```text
[bundle forge]
interface=1
digest=SHA256
runtime-dir=td-publish td-publish td-git 2750

[forge-db]
type=daemon
exec=/bin/td-login exec-as td-git -- /var/opt/forge/bundles/SHA256/bin/td-forge appliance database
after=services-prepare,netup,td-firstboot
requires=services-prepare,td-firstboot
stop=leaf
log=/var/log/svc/forge-db.log
```

`runtime-dir=NAME OWNER GROUP MODE` repeats once per runtime directory,
with `-` for the owner's own group. A unit's programs are reached by
their digest's tree rather than through `current`, so a pointer moved
mid-job never changes what a running table names.

The bundle rules hold every unit of section `S` with digest `D` to the
shape the renderer writes, and the table to the rules a manifest's own
validation checks against an image it cannot see:

- its name is `S-` and more, and no base or other unit holds it, its
  log or one of its ports;
- `exec=` and `ready=` are exactly `/bin/td-login VERB ACCOUNT --
  /var/opt/S/bundles/D/bin/NAME ARGS`, both with one verb and account;
- `ACCOUNT` has exactly one line in `/etc/passwd`, itself held to the
  trust the table is, and that line is the record boot publishes for an
  account of `S` ("Accounts"): `ACCOUNT:MARKER:UID:UID:S:/home/ACCOUNT:
  SHELL`, with a nonzero UID no other line holds, and either the
  service-only marker and `/bin/false` with `exec-service-as`, or the
  SSH entry marker and `/var/opt/S/current/bin/NAME` with `exec-as`.
  td-login's `exec-as` reaches any account for a root caller, so this
  check, not the verb, is what keeps a unit in its service's accounts;
- it orders itself after, and requires, `services-prepare`, and depends
  on nothing but its own section's units, `services-prepare` and the
  base units a manifest may name, and no base unit depends on it;
- it stops its leaf, logs to `/var/log/svc/UNIT.log`, takes no `tty=`,
  `console=`, `activate=`, `pair-exec=` or `cgroup=session`, and its
  only condition is `condition-path=/var/opt/S/config/NAME`;
- it listens on no port the base image uses (22) and no port another
  unit holds;
- a runtime directory's owner and group are accounts of `S` as above,
  its mode four octal digits without setuid, sticky, or group or other
  write, and no two sections name one directory;
- the combined table resolves with no complaint.

`td-svc check -f FILE --bundles TABLE [--passwd PASSWD]` makes the same
admission over files a build or the installer names, exiting non-zero
with the refusal. `reload` re-reads both tables and admits the bundle
table again: a refused bundle table refuses the reload, so the running
table, bundles included, stays as it was.

`services-prepare` is a base oneshot of the generic server, `td-svc
services-prepare` ordered after `healthwatch`. It makes the same
admission and, for each runtime directory, creates `/run/NAME` at 0700,
then sets its owner, group and mode through a descriptor opened without
following links. It never adopts or changes what something else made: an
existing entry is accepted only if it already is exactly that directory,
so running it again is harmless, and anything else is refused. A refused
table creates nothing. Every bundle unit requires it, so no bundle unit
starts before healthwatch has acted on the base boot's health decision,
a failed boot reboots without preparing any, and a unit never starts
beside a directory that could not be made as declared. It runs once per
boot; the installer has td-svc run it again before the reload that
admits a newly installed service's units.

## Provenance and TRUST.md

Bundles are a new way for td-built code to reach a machine. They use
the same builder, the same pins and the same trust roots, but a
different delivery path. **No new trust root is needed.** The Debian
build root, its imported glibc and libgcc, and the upstream Rust
toolchain compile and link every bundle exactly as they do every image.
No foreign payload, upstream data class or unbuilt code enters. What is
new is a delivery path, and a statement of what td records and what it
does not establish: `TRUST.md`, "Service bundles", is that statement.

Other normative text about bundles:

- **AGENTS.md, principle 7's remote administrator exception** gives the
  admin key a second authority beside updating the system: running code
  the operator's builder produced, as unprivileged service accounts with
  the ports the manifest declares. `td-update/ADMIN.md`, "Service
  bundles", describes it.
- **AGENTS.md, principle 6** names installed bundles as the tier that
  keeps versions side by side.
- **Principle 5 is unchanged.** Bundles travel over the admin SSH
  channel only. The release site serves no bundles: serving them would
  be a third thing it hosts, which the principle does not allow.
- **`td-svc/DESIGN.md`**: the bundle table, the `listen=` key, the
  bundle rules and `services-prepare` (§3 and §10, "Profiles").
- **`td-login/threat-model/account-database.md`**: service rows in the
  ledger and the projection. **`td-authd/DESIGN.md`**, "Workload
  account ledger": the `service` kind and its range.
- **`td-profiler/DESIGN.md`**: bundle ELFs carry companions, but the
  image's object index does not include them, so bundle frames show as
  unresolved until an increment teaches the profiler to read a bundle's
  `lib/debug/`. That is a stated coverage boundary, not a gap in the
  producer contract.

Alternatives: *signed bundles.* A separate bundle-publisher key, held
like the release root, would sign bundles, so that a stolen admin key
alone could not install new code. This is stronger, but it adds a key
to manage, and the owner already treats the admin key as
root-equivalent. It could be added later without changing the layout.
*Building on the target from trusted main* (`service-install forge
--from-main`, built as UID 985 like `update-from-source`) keeps
ADMIN.md's "no caller-supplied code" claim exactly. But it needs a
target that can build, which a small forge VM is not, and it is the
slowness the owner wants to avoid.

## The generic server image

### What stays and what moves

The `server-x86-64` image keeps what every server needs and nothing
service-specific:

- boot, td-init, td-svc, td-firstboot, td-login, td-sshd and td-netd,
  and the health chain (`hostname`, `netup`, `sshd`, `bootsuccess`,
  `healthwatch`);
- td-admin, td-update and the bundle installer, the admin and builder
  accounts, and the source-build launchers;
- the profiler and its evidence;
- the uutils userland, git, the OpenSSH client and `ssh-keygen`,
  ripgrep and fd. These are the image tools a bundle may name, and the
  image keeps them for as long as any supported bundle interface lists
  them.

Each service moves into its bundle: `td-forge`, `td-db-server`,
`td-https`, `forge.tdb`, `forge-db.conf`, the eight forge units, the
three forge accounts (as ledger rows), the forge's `/run` directories,
its SSH `Match` block (rendered from `service-accounts.tsv`), and its
provisioned files (as `config/`).

`td-db-server` and `td-https` belong in each bundle, not in the image.
Both are small static programs. A service that ships the database and
gateway it was tested with cannot be broken by an image update that
changes the store format or a gateway flag. Two services that both want
td-db run two instances anyway, as `forge-db` is one today.

`forge-server-x86-64` and `./build-server-image --forge` are deleted.
The release protocol keeps the profile name while the release repository
holds an index for it: a td-net without the name can neither collect nor
pull that repository (`net/RELEASES.md`).
`builder-server-x86-64`, which grants KVM and starts no worker, is
unaffected.

A fresh forge is then a generic disk (`./build-server-image --admin-key
admin.pub`), plus `service-config forge operator-keys < operator.pub`
and the other inputs, plus `service-install forge SHA256 < bundle`,
plus the one reboot that publishes its new accounts. The forge's own
initialization (`init`, `import`, `protect-main`) is unchanged.

Alternatives: *a shared HTTPS gateway in the image*, routing by SNI to
each service's SCGI socket, as td-https can already route two origins.
It would let the forge and td-mta share 443 on one machine. This
proposal keeps one service per port and one service per machine for
now; the shared gateway is a later, separate decision. *Keeping
td-db-server in the image* as a shared runtime would save a few
megabytes, at the cost of exactly the image/bundle coupling static
bundles avoid.

### Moving the live forge

The forge's state is its account homes (`/var/home/td-git`,
`/var/home/td-publish`, `/var/home/td-review-https`), the operator state
in `/var/lib/td/forge-acme`, and the provisioned files
`/var/lib/td/forge-{key,primary,backup,hosts,review,listen}`, all on
`@var`. All of it must survive, along with the host key and UIDs. The
move takes one last forge-profile update onto the generic layout, then
the switch to the generic image:

1. **Forge on the generic layout** (a forge-profile landing). The forge
   profile adopts every path and mechanism a bundle will use, while
   still running its built-in forge. Its init writes the carried ledger
   rows (979 to 981) and their `service-accounts.tsv` rows if they are
   absent. It copies the provisioned files into
   `/var/opt/forge/config/` and `forge-acme` into
   `/var/opt/forge/state/acme`, keeping the originals so that rolling
   back to the previous deployment still works. Its units use td-svc's
   `listen=` in place of the root launcher, and read the new paths. Its
   image tables drop the three accounts, which the projection now
   supplies. The forge profile loads no bundle table, so this image
   ignores an installed bundle if a later rollback returns to it. The
   operator runs `update-from-source`, reboots, and checks `queue`,
   `mirrors` and `https-status`.
2. **Retire the originals** (a second forge-profile landing, once step
   1 has run for a while as `current`). Its init removes the legacy
   copies, together with the `RETIRED_FORGE_STATE` paths. The previous
   deployment is now step 1's, which reads only the new paths.
3. **Qualify the bundle.** The integration tier installs `forge-bundle`
   on a disposable generic server. It exercises install, a forward
   state migration through the readiness probe, a failed start rolled
   back by the job itself, `service-rollback` and the review pair on 80
   and 443.
4. **Cut over** (the landing that deletes the forge profile). The
   updater installed on the forge image asks the new source for its own
   variant's profile and accepts only a receipt that names it
   (`td-update/ADMIN.md`, "Source and build boundary"). So the recipe
   stem `forge-server-x86-64` stays, as an alias that builds the generic
   server deployment, whose `os-release` says `server-x86-64`. After the
   first update, the machine's own updater asks for `server-x86-64`.
   The alias stays until no forge disk boots the old variant. On the
   live forge the
   operator runs `update-from-source`, then reboots into the generic
   image. The forge is down from then until the next step, which takes
   a minute or two. The operator then runs `service-install forge
   SHA256 < forge-SHA256.nar`, with a bundle built from the same commit.
   The accounts already exist, so no further reboot is needed. Checks
   as in step 1.

If step 4 goes wrong, `ssh td-admin@HOST rollback` boots step 2's
forge-profile deployment. That deployment runs its built-in forge over
the same state and ignores the bundle. The schema version is unchanged
because both come from the same commit.

Alternative: installing the bundle before the reboot, dormant behind
an "image shadows bundle" rule, would remove the downtime in step 4,
at the cost of a mechanism used exactly once. This proposal accepts the
downtime instead.

## td-mta

### What it needs

- **A database.** Today td-mta stores everything in PostgreSQL 17, its
  only backend (`td-mta/STORAGE.md`, `td-mta/POSTGRES.md`). On the
  production mail host, a Debian machine, that server runs from a td
  store of its own ("td store on a foreign deployment host"). The move
  to td-db is under way. `td-mta-schema` maps schema 46 onto td-db,
  `td-mta-pg2db` converts a fenced store and compares it, and a
  two-hour deployment soak gates a release that serves from td-db
  (`td-mta/PRODUCTION.md`, "td-db deployment soak"). td-mta itself has
  no td-db backend yet.
- **Ports.** Inbound SMTP on 25 (receiver profile), JMAP over HTTPS on
  443, and ACME HTTP-01 on 80 (frontend and ACME profiles). Outbound
  SMTP to relays needs egress only. Each profile is its own process
  with at most two listeners, which fits `listen=`.
- **TLS.** This is in-process: rustls over td's primitives through
  td-crypto, with td-mta's native ACME and certificates kept in its
  database (`td-mta/ACME.md`). Nothing comes from the image.
- **Accounts.** One per profile, matching production's separate UIDs
  for the frontend, receiver, each relay and ACME.
- **Storage.** The database store in `state/`, and backups on a data
  volume (`td-disks`) or pulled off the host.
- **Schedules.** Backups, health reports and integrity checks run
  today as systemd timers.

### How it fits

The recommendation is that td-mta runs on td as an `mta` bundle once
its td-db backend lands. The bundle would hold a static `td-mta`, a
static `td-db-server` running as the bundle's own `mta-db` unit with
the packaged `mail.tdb` schema, and one unit per profile, each with its
listeners. That is the forge's shape exactly, and it needs nothing the
forge does not.

### What blocks it today

1. **PostgreSQL.** No td image or bundle can run it without the
   closure-binding extension ("Runtime libraries"). On top of that,
   PostgreSQL's operations (the writer fence, base backups, `pg_dump`
   schedules) are written for systemd on Debian. This is the reason
   td-mta does not run on td.
2. **No recipe.** td-mta is built by `td-mta/deploy` with host Cargo,
   not from the recipe graph. A static `td-mta` recipe, using the Rustls
   closure `builder/src/crypto_policy.rs` already admits, is needed
   before a bundle can contain it.
3. **Inherited listeners.** td-mta binds its own sockets, relying on
   systemd's capability grant. `td-mta/DESIGN.md` already allows
   reviewed inherited-listener support; td-mta needs to accept its
   listeners on stdin and stdout as td-https does.
4. **Schedules.** td-svc has no timer. A bundle can run each schedule
   as a daemon that sleeps between runs, as the forge's watchers do. A
   td-svc timer type is the alternative and would be its own design.

Decided: **td-db**; td-mta waits for its backend (see "Decisions").
Waiting for td-db needs no new td mechanism and retires PostgreSQL from
the mail path. A PostgreSQL bundle could run td-mta on td sooner. It
would need the closure-binding extension with its mount surface,
PostgreSQL's process model (`initdb` and `postgres` executing each
other by path) inside that namespace, and the operational tooling moved
off systemd. All of that is work on a backend td-mta is leaving.

## Where the docs and code live

- **This document**, `SERVICES.md` at the repository root. It sits
  beside `APPLICATIONS.md` and `WORKLOADS.md` because, like them, it
  spans several crates (td-svc, td-update, td-firstboot, td-login and
  the builder) and amends `TRUST.md`. It is normative for the parts that
  are built.
- **The manifest and bundle model**: shared source in
  `engine/src/service_bundle.rs`, as `engine/src/workload_accounts.rs`
  is shared today. That covers the parser and the validator, the
  static-PIE check, the schema-version reader and the provenance format,
  and the renderer to td-svc stanzas. It uses only
  `core` and no other module, so target programs include it by path,
  and it fills caller storage without allocating. td-builder uses it at
  build time and td-update at install time, without a new crate
  dependency in the zero-dependency workspace.
- **NAR and tree rules**: the NAR serializer and reader in
  `engine/src/nar.rs`, and the tree rules every stage shares in
  `engine/src/bundle_tree.rs`, both shared source, so td-update unpacks
  and checks a bundle without td-builder.
- **td-builder**: the tree rules with the whole debug-companion check in
  `builder/src/bundle_tree.rs`, run by the `validateServiceBundle` step
  in `builder/src/build.rs`, and the host-only `bundle` verb in
  `builder/src/bundle_export.rs`.
- **recipes**: the declaration in `recipes/src/service_bundle.rs`, then
  `forge-bundle.rs` and later `mta-bundle.rs`. Each committed manifest
  lives beside its recipe (`recipes/src/recipes/forge-bundle.manifest`),
  not in the service's source tree, which is a pinned input of its
  program recipes and of every image holding them.
- **td-svc**: the bundle table, its bundle rules and `services-prepare`
  in `td-svc/src/bundles.rs`, and the `listen=` key in `table.rs` and
  the `leaf-exec` trampoline in `pair.rs`.
- **td-update** (td-admin): the `service-*` verbs and their jobs in
  `td-update/src/services.rs`, and the trees, pointers, `selection`
  record and rendered table in `td-update/src/service_store.rs`.
- **td-firstboot**: the `service` ledger kind, the account projection
  and the SSH render. **td-login** reads the projected tables as it
  does today.
- **recipes/src/recipes/system-x86-64.rs**: `services-prepare`,
  `/etc/td-service-interface`, `/var/opt`, and finally the removal of
  `FORGE`, `FORGE_UNITS` and the forge init steps.

## Increments

Each increment is one green, independently landable commit (or a short
series), in this order:

1. **This proposal**, docs only.
2. **Manifest model.** `engine/src/service_bundle.rs`: the parser and
   validator, with host tests over the forge's manifest, an mta-shaped
   one and refusal cases. Nothing uses it yet.
3. **Bundle recipe and export.** `forge-bundle`, its build-time
   validation with the static-PIE check, and the `td-builder bundle`
   verb. A bundle can be built and inspected; nothing installs it.
4. **Service accounts.** The ledger's `service` kind with the carried
   forge rows, `service-accounts.tsv`, td-firstboot's recording
   operations, projection and SSH render, and the td-login and td-authd
   amendments. Host tests record the forge's manifest as the installer
   will, publish the result into a fixture root, and check its
   projection, its refusals and the SSH entry account's render. The
   boot oracle that an SSH entry account is admitted with its forced
   shell moves to increment 6: the shell is a bundle program, which only
   an installed bundle provides.
5. **td-svc.** The bundle table, the bundle rules, `listen=`,
   `services-prepare` and the manifest's renderer to td-svc stanzas,
   which needs `listen=`. Recipe tests render a fixture bundle table; the
   server boot oracle checks that an invalid table leaves the base boot
   healthy.
6. **td-admin service verbs.** The shared NAR reader, then install,
   update, rollback, remove, status, config and logs, with staging,
   verification, `selection`, the job rolling back by itself, and
   state-version handling. This
   increment adds the `TRUST.md` section, the AGENTS.md principle 6 and
   7 amendments with the routing line, and the `ADMIN.md` changes. An
   integration-tier KVM oracle installs a fixture bundle on a disposable
   server and drives a successful update, a failed start rolled back by
   the job, a refused digest, `service-rollback` and removal, and checks
   that the fixture's SSH entry account is admitted after the install's
   reboot with its forced shell. The installer records accounts with the
   operations increment 4 built, and only on a server.
7. **Forge on the generic layout** (the first forge step above). Live
   forge: `update-from-source` and reboot.
8. **Forge bundle qualification** in the integration tier (the third
   forge step).
9. **Retire the forge's legacy copies** (the second forge step).
10. **Cut over.** Delete the forge profile and `--forge`, turn the
    `forge-server-x86-64` stem into the generic-server alias, and
    rewrite `td-forge/OPERATOR.md`'s disk and
    update sections for bundles. Live forge: `update-from-source`,
    reboot, `service-install`.
11. **td-mta**, after its td-db backend: the static recipe, inherited
    listeners, the `mta` bundle and its qualification.

Later and optional: disk images that carry bundles
(`./build-server-image --bundle FILE`, which also avoids the first
install's reboot), live account publication, the profiler reading
bundle companions, a shared SNI gateway, and signed bundles.

## Decisions

The owner settled these on review:

- **The admin key's authority.** Accepted as proposed: the admin key
  may install, update, roll back and remove bundles that the operator's
  own builder produced from the pinned graph, run only as the bundle's
  unprivileged service accounts. No bundle signing.
- **td-mta's database.** td-mta waits for its td-db backend; no
  PostgreSQL bundle. The manifest, state-version and backup contracts
  are designed so that an `mta` bundle with td-db state fits them
  without change.
- **First install of a service with new accounts.** One reboot
  publishes the new accounts; no live account publication.
- **Ports.** One service per port, and so one web-facing service per
  machine, until a shared SNI gateway exists.
- **State-changing updates.** Refused unless the bundle declares a
  `backup` or the operator passes `--forward-only`.
- **The forge's forwarded-port mode.** Dropped on td: the forge bundle
  offers direct 80 and 443 only.
- **Names and location.** Services `forge` and `mta` under `/var/opt`,
  and the service UID range 50000 to 59999.
- **Waiting for a boot.** While any installed service waits for one,
  installs, updates and rollbacks are refused; a removal never is.
- **Recording again.** A service may record its own published account
  again before a reboot ("Accounts").
- **Backups.** Only the latest is kept, for the bundle that wrote it, and
  it is removed once that bundle has run again and is replaced.

Open:

- **The forge cutover's downtime**, a minute or two between reboot and
  `service-install` (recommended), or an "image shadows bundle" rule to
  install first.
- **An update that strands its backup** by dropping or changing the
  account the restore runs as: whether it needs `--forward-only`.
