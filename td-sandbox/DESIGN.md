# td-sandbox

## Contract

`td-sandbox` manages named development sandboxes for the primary human.
Each sandbox runs as a workload account of its own, `tdwUID` in the
ledger's sandbox and workspace range (98304–163839), with a private home
at `/var/lib/td/workloads/UID` (WORKLOADS.md; td-authd/DESIGN.md,
"Workload account ledger"). td-sandbox itself creates no account, gains no
privilege and starts no jail: every change to a sandbox's account, grants
or network, and every shell or command in one, is a request to root's
workspace launch intake at `/run/td-authd/1000/workspace`
(td-authd/DESIGN.md, "Workspace launch intake"), which admits the primary
human's peers alone. td-jail's workspace kind owns namespace, mount,
identity, capability, seccomp and descendant confinement;
`applications/jail.md` is normative for that boundary. The frontend
forbids unsafe code and depends on td-alloc, td-alloc-std, td-fs and
td-pty. Its executable is the workspace's immutable entry; the target
recipe stages engine's Flathub declarations (`flathub_app.rs`) and the
ledger's names (`workload_accounts.rs`) too.

Sandboxes run only on td, where the intake runs: on any other host every
public command that needs the intake reports its absence. `help`, `runtimes`,
`runtime`, `sessions` and `stop` work locally. The `home` command checks the
current grants when the profile has explicit mount destinations. `./install-apps` no longer
installs td-sandbox and has no way to retire a program: a
`~/.local/bin/td-sandbox` an earlier `./install-apps` left on a development
host is stale, no longer updated, and should be removed by hand.

```
td-sandbox create tools
td-sandbox share tools ~/src/project --write
td-sandbox network tools host
td-sandbox device tools kvm on
td-sandbox runtime tools freedesktop-platform-25-08
td-sandbox shell tools
td-sandbox run tools -- command argument
td-sandbox sessions tools
td-sandbox stop tools [ID]
td-sandbox adopt tools
td-sandbox delete tools
```

## Who keeps what

Root keeps each sandbox's account, directory grants and network: the ledger row
`sandbox NAME UID` (`/var/lib/td/accounts.tsv`), the grant table's rows
for it (`/var/lib/td/grants.tsv`), `directory ro|rw PATH` relative to the
human's home and `network host`, no network row being off, and the
account's home. td-sandbox keeps none of them: `inspect`, `list` and
`adopt` ask root.

The human keeps one record per sandbox under
`~/.local/share/td-sandbox/.profiles/NAME`, private: `record`, `lock` and a
`session-ID` file per active CLI shell or command. The record is exact: the line
`td-sandbox-profile-v1`, an optional `runtime=RUNTIME`, an optional
`home=personal-path`, then an optional
`old-home=PATH` naming the home of the profile it was imported from. A
name is the ledger's: 1–64 lowercase ASCII letters, digits, `.`, `_` or
`-`, beginning with a letter. CLI sessions share the record's kernel file
lock. Changing the runtime or home location, or removing the record, takes it exclusively.
Every holder of the record's, `mounts.lock`'s or `kvm.lock`'s lock lets it
go with td-fs's `HeldLock`, an unlock before the close: td-agent opens
sessions through this library while its other threads spawn children,
and a child forked meanwhile shares the lock's open file description
until it execs, so a close alone would leave the lock held for that
moment and a change or removal would be refused as active.

The optional private `mounts` file stores only explicit destinations, one
home-relative source and destination per tab-separated line. A separate
`mounts.lock` serializes edits and layout reads during grant changes.
Home and share edits use the caller's reservation policy to resolve mount
destinations and check for overlap, including an unmapped share's original
path. Before recording its source in `mounts.pending`, a layout-changing
edit prepares the encoded layout, publication paths, grant request and
bounded reply storage. The mutation reuses the grant query's buffer
when the edit queried current grants. A successful grant response commits
the destination file. After a failed
or interrupted edit, the next launch reports the source to share or unshare
again. Readers hold the layout lock until the jailed relay reports that
its command has started and the mounts are in place.
A profile without destination rows uses default mounts. Running sessions keep
their existing views. Removing a record discards its destination overrides.
The optional private `kvm` file holds one line, `on` or `off`. Without
that file KVM is off. Reads and atomic replacements use `kvm.lock`.
Device and runtime edits use the command’s reservation policy to open
and update the profile. A refused reservation preserves the saved value.

The launcher's `launcher-ids` helper uses the command's allocation
policy for the profile directory, sorted names and record reads.
It transfers each name to the ledger lookup and stages readable sandbox
UID offsets in a fixed buffer. If a reservation is refused it returns
an error before writing any offsets. Reading and parsing the published
ledger remain the shared workload-account reader's responsibility.

A sandbox is **held** when its account's home or temporary directories hold files or
the grant table holds a row of its name; root answers `status NAME` with `absent`
(no ledger row), `free UID` or `held UID`. Root never creates over a held
sandbox, so a lost record never costs a sandbox its files or grants.

- `create NAME` writes the record, then asks root to `create`. Root
  refuses `exists` for a held sandbox, and otherwise allocates the
  account through td-firstboot's `allocate-workload`, the one path to a
  sandbox's ledger row, or returns the one the ledger holds: a free
  sandbox, a deleted one among them, is created again with nothing lost.
  A refusal removes the record; over a held sandbox td-sandbox says to
  `adopt` or `delete` it. A record already here is refused, naming
  `inspect` and `delete`. It prints `Created NAME as tdwUID; network off`.
- `adopt NAME` writes a record for a held sandbox that has none: one whose
  record was lost, removed or restored from before it was made. It is
  refused for a free or absent one, which `create` makes.
- `share NAME PATH --read|--write [--at DEST]` resolves PATH and asks root to grant it
  `ro` or `rw` by its path relative to the canonical home; a directory
  that is not below the home cannot be shared. Root's writer refuses what
  it refuses for any grant (WORKLOADS.md, "Grants"), by its reason.
  By default a grant of `~/src/project` appears at `~/src/project` in
  the sandbox's private home. Its original absolute path also works for
  scripts and existing sandboxes. An explicit `--at work/project` places
  the view under the sandbox home; `--at /work/project` places it at
  that absolute path in the jail. An explicit destination replaces both
  default locations. Repeating the share changes the destination and
  access for new sessions. An existing directory's private contents are
  covered while mounted. Symlinks and files in its path refuse the launch.
  `unshare NAME PATH` revokes, taking a path that is gone, or the
  `~/PATH` form `inspect` shows.
- `home NAME PATH` places the sandbox account's private home at the human's
  canonical home path inside new sessions. PATH accepts the human's home
  or its canonical spelling. The initial directory, `$HOME`, passwd entry
  and home-relative tools use that location. Only explicit directory
  grants expose host files there. Other files, including dotfiles, use
  the same private storage across launches and location changes.
  `home NAME private` restores the default account path.
- `network NAME off|host` sets the network row. The command opens the
  profile and prepares the request and reply under its allocation policy.
  The writer acknowledges a changed or unchanged row.
- `device NAME kvm on|off` selects the KVM device for new sessions.
  The primary's launch request asks root to provision it. Root refuses the
  launch if the desktop KVM device is unavailable. All processes in a
  session launched with KVM can open its `/dev/kvm` read/write. Turning
  it off takes effect at the next launch. Running sessions keep their
  existing device until they end.
- `runtime NAME RUNTIME|native|native-glibc` changes the record alone.
- `delete NAME` reserves the bounded reply before taking the record for
  removal. It holds the lock through root's empty `ok` acknowledgement,
  then removes the record. A refusal or malformed reply keeps it. Root
  refuses while a shell or command of the sandbox runs or its grants are
  being read or changed; the client's lock refuses while its own session
  does. A record that cannot be read, a crash's half-written one, is
  deleted all the same, and a held sandbox without a record is deleted at
  root.
- `list` prints each record's name, account and network; `inspect` the
  account, its home, network, runtime, each grant as `Read: ~/PATH` or
  `Write: ~/PATH`, the enabled KVM setting, and an imported sandbox's old
  home. Both commands borrow validated grant rows from the intake reply.
  The request fits in a stack buffer sized for the longest account name.
  Listing reuses reply storage across profiles, stops on allocation failure,
  and displays other query errors beside the profile. Inspection checks the KVM setting
  before writing the report. Neither command needs an owned list of paths.

Grants change what the next launch publishes; a running session keeps its
views until it ends. Root's grant verbs, `status`, launches, creation and
deletion of one sandbox are ordered in memory: a creation or deletion runs
alone on it. Request `2c` through the compositor runs in another root
process and is not ordered with them, so a grant it makes while a
deletion runs can leave a row on the deleted name; the sandbox is then
held, and creating it again is refused `exists` rather than inheriting
the row, until it is deleted again.
## Deletion

Root deletes a sandbox in one order: it clears every grant row the name
holds, directories, sockets and network, through the grant table's one
writer (`td-firstboot grant-table 1000 clear sandbox NAME`); then, when
the ledger holds the name, it prepares the account and has the account
empty its own home and temporary directories (`td-login exec-service-as
tdwUID -- td-authd workspace-empty UID`), so root walks no tree a workload wrote. The
emptying opens each directory without following a link, restores its
owner's mode where the sandbox narrowed it, removes links without
following them, refuses past 128 levels, and walks again, at most four
times, until the home lists empty. Root then marks the emptied home
deleted with a file of its own, `.td-deleted`, made new and never through
a link; a marked sandbox takes no launch and no grant change, refused
`deleted`, until it is created again, which takes the mark. The ledger
row stays until a new sandbox needs its place (td-authd/DESIGN.md,
"Workload account ledger"), and until then a sandbox created again under the
name gets the same account, empty. Views a deleted sandbox's earlier
launch published are released at its account's next launch or at
shutdown.
## Import

Before sandbox accounts each profile lived at
`~/.local/share/td-sandbox/NAME`, its `home` mounted as the sandbox's
home, run as the human, with a `policy` of network, runtime and absolute
directory grants. `init-default` imports those profiles once: for each
whose name the ledger can hold, it writes the record, with the runtime
and `old-home`, then asks root to create the sandbox, to grant each share
below the human's home at the same access, and to give host network
where the policy did. The old home is left as it was, never moved or
mounted: a sandbox starts with an empty home of its account's, and
`inspect` names where the old one lies. A sandbox sees its shares at
both their default paths. The import report describes the new mounts.

Profile creation and adoption use the caller's reservation policy for
record paths, serialized settings and the bounded intake reply. Creation
prepares these buffers before publishing the record or contacting root.
The import uses one policy across the directory scan, report, policy and
record reads, and root requests. A reservation refusal while reading
settings leaves the import eligible for retry and preserves an existing
default profile. If another creator claims a name between status and
creation, the import removes its provisional record before reserving
space to adopt the account. Concurrent imports lock the old profiles’
directory and recheck the marker before deciding ownership or writing
the report.

An old profile whose name a sandbox already has is never imported into:
one root holds is adopted as it is, its record naming no old home, and
one with a record here that names another old home, or none, is left. A
profile whose name begins with a digit or a hyphen, whose policy cannot
be read, or whose account root refuses finally, is dropped; so is a share
outside the human's home, or one root refuses finally. Root marks a
refusal final when asking again cannot change it (td-authd/DESIGN.md,
"Creation, deletion and grants"). Any other refusal, a busy table's, a
claim's, a failed writer's or a failed allocation's, stops the import
before its marker, as no answer does, the profile's record kept, so the
next `init-default` asks again; root cannot tell a full ledger from a
failed allocation, so a creation is never dropped this way, and its
refusal is printed at every run until it passes or the old profile is
moved out of `~/.local/share/td-sandbox`. Each drop is printed and written
to `~/.local/share/td-sandbox/import-report.txt` before the import goes
on, each line once. The report uses its caller’s policy to format a new
line and reserve its map, list and output storage before replacing the file. A reservation
refusal leaves the line eligible for retry. The report is at most 1 MiB
and ends, when full, in a
line that says so. The import looks at 4096 entries and imports at most
1024 profiles in name order; it reports each profile past that, and that
entries were left unread, so none is dropped silently. The marker
`.imported` beside the report ends the import; until it exists, every
`init-default` imports again: a profile whose record names its own old
home was the import's, and its creation and grants are asked again,
which root's create of a sandbox the import already made, refused
`exists`, and its idempotent grants make converge. The import reads at
most 64 KiB of each policy.
## Runtime

On td a sandbox may name a declared Flathub runtime
(`flathub_app::FLATHUB_RUNTIMES`: `freedesktop-platform-25-08`,
`freedesktop-sdk-25-08`) with `td-sandbox runtime NAME RUNTIME`, and drop
it with `td-sandbox runtime NAME native`; `inspect` shows it. The launch
request names it and root's spec carries it after `profile`
(`applications/jail.md`). Setting one requires a declared name. Reading a
record checks the name's syntax alone, so a sandbox whose runtime a later
system no longer declares still inspects, clears to `native` and deletes.
td-jail is the authority at launch: it refuses an undeclared name, and
root refuses a runtime that is not installed before it answers.

`td-sandbox runtime NAME native-glibc` instead keeps td's own trees and
adds td's glibc where a program built for another glibc system looks
for it: `/lib` holds a link to each of td glibc's versioned shared
objects and to gcc-runtime's `libgcc_s.so.1`, and `/lib64` is a link to
`/lib` (`applications/jail.md`). Such a program, Claude Code's native build
among them, then runs by name, its `/lib64/ld-linux-x86-64.so.2` being
td's loader and its `libc.so.6` found in `/lib` by that loader's
default search; no wrapper, explicit loader invocation or ELF rewrite
is involved. Nothing is installed, so root checks no store for it. It
grants nothing `native` does not: a native sandbox may already run any
such program by naming td's store loader. What it does not supply is a
library td does not build, `libstdc++` among them, or a `/usr`.
`native` stays the plain choice, without these links. A devbox's root
links the same layout for its unconfined primary account, where the
argument holds too (td-forge/DEVBOXES.md, "Foreign glibc programs").

In native workspaces `bash`, `sh` and `ash` all run td-sh. Its extended
conditionals set the indexed `BASH_REMATCH` array under every name. The
`bash` name lets installers request the bash subset without implying full
Bash compatibility.

When invoked as `bash`, and only then, td-sh also:

- accepts leading `--login`, `--noprofile` and `--norc` options;
- reads `time [-p] [--]` as a reserved word before a pipeline, reporting
  real, user and system time on the shell's stderr in bash's default
  format, or POSIX's after either option, and keeping the pipeline's
  status. Processor time comes from `/proc/self/stat`, so its resolution
  is 10 ms. `TIMEFORMAT` is not read;
- reads `((` where a command can start as an arithmetic command, up to
  the matching `))`: status 0 when the value is not zero, 1 when it is or
  when the expression is malformed, which is reported. It is two
  subshells, as under any other name, if the closing parentheses are not
  together, or if two subshells would end before them. One over several
  lines comes before a here-document that its first line began, as in
  bash. A prompt and a
  script on standard input arrive by the line, and there it is also two
  subshells if the matching `))` has yet to arrive. `for ((` and
  `function NAME ((...))` are errors, as is an array element inside the
  expression;
- has the `builtin` builtin, which skips functions and answers 1 for a
  name that is not a builtin;
- takes `local`'s `-r`, `-x`, `+r` and `+x`, alone or clustered with the `-a`
  it has under every name, and `--`. `+i`, `+l`, `+n`, `+t` and `+u` are
  accepted and take nothing away, since no name has those attributes. Any
  other option, `-i` and `-A` among them, is an error that ends the script;
- sets the indexed `PIPESTATUS` array to the statuses of the last
  pipeline, or to the one status of a simple command, subshell, `[[ ]]`
  or `(( ))`.

A script without `#!` runs under the name of the shell that started it,
`bash` or otherwise `sh`. Under any other name the conformance corpus
holds td-sh to ash's and dash's answers.

td-sh never reads `.bashrc`. Login shells can read the sandbox's
`~/.profile` unless suppressed. The host's `/etc/profile` is absent from
the sandbox, preserving its initial `PATH`. The native tools include
`diff`, `sha256sum`, `sha512sum` and named-member extraction with
`tar -xzf`.

The jail binds the runtime store's `current` tree read-only at `/usr`,
with `/lib` and `/lib64` links into it, and takes the runtime's
`ld.so.cache`, `ld.so.conf` and `ld.so.conf.d` into `/etc` in place of the
host's. The workspace's `/bin` precedes `/usr/bin` and reproduces td's
links except for `sh` and `bash`, which select the runtime's Bash, and
`curl`, which selects its curl. The jail omits the native links for
`awk`, `diff`, `find`, `fold`, `sha512sum` and `stat` so the runtime supplies them. No
`LD_LIBRARY_PATH` is set, so the runtime's loader cache serves the
runtime's programs. td's own programs are static or linked against td's
imported Debian glibc, and nothing requires one to carry a `RUNPATH`
covering every library it needs (`builder/src/build_root.rs`'s
`check_output` only refuses an interpreter or `RUNPATH` outside the
store, and only for build-root outputs). That glibc keeps Debian's
compiled-in `/usr` paths, so here a td process's library search after its
`RUNPATH` (the runtime's cache, then default directories under `/lib`
and `/usr`, which serves what it loads or `dlopen`s by name that its
`RUNPATH` does not hold), its gconv modules and its locale data resolve
into the runtime: a td program in such a sandbox can load Flathub code
built against another glibc; glibc's own `dlopen` of `libgcc_s.so.1`
is among those, unless the process already has it loaded. The
runtime's code runs under the workspace filter (the development profile
when network is on), as the sandbox's account, with the sandbox's grants
and network and the host-local sockets that network reaches, and outside
the application kind's D-Bus, portal and Wayland boundaries
(`applications/jail.md`). The launch holds that generation until it ends
(WORKLOADS.md, "Runtimes").

`td-sandbox runtimes` lists `native`, `native-glibc` and the compiled
Flathub runtime names with their exact refs, without reading a home, contacting root or
changing state. It lists supported choices, not installed payloads, and
points to td-software to install them.

A sandbox installs no runtime. Install the chosen runtime in td-software;
Firefox also installs its platform runtime. With no `current` in the
runtime store the launch refuses and names td-software. Runtimes remain
until explicitly removed there, independently of application removal.
A running session keeps the generation it holds after removal; its next
launch requires the runtime to be installed again.

## Temporary files

Each named sandbox has a disk-backed `/tmp` and `/var/tmp`. The command
inherits `TMPDIR=/tmp`. Programs using either spelling have the space
available on the filesystem holding `/var/lib/td/workload-scratch`.
On installed td this is persistent storage. Each sandbox has its own two
directories under its ledger uid, outside the home and the human's
grants (td-authd/DESIGN.md, "Workload account ledger").

Sessions of the same sandbox share temporary files. They survive exit
and reboot. A sandbox can remove them itself, and deleting the sandbox
empties both directories. Existing sandboxes get the directories on
their next preparation. Any files previously stored in `~/.tmp` stay in
the home. On rollback to a deployment using `~/.tmp`, the sandbox sees
its earlier temporary-file policy. That deployment can report a sandbox
with only disk scratch as free. Creating its record again retains the
same ledger account and the files, which reappear after upgrading.
Deleting it on either deployment empties the disk scratch. `/dev/shm` remains a separate per-launch 512 MiB tmpfs.

## Authority

A sandbox's processes run as its account inside and outside the jail.
They reach the human's files only through the views root publishes from
the grant table, bound at their configured destinations, a view's files
keeping the human as their owner on disk; executable views are the
account kind's choice, never a row's or a request's (td-authd/DESIGN.md,
"Grant views"). Its home is the account's alone. Writable grants entrust
their entire contents to the sandbox, including executable files and
repository hooks. System trees are read-only. User-local installations
and replacement binaries persist in the account's home across sessions;
`~/.local/bin` comes first on `PATH`. The frontend does not download,
validate, install or update third-party payloads. Those runtime files
never become target recipe inputs or distribution seeds. The one managed
foreign runtime is a declared Flathub runtime, admitted under
`applications/updates.md#flathub-applications` and bound as above.

Network defaults to off: root's spec names `development-offline`, the
development syscall policy and executable home in a private network
namespace. `host` names `development`, sharing the host namespace,
including localhost, LAN and abstract Unix sockets. Off is not a
hostile-kernel attack-surface minimization profile. Resource caps are
inherited; td-jail prints its existing aggregate-memory/task/CPU-cap
limitation.

What the account does not bound is who may drive it: any program running
as the human can reach the intake and so start a shell in any sandbox the
ledger holds, with that sandbox's grants and network, and change those
grants within what the writer admits
(`td-login/threat-model/assets-and-adversaries.md`). The account keeps a
sandbox from the human's ungranted files, the human's other sandboxes
and applications, and the human's processes; it does not keep the
human's other programs from the sandbox.

## Image default profile

On installed and live desktop boots, the `sandbox-default` oneshot runs
`td-sandbox init-default` through `td-login exec-primary`, after firstboot
and root's workspace intake, waiting at most ten seconds for the intake's
socket. It runs the import above, then, without a readable `default`
record (an unreadable one is removed), creates `default` through root
with network off and one writable grant, the primary account's
`~/sandbox`, created 0700 and required to be a private directory of the
home reached as itself, never through a link; the record is written last,
so a boot cut short between the creation and the grant is completed by
the next, whose creation of the still free sandbox returns it. A
`default` root already holds, its record lost, is adopted as it is, its
grants its own: nothing is granted again. This is the only automatic
share; the account name is resolved at boot, never fixed to the image
seed. An existing record is left unchanged, with its networking and
removed grants. On the first boot after sandbox accounts the import can
take more than the unit's bound; a run it cuts short is completed on the
next boot.

To share a Git checkout with the launcher sandbox, run these commands in
a regular td terminal, substituting the checkout's directory:

```
td-sandbox share default ~/src/project --write
td-sandbox inspect default
```

Use `--read` for read-only access. From Super+Enter, choose
`td-term (sandbox)`, then `default`. Run `cd ~/src/project` in the
new shell. Files saved elsewhere in the sandbox home stay private. For a normal clone the grant includes its
`.git` directory: with `--write`, programs in the sandbox can change its
hooks and configuration, which your own git obeys when you next run it in
that checkout, so share a separate clone where you do not trust them. A linked worktree whose `.git` file points outside
the grant also needs access to the backing repository at its original
path. To revoke the share, run `td-sandbox unshare default ~/src/project`
in the regular terminal. Existing sessions retain their view until exit.

The image compositor's `td-term (sandbox)` opens a searchable submenu.
It lists readable profile records with a sandbox ledger account, in name
order. Selecting a name opens a human-owned td-term running
`/bin/td-sandbox shell NAME`, with normal terminal readiness and process
tracking. Each launch opens a separate shell and PTY in that account.
The launcher never
initializes or rewrites a record. Boot orders the compositor after default
provisioning but does not require provisioning success, so a damaged record
cannot prevent the desktop opening. A deleted default is seeded on the next
boot. Live media state lasts only as long as that live home does.

## Process and terminal ownership

`shell` and `run` send one launch request, `start NAME RUNTIME TERM` or
`run NAME RUNTIME pty|pipes TERM WORD...`, each word `x` and its
argument's bytes in lowercase hex. A profile using the personal home path
selects `start-home` or `run-home` with the same arguments. `shell` runs the workspace's `/bin/sh -i`, which
root names; no shell the caller names is offered. Root answers `ok`, or
`refused` and why. After `ok` root starts td-jail's workspace kind as the
sandbox's account with the accepted connection on its stdin and stdout,
and the same connection is the relay below; td-sandbox keeps no other
descriptor of the jail's. td-jail reaps the whole PID namespace when the
immutable entry ends. The entry sends an empty first frame once its
command runs. A connection that ends before that frame is a launch that
never started, and one that ends before its exit frame a session that
ended unreported: td-sandbox says so and names
`/var/log/svc/workspace-intake.log`, where root reports both. This
includes a disconnect while sending the initial PTY context. td-sandbox
shares its intake socket transport with td-agent
(`engine/src/workspace_intake.rs`), with bounded dialing and writes, and
waits at most two minutes for a launch's answer and ten for any other,
a deletion's emptying among them. Root refuses a launch of a deleted
sandbox `deleted`, which td-sandbox tells as such.

The entry opens a fresh PTY in the private devpts via td-pty, then spawns
the command as a new session leader on its slave. For a PTY with
`TERM=td-term`, the relay sets `COLORTERM=truecolor` and
`TERMINFO=/etc/terminfo` in the child's environment. The workspace already
exposes td's terminal description there. Other terminal types and pipe
sessions receive neither hint from the relay. The workspace's generic
/dev/tty (5,0) refers to that session's terminal, not the host's. PID 1
and the relay entry have no controlling terminal.

For a PTY the CLI sends one context frame (kind 7) immediately after
`ok`, before input and resize. Its payload is `NAME TASK SSH` with
single ASCII spaces, an empty task when outside td-mux and a final
`0` or `1`. The entry reads at most 99 bytes and checks the sandbox
name, the optional 32-byte mux name and the flag before spawning.
Only these display hints enter the environment as `TD_SANDBOX`,
optional `TD_MUX` and, for an SSH login, `TD_SSH=1`. No SSH addresses
or shell code cross the relay. The labels have no bearing on the
account or grants. Pipe sessions omit the frame and the hints.

On td-term the entry sends an initial OSC 2 naming the machine, labels
and program after the empty startup frame. Native td-sh sets its own
prompt and updates the title. For the runtime's `/bin/sh -i`, the entry
supplies the same labels in a plain Bash prompt. Bash can export this
template to nested shells with different color settings.

The duplex relay has a one-byte kind and little-endian u32 length, capped at
8192 bytes, with bounded 128-frame queues per reader/writer. A CLI session
shares one reservation allowance among its launch and the workers producing
owned frame payloads. The jailed entry supplies its own allowance for
received frames. Empty frames require no reservation. After PTY context,
inbound kinds are input, resize
(exactly four bytes, positive u16 rows/columns) and EOF (empty). Outbound kinds
are stdout, stderr and exit (exactly one byte). Framing and payload shape are
validated; no message chooses a host operation beyond terminal output. PTY
output merges stderr; pipe mode preserves it and forwards stdin EOF. Exit
codes are retained, signals represented as 128+signal. Blocking input and host-output writes run on dedicated workers, outside
lifecycle polling. After command exit, each output reader in turn drains
until its descriptor ends, it has been found idle (nothing read and nothing
being delivered) for about 200ms in all, counted in 5ms looks, or it has
delivered 4 MiB. A reader blocked delivering to a slow host consumer is
not idle, and the command's own output fits in any pipe or terminal
buffer below that byte allowance, so all of it precedes the exit frame,
barring a reader stalled for the whole idle allowance. Descendants
retaining stdin or a quiet or trickling output descriptor delay teardown
by about 200ms per reader; one that floods, by 4 MiB of delivery.
Delivering queued output and the exit frame can wait for the host output
consumer, but stop remains responsive even then.

The outer foreground terminal guard uses td-pty's audited termios and signal
operations. It disables local canonical/echo/signal processing, reads with a
100ms timeout and polls sizes; bytes such as Control-C go to the inner PTY's
line discipline and foreground process group. HUP/INT/QUIT/TERM/TSTP are
blocked once the relay begins and consumed synchronously. They end the
session after restoring the original terminal, rather than suspending a raw
relay. SIGKILL cannot restore a terminal. Original attributes and signal mask
are restored on ordinary return and errors. Reader threads end with the
client process and are never joined on a blocking read.

`sessions NAME` lists active CLI session IDs, one per line. An interactive
shell prints its ID on stderr. Each ID is 16 lowercase hex digits from
eight random bytes. Each session exclusively creates and locks a private
`session-ID` file before asking root to launch. Registration, listing,
stop and cleanup briefly lock the profile directory to order selection
against arrivals and exits. They scan at most 1024 profile entries.

`stop NAME ID` selects that session. With one session, `stop NAME` selects
it. With several, it reports their IDs and asks for an explicit choice.
Stop unlinks the selected marker. The relay observes its descriptor's
link count drop to zero and exits with status 143. Exiting a shell closes
its own connection, which lets the jail tear down that PID namespace.
Normal exit removes the marker. Process death releases its lock, and the
next registration, listing or stop removes unlocked markers.

## Other frontends

The crate's library shares its CLI implementation, profile reader, intake
and relay codecs with td-agent. `client::Sandbox` reads an existing profile
and holds its layout lock while asking root for its account and grants. A
tool launch rechecks the saved settings and holds the lock through the
first frame from the jailed command relay. Changed settings require fresh tool preparation.
Its pipes-mode launch uses `run` or `run-home` according to the profile. The stream adapter
frames stdin, yields stdout alone, bounds retained stderr to 4096 bytes,
and refuses malformed frames, an unreported end or a nonzero exit. A
partial input-frame failure shuts down the channel and cannot be retried
as another frame. Closing the channel ends the relay and its jail.

A td-agent template may name one of these profiles (td-agent/DESIGN.md,
"Named sandboxes"). Its tool instances share the sandbox account, home,
runtime and root-owned grants and network. They add no mounts or grants,
allocate no account and never delete the sandbox. Each instance has its
own connection; tool instances run concurrently and do not register for CLI `stop`. Root still
orders deletion against every running instance. Profile and grant edits
affect new launches; an existing jail retains its views.

Template validation and tool preparation supply a reservation policy for
discovery. It covers profile reads, the grants request and bounded reply,
and the snapshot's name, home and share paths. The parser borrows grant
rows from the reply and sizes the share list from the verified row count.
Filesystem canonicalization, derived snapshot Clone and std io::Error
boxing remain adapter debt. During launch, profile paths, record bytes, parsed
mount rows, request text and diagnostics use the caller's reservation
policy. The CLI prepares its shell banner before dispatch. Registration
reaps stale markers without collecting live IDs. Registration and cleanup
format descriptor-relative paths in fixed storage. The pipes client reads
the empty startup frame from its five-byte header before releasing the
layout lock. Before dispatch the pipes client reserves one 8192-byte receive
buffer and a 4096-byte stderr tail under the launch allowance. It validates
a complete frame before exposing stdout, reuses the receive buffer, and
moves the tail into the error on failure. After a failed read, malformed
frame, or nonzero exit, further nonempty reads keep returning an error.


## Validation

Unit tests cover bounded frames, the output drain (a consumer slower than
the idle allowance still receives every byte before the exit frame; a
descriptor held quiet after output, flooded or trickled ends the drain;
a vanished consumer fails it), the
record and its lock, an unreadable
record's removal, each request line and answer as root's intake parses
them, home-relative grant paths, a held sandbox never created over and
its adoption, the import's drops, adoptions, bounds, report and
convergence after an interruption, `init-default`'s order, its refusal
of a linked `~/sandbox` and its completion of a seed cut short, and a source pin that td-sandbox starts no
program outside the jail.
td-authd's tests cover the intake's verbs, `status`, a creation that
never goes over a held sandbox, the deletion's order, mark and home
emptying, root's reading of a home by its listing and mark, the refusal
of a deleted sandbox's launches and grant changes, and the per-name
ordering; td-jail's that td's account may not name the sandbox profile.
td-pty's tests verify exact terminal restoration and pin its raw surface.

The `sandbox-evidence` boot oracle (`TD-SANDBOX-ACCOUNT-OK`) runs the
whole path on an installed autotest image. As the human it creates a
sandbox, shares a directory and sets network off, then runs a command
that must see a sandbox uid, write and execute in the share, list the
human's home as the share alone (the home is 0700, so a listing proves
the jail's view of it, not the discretionary bits, hides the rest), fail
to read a world-readable file of the home it was not granted, find no
network beyond loopback, and fill its own home with a directory of mode 000.
The network checks call td-agent's `workspace-probe`: `offline-network`
admits only loopback and the kernel's optional default `sit0` with all
traffic counters zero, and requires both IPv4 and IPv6 routes to stay on
loopback. `host-network` requires another interface; the inert tunnel
cannot prove host access. The kernel tables are read with a size bound.
Root checks the shared file's owner on disk. With the sandbox's record
removed, a create over the held sandbox must be refused, naming `adopt`,
its home kept, and `adopt` must record it; with network host a run must
see an interface beyond loopback, and the grant table must hold both
rows. After the delete no row of the name may remain, the ledger row
must stay, and the home must hold root's mark alone; then the seeded
`default` must write and run a script in `~/sandbox`. No pty session is
driven, since no program in the image's `/bin` opens one for a test;
`start` shares the launch path with `run` but for the relay's PTY, which
td-pty's tests cover.
