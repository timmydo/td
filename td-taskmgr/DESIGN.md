# td-taskmgr

td-taskmgr is a graphical Linux task manager built with td-ui. Resource
history occupies the upper pane; a parent/child process tree remains in the
lower pane across graph tabs. CPU and memory plots connect a resource spike
to the processes observed at that time. Process actions send signals under
the caller's existing authority.

Version 1 is implemented for standalone Wayland sessions and the td image.
It includes the collection/model crate, read-only `--sample` command,
Wayland window and descriptor-bound process controls.
The td image stages the complete target output and exposes /bin/td-taskmgr.
The authority-mode compositor launcher starts it through fixed request 07
after dropping to the human credentials and checking the session cgroup.
It retains the system PID view and ordinary signal permissions. Root
AGENTS.md and DEVELOPMENT.md govern implementation and landing;
[td-ui](../td-ui/DESIGN.md) owns the shared widget contracts. The validation
section records the completed delivery and the scope of its evidence.

## Scope and portability

Version 1 is one self-contained Rust executable for Linux x86-64
Wayland, on td and other distributions, including Guix. It uses std and
the sibling td-ui, td-taskmgr-model, td-json, td-fs and td-alloc crates, with a standalone Cargo.lock and no registry or
git crates. The bitmap font and toolkit are compiled in. Its runtime
assets are optional. The live window reads td-ui's pinned outline face
from `/etc/fonts/jetbrains-mono-nerd` or, on a distribution that does
not ship it, from the user's or the host's font directories (where
`./install-fonts` puts it), and where none has it or
`TD_UI_FACE=bitmap`, draws with the compiled font; and it reads, and on
F12 replaces, the one-line theme file td-ui keeps for it,
`td-taskmgr/theme` under the configuration home, painting in `SAND`
without one. It requires no td
daemon, systemd, external commands, libwayland, shell, or fixed store
prefix. A host build uses the host Rust toolchain and declared linker; a
shipped td build follows the source-built target graph. Self-contained
does not promise that a dynamically linked host build works with another
distribution's dynamic loader: host packaging may build for its own
libc.

The host build command is:

```text
cargo build --offline --release --manifest-path td-taskmgr/Cargo.toml
```

Build from a checkout containing td-ui and its declared shared source and
font trees. The installed executable does not need that checkout. The
application reads WAYLAND_SOCKET, WAYLAND_DISPLAY and XDG_RUNTIME_DIR and
passes their values to td-ui's endpoint resolver, and TD_UI_FACE and passes
its value to td-ui's `pinned_face`; td-ui's face search itself reads
HOME, XDG_DATA_HOME and XDG_DATA_DIRS, to find the outline face, and
XDG_CONFIG_HOME and HOME, to find the theme file.
The user runs the program
as their desktop identity. Missing display support produces a useful startup
diagnostic; unavailable metrics leave a usable window with field-level
diagnostics. --help and --font-license work without a display.

There is no X11 backend or ARM deliverable in version 1. Keep architecture
details in audited Linux adapters: no x86 syscall numbers, register layout,
page-size assumption, native-endian record encoding, or tick-frequency
constant in parsers, metrics, widgets, or application state. Pass runtime
page size and clock tick frequency explicitly into metric conversion. A
future ARM port should replace adapters and extend td-ui's platform support
without redesigning the application model.

Version 1 excludes elevation, remote monitoring, per-process network and
disk attribution, application/service grouping, thread rows, priority and
affinity editing and recording new profiles. The profiler browser reads
captures published by td-profiler.

## Window and navigation

The window title is Task Manager and the application ID is td-taskmgr.
It uses td-ui's palette, font, input handling, and software draw stream,
the live window in its theme: `~/.config/td-taskmgr/theme` names it and
F12, td-ui's theme chord, moves to the next and keeps it
(td-ui/DESIGN.md, "Themes"). The window takes F12 from the keyboard
alone, so the state and the control socket never see it; the plots'
series colours are data and keep their values in every theme.
`--preview` paints in `SAND`.

F1, td-ui's key list chord, is the window's too, taken from the
keyboard alone (td-ui/DESIGN.md, "Key list"). It opens the list of the
state's keys over the frame, from `State::key_sections`: what has the
keyboard first (an open menu, the confirmation or its results, a
request preparing, sending or cancelling, else the focused pane, the
contributors in the graph's stead while they are shown), then
Everywhere, whose first rows are derived from the control socket's
chorded `control::BINDINGS`, then each focus's, the menus', the
confirmation's, td-ui's `confirmations::KEYS`, and Action under way's:
while a request is under way the process actions take every key but
C-q, Escape asks to cancel it and the rest do nothing until it settles.
The rest of the rows are tables beside `State::key`, and the window's
own F1 and F12 end it. While it is open the state hears no key, no
press and no motion: the list's reading keys scroll it, repeating while
they move it, and F1, `q`, Escape or a left press close it; a drag
under way ends when it opens, a left or right press and the left
release after it reach nothing else, the left press also ending a key
repeat under way, so a reading key held through the click does not go
on into the state, the pointer's position is only recorded, so a menu
behind the list keeps its hover and submenus, wheel rows scroll it and
columns are dropped. Losing the seat or its pointer forgets a press
the list took. A resize lays it out again; it is
painted last, in the theme, and never in `--preview`. The control
socket's input still reaches the state while it is open.

The toolbar groups Live and refresh cadence, Compare and Details,
Help and Profiler, then Tree, Top CPU and Top RAM. They all fit at
800 logical pixels. Wider windows get extra spacing between groups.
Live (C-l) becomes Go live while inspecting. Compare (C-a outside
search) clears the selected process filter. Details changes to Back
(Escape) inside a process. Tree (C-0) restores the PID hierarchy.
Top CPU (C-1) and Top RAM (C-2) select the descending flat rankings
and return to the first row. Clicking the active column heading still
reverses that order. Help is the
pointer's way to the key list (td-ui's `keys::BUTTON`): a press and
release on it answer `Outcome::ShowKeys`, which changes nothing in the
state and which the window answers by opening the list as F1 does. The
control socket's `Remote` answers a driven click on Help as ignored and
leaves the window no effect, so the list opens only from the live
pointer or the physical keyboard.

```text
+------------------------------------------------------------------+
| Overview | CPU | Memory | Network | Disk                          |
| CPU history                     Memory history                    |
| Network receive/send            Disk read/write                   |
| Live / inspected time           contributor legend or device list |
+===================== draggable divider ==========================+
| Search processes...             Process actions                   |
| Process  PID  UID  State  CPU %  RSS  CPU time  Tree CPU %  Tree RSS |
| v parent                                                          |
|   > child                                                         |
|   > child                                                         |
|                         scrollable process tree                   |
+------------------------------------------------------------------+
| Sample age / coverage / action result                             |
+------------------------------------------------------------------+
```

Overview uses two columns from 768 logical pixels and a second row
when it fits. Each plot uses a titled td-ui chart with its selected
value on the right and the series underlined in the legend. Dedicated tabs
give one resource more room and expose its legend or device selector.
CPU includes total and per-logical-CPU detail; Memory includes RAM and
swap; Network and Disk show separate directions. These are resource tabs,
so they have no close buttons. Switching tabs preserves process selection,
search, sort mode, expansions, scroll anchor, and the inspected time.

The divider initially splits usable height equally and is draggable and
keyboard adjustable. Dedicated resource tabs keep one row of cards as
the divider moves, so
adding height enlarges their graphs rather than adding rows and shrinking
them. More cards remain reachable with PageUp/PageDown or the wheel.
The range above the plots counts all visible cards including the
device list. It disappears when all cards fit.
Overview uses up to two rows. Both panes retain useful minimum extents.
Narrow windows reflow Overview and scroll graph content; the lower pane
retains its search, column headings and at least one process row when
space permits. At smaller extents show a resize message without losing
state or extending hit regions outside the surface. The tree has
horizontal and vertical scrolling; rendering visits visible rows rather
than the whole tree.

Tab moves focus among tabs, graph, divider, search, tree, and actions.
Arrow keys navigate the focused control. Tree Left collapses or moves to
the parent; Right expands or moves to the first child. Up/Down, Home/End,
and PageUp/PageDown navigate visible rows. C-f focuses search; S-F10
opens the selected row's context menu, and F10 opens the Process menu.
Escape dismisses the innermost menu
or confirmation before affecting other state. Graph timestamps and
contributors are keyboard selectable, with a visible focus indicator and
text values so color and precise pointer positioning are never required.

## Linked history and process tree

Collection continues while inspecting history. Live follows the newest
sample; clicking a historical time pins an immutable snapshot and shows its
age prominently. The lower pane remains the same tree widget but displays
the processes and parent relationships recorded in that snapshot. A Live
control explicitly returns to current observations. Historical rows never
offer process actions, even if an apparently matching PID still exists.

CPU and Memory have system line plots and separate process line plots.
Each process keeps its own gaps, so an unreadable or newly observed process
cannot blank another process's history. Selecting a process filters these
process plots to that identity; the system plots retain their machine-wide
basis. Compare all (C-a outside search) clears the process selection
and any contributor list. Comparison series retain their palette slots
while inspecting a selected process; names remain explicit. Selecting a
series reveals
and selects its process row, expanding recorded ancestors in tree mode.
Search cannot hide a graph-selected row: reveal it and its ancestors as an
explicit selection exception without discarding the query. Clicking a time
outside a particular series opens a ranked contributor list for that time.
Selecting a named system series inspects that metric without replacing the
graphs; clearing the series (Space) opens contributors on CPU/Memory.
The list uses the same metric and sample as the graph and can reveal any
retained process, including one now exited. Network and Disk clicks inspect
device/interface values at that time and never invent a process selection.

Comparison mode draws at most eight named process series. Choose them by
peak value across the visible history and break ties by process key. Keep
their legend order fixed over that view. Remaining measured processes
form Other observed, which opens the contributor list rather than
selecting an arbitrary PID. A selected process instead has one series,
including explicit gaps when absent from retained samples. Missing
observations are gaps, not zeroes. System CPU activity and RAM consumption
are not forced to equal the sum of process observations.

A display key contains the collection-session generation, PID, and kernel
start-time ticks. A PID reused with a different start time is a different
row and series. This key correlates observations; it is not authority to
signal a process. Parent links resolve within each snapshot. Missing,
inaccessible, or inconsistent parents place children beneath an explicit
Parent unavailable root. Reject self-links and break cycles deterministically
with a diagnostic. Walk and aggregate iteratively, with bounded depth.
Synthetic grouping roots can receive navigation focus and expand/collapse,
but have no process identity, action menu or actionable subtree.

Show all visible processes, including other users' processes when
readable. Search matches the displayed command/name, PID, and numeric
UID; matching descendants keep their ancestors as context rows. Search
does not change subtree totals or the scope of a subtree action: actions
resolve recorded snapshot ancestry independently of visible rows. Own
CPU/RSS, lifetime CPU time and subtree CPU/RSS sorts produce a flat
global ranking, including processes beneath collapsed parents; search
retains only matches and an explicit selected exception. Sorting by
Process restores the parent/child tree and saved expansions. PID, UID
and state also sort siblings in tree mode. Every sort uses a stable
process-key tie-break and returns the viewport to the first row. Default
is PID ascending; clicking a numeric heading starts descending; a text
heading starts ascending, comparing the displayed text by Unicode scalar
value. Repeated clicks on the active sort heading toggle
ascending/descending. Refresh preserves selection and the first visible
row by key. While a pointer gesture or menu is active, freeze row
geometry; actions bind to the captured target, never a later row at the
same index.

The columns are name, PID, numeric UID, state, own CPU %, own RSS,
lifetime CPU time, subtree CPU %, and subtree RSS. Common Linux state
codes appear before the corresponding word, with a badge for Running and a warning for
Blocked and Stopped. Thin bars beneath CPU and RSS show fractions of
one CPU and total RAM, capped at a full bar. Numeric values keep
their full range. A missing reading or denominator draws no bar. Command-line detail is
available on demand with a bounded read and clear truncation. Escape
control bytes and display invalid UTF-8 safely; process-controlled text
never supplies menu syntax, markup, commands, or authority. An
unreadable field is Unavailable, not 0. An absent row is marked no
longer observed; call it exited only when there is positive exit
evidence. Visibility loss alone does not prove exit.

Subtree values sum each observed process once, including the parent.
Collapsed children remain included. Partial coverage is visible on totals;
there is no accounting for unobserved children between samples. No process
action interprets the visual indentation or a substring match as its target.

## Process detail view

Double-clicking a process row or pressing Return or Space (td-ui's
default tree chords) opens a detail view for its exact process key.
Details (Return) provides the same toolbar action. Its CPU and RSS plots
use retained history for that process, with one row of cards and
PageUp/PageDown access when both do not fit side by side. The lower pane
roots a parent/child tree at that process; unrelated branches and
ancestors no longer consume its indentation. A Parent button and M-Up open
its observed parent using the same key-bound view. An unavailable parent
is informational, not an invented PID target.

The detail identity stays fixed while selecting related rows for ordinary
process actions. Double-click or Return on a related process opens its
details. The view has its own subtree search and expansion state. Back or
Escape restores the broader search, sort, expansion and first visible
anchor when still available. If the saved selection is absent, Back clears
it. Graph-tab changes and sorting a heading return to the broader view; a
heading click toggles the visible detail sort, not the saved browse sort.
Comparing all also exits details and clears the plot filter. A missing
identity leaves an explicit unavailable detail view. PID reuse never
redirects it, and historical details retain the existing prohibition on
signals. Historical plots begin with retained observations; opening a
detail does not reconstruct past CPU/RSS samples.

`pointer::DoubleClick` pairs completed semantic row clicks using explicit
monotonic timestamps and logical coordinates. Keys, scrolling, resize,
focus loss, nonrow clicks and canceled row releases retire the pair. The
shared tree still captures the exact row identity for each press/release;
a completed pair opens a view, never bypasses process-action confirmation.

## CPU profiler

Profiler (C-p) reads the newest available capture on this boot in
Live. After inspecting a graph, it looks for a capture near that
observation. The collector saves its wall second at the start of the
scan for this lookup only. The report's wall start and rounded-up
monotonic duration give an approximate half-open interval in seconds.
A wall clock step or sleep can shift the match. No match, multiple
matches, unavailable data and unreadable directories have explicit
messages. A capture in progress may become available after rotation.
F5 reloads. A read never enables collection, grants access, sends
data elsewhere or regenerates a report.

The reader uses ordinary file permissions. On td an analyst needs
access to the profiler-read group as described in
[td-profiler](../td-profiler/DESIGN.md#6-retention-and-confidentiality).
An authorized local copy can also be opened directly with
`td-taskmgr --profile ABSOLUTE-CAPTURE-DIRECTORY`. It opens the given
directory independently of the current boot or graph, in a separate
window without a control socket. The live window handles profiler
input and painting locally. Driven clicks and keys cannot open it
and driven composition never includes profiler data.

Processes and Functions show up to 32 entries each from the schema-2
overview, with sample counts and shares of all CPU samples for the
whole capture. The header reports loss, corruption, unresolved and
truncated stacks, and omitted errors. Tab switches lists, arrows and
the wheel move the selection. Return or a click on a process with a
known start filters the displayed top functions by PID, start kind,
start value and exec generation. Escape backs out of this filter,
then returns to the manager. Capture rows are never live signal
targets. Missing entries can simply lie outside the top 32.

One background read can run at a time. Closing discards its result
without waiting for I/O. Automatic discovery looks at up to 64
entries beneath `/var/lib/td-profiler/captures`, considering completed
names for this boot only. Partial and quarantined trees are excluded.
A published manifest marked incomplete is skipped even when it has
an overview. Stack totals must sum to the sample count. The overview
must agree with the manifest on stack counts and omitted errors.
The reader uses td-fs to check regular files across open and requires
EOF after the advertised length.
The reader bounds each of `manifest.json` and `overview.jsonl` at
2 MiB. A reusable td-json arena limits the manifest and each of the
129 overview lines to 65,536 tokens and nesting depth eight. The
reader charges buffers and retained rows to the shared model budget.
Names are display labels with control and non-ASCII characters
replaced and long labels truncated. The reader checks the schema,
identity fields, ranks, displayed totals and quality counts it uses.
It does not authenticate an imported report.

## Measurements

Sampling defaults to one second; supported choices are 0.5, 1, 2 and 5
seconds. Retain up to 120 seconds and 240 samples, subject to the memory
budget below. These are simultaneous ceilings: at five-second intervals
the time limit retains at most 24 samples, while the byte budget may shorten
history further on a large system. There is no guaranteed 120-second window.
Retain identity strings once in a budgeted shared table, with compact
per-snapshot metric and parent records; charge all referenced identities
until their last snapshot is evicted. Record monotonic collection start/end
and actual elapsed time;
wall-clock labels do not determine rates. A scan is an observation interval,
not an atomic kernel snapshot. Counter regression, reset, a new identity,
missing predecessor or zero elapsed time starts a fresh baseline and a gap.
Changing the explicit device selection recomputes the plotted history with
that membership; missing selected members remain gaps. Do not interpolate across gaps or catch up with
a burst of scans after a stall. Stale readings display their age.

### CPU

Use /proc/stat aggregate and cpuN counters. Total capacity is the sum of
user, nice, system, idle, iowait, irq, softirq and steal deltas; guest fields
are already included and are not added again. Busy excludes idle, iowait
and steal; expose iowait and steal separately. CPU hotplug or an inconsistent
counter interval resets the affected baseline. The system graph is 0..100%
of observed machine capacity; a per-CPU graph is 0..100% of that CPU.
These fields and iowait's limitations follow
[proc_stat(5)](https://man7.org/linux/man-pages/man5/proc_stat.5.html).

Own CPU is the delta of utime + stime, without waited-for-child counters.
Use ticks per second and elapsed time for a one-logical-CPU basis: a
multithreaded process can exceed 100%. Label that basis on the table and
process plot; subtree CPU uses it too. The system and contribution plots
have distinct axes. Include process guest time only through utime.
Lifetime CPU time is `(utime + stime) / CLK_TCK`, using the runtime tick
frequency, displayed as hours:minutes:seconds.milliseconds. It is the
process's cumulative user plus kernel execution time since start, including
execution before the task manager opened. It excludes waited-for-child
counters, is available on the first observation, and is separate from the
interval CPU percentage. Missing counters, zero tick frequency or an
unrepresentable conversion remain unavailable. Sorting CPU time ranks all
processes globally. Source fields follow
[proc_pid_stat(5)](https://man7.org/linux/man-pages/man5/proc_pid_stat.5.html).

### Memory

The system plot shows MemTotal - MemAvailable and available RAM, with swap
used as SwapTotal - SwapFree on its own scale. If MemAvailable is missing,
report that metric unavailable rather than silently substituting MemFree.
Cache and reclaimable fields may be shown as detail, not additional disjoint
pieces summed with used RAM. Definitions follow
[proc_meminfo(5)](https://man7.org/linux/man-pages/man5/proc_meminfo.5.html).

Process contributions use resident bytes from RSS pages and the runtime
page size. RSS is approximate and shared pages appear in multiple processes.
Label process RSS as including shared pages and subtree RSS as summed RSS.
Process sums may exceed physical RAM and are not a decomposition of system
used memory. Version 1 does not continuously walk smaps for proportional
accounting. The RSS limitations are documented in the kernel's
[procfs reference](https://docs.kernel.org/filesystems/proc.html).

### Network

Read interface receive/transmit byte counters from /proc/net/dev, with
sysfs identity/detail where available. Display bytes per second and observed
cumulative counters separately. Select an interface or an explicit sum of
selected interfaces. For the initial default, prefer a non-loopback
interface that is operationally up and has a sysfs device link, then any
operationally up non-loopback interface, then any non-loopback interface.
Break ties by name; fall back to loopback, or show no interfaces. Keep a
user's selection until they change it, including while a device is down.
Never infer unique host traffic by summing every bridge, veth, tunnel, and
physical interface. A multiple-interface selection is labelled Sum of
selected interfaces and may count the same traffic at multiple layers.
Interface names can change; use ifindex when available and reset on
disappearance, replacement, or uncertain continuity. Collection sees the
caller's network namespace and labels that scope. The source choices follow
the kernel's [interface statistics](https://docs.kernel.org/networking/statistics.html).

### Disk

Read /proc/diskstats with /sys/dev/block identity and topology where
available. Plot read and written bytes per second; diskstats sectors are
512-byte accounting units regardless of hardware sector size. Show IOPS
and busy-time percentage as detail; busy time is not a reliable measure of
saturation for every device. These semantics follow the kernel's
[I/O statistics](https://docs.kernel.org/admin-guide/iostats.html).

Select one block device by default: prefer a whole device with a sysfs
device link, excluding loop, RAM and zram devices. Then prefer another
whole device excluding those classes, then another device outside those
classes even if topology is unknown, finally any available device.
Break ties by major/minor number; logical dm/md devices are available but
do not displace a physical device in the first preference class. Offer
partitions and logical devices explicitly, and preserve user selection.
An optional sum lists its members and warns of overlapping layers; do not
silently add partitions to their whole disks or device-mapper devices to
their backing devices. Membership changes reset the summed baseline.
Device removal produces a gap, and reappearance requires a fresh baseline.
If sysfs is unavailable, keep individually named counters and mark topology
unknown. Version 1 measures block activity, not filesystem capacity or
network-filesystem traffic.

## Process controls and authority

Use td-ui's shared menu and submenu implementation. The context menu and
keyboard-opened Process menu expose Selected process and Process and
observed descendants scopes, each with Terminate (SIGTERM), Force kill
(SIGKILL), Suspend (SIGSTOP), Resume (SIGCONT), and Send signal. The latter
lists supported named Linux signals, with numbers resolved in the platform
adapter; queued payloads, thread-directed signals and arbitrary numeric
input are outside version 1. Menus are data passed to td-ui, not an
application-specific renderer or submenu state machine.

Every action uses td-ui's shared confirmation dialog, naming its signal,
scope, current target identity and command, with Cancel initially focused. For a subtree, show
the complete bounded member list and count, including hidden descendants.
New observations do not change a pending request. Key repeat and duplicate
clicks cannot send a request twice. Confirming sends one signal to each
captured process; it does not automatically escalate SIGTERM to SIGKILL.
Successful delivery is reported as sent, not as proof of exit or suspension;
subsequent observations report state. Closing the window does not resume
processes it stopped or undo signals already sent.

Actions use stable kernel process references. Open a process's procfs
directory, read its current identity and confirmation details relative to
that retained directory, and hold it through confirmation and delivery.
Linux permits that descriptor as the target of pidfd_send_signal. Never
reopen a numeric PID at delivery time or fall back to kill(PID). A retained
directory cannot retarget a reused PID, even though it does not prevent PID
reuse. See
[pidfd_send_signal(2)](https://man7.org/linux/man-pages/man2/pidfd_send_signal.2.html)
and the [procfs descriptor
contract](https://docs.kernel.org/filesystems/proc.html).

Preparing an action is a fresh observation: compare its display key with
the selected live row, refuse a mismatch, and show the descriptor-bound
details in the confirmation. Start-time ticks alone are not an unforgeable
identity or a promise against same-tick reuse; the confirmation authorizes
the currently pinned instance, not an earlier observation. Historical
inspection must return to Live and prepare a new request before any action.
Reject controls if the procfs mount's PID view cannot be established as the
caller's own, rather than mixing namespaces. Missing syscall support or
denied descriptor access leaves monitoring available and controls disabled
with the concrete reason.

Subtree preparation makes a fresh bounded scan, resolves parent links,
pins every listed member, and refuses inconsistent identities or cycles in
the selected subtree before presenting the list. An unrelated process that
vanishes during enumeration is omitted; other unreadable entries refuse
preparation with their PID. Every retained member is revalidated. Unrelated
cycles or deep ancestry do not disable a bounded selected subtree. A
non-vanished unreadable PID can belong to that subtree, so it refuses
subtree preparation system-wide, for example with foreign-UID entries on
a hidepid=1 mount; selected-process actions remain available. This is the
observed membership, not an atomic
process-family operation: later children are excluded, reparented captured
members remain included, and exited members are reported individually.
Send parents before children for SIGSTOP and SIGCONT in deterministic
preorder; use children-before-parents postorder for the other signals.
Delivery order cannot guarantee scheduling order or an atomic stop/resume:
parents may respawn children or react to child state changes before their
own signal takes effect. Newly spawned processes remain outside the request.
Do not use a process group, cgroup, repeated descendant chase,
or a freezer as a substitute. Refuse an over-budget or incompletely read
subtree rather than silently sending to a truncated selection. An unseen
process excluded by kernel visibility cannot be promised as a member.

The kernel checks each signal using the caller's credentials. Do not infer
permission solely from a matching UID. Report sent, exited, permission
denied, and other errors per member, including partial success; there is
no rollback or automatic retry. The manager itself and namespace PID 1
are not actionable in version 1, including through subtree membership.
Preparing a subtree containing either refuses the whole action and names
the protected member; it never silently drops that member from delivery.
This includes nested namespace inits: killing one implicitly kills its
namespace, exceeding a selected-process request or its captured member set.
The host task manager runs as the primary human. For a jailed process
in a workload account it offers the same named signals and scopes. After
the local confirmation, the authenticated settings intake holds the captured
targets while the user presses Ctrl+Alt+Delete and H. The trusted screen
names the signal, workload kind and name, selected host PID, scope, count
and requesting task-manager PID. Its fresh approval authorizes precisely
the pinned set. Focus may pass to secure attention while this request is
pending. Closing the window cancels a request still awaiting approval.
After consent, td-authd passes each retained procfs directory as standard
input to a fixed helper running as the workload account in the host PID
namespace. The helper delivers the signal on that descriptor. The window
reports each result, including unconfirmed delivery if a helper times out.
An ordinary process outside these accounts uses the caller's own kernel
signal permissions.

For a physical Super+Shift+Q on a native window, the paired compositor
captures the connector's identity. td-authd invokes the fixed
`--force-quit-peer PID INODE` operation through td-login as the human.
The helper verifies the live procfs identity, caller and target accounts
and protected-process rules before sending SIGKILL on the same descriptor.
A native client can be launched from any terminal or desktop entry point.

The signal adapter is recorded in `unsafe/td-taskmgr.md`. One x86-64 syscall
instruction issues pidfd_send_signal with null siginfo and zero flags;
only the adapter resolves the closed named-signal enum to numbers. A
separate fixed signal-zero startup probe opens and validates the manager's
own directory, retains it through the probe, then closes it. Each preparation
opens and validates the caller's procfs view again.
Fresh status requires matching PID/TGID and NStgid; the manager's own
NStgid must contain one value matching its PID. Any target NStgid value
of 1 identifies a protected namespace-init member. Missing or inconsistent
status disables controls or refuses preparation. std owns all descriptors;
no process-number fallback, raw adoption or privilege change is admitted.

## Collection and resource bounds

Pure parsers consume bounded bytes and explicit conversion constants.
The collector reads only required procfs/sysfs data and optional command
detail, never process memory or environment. The application model owns
snapshots, history, selection and intents. td-ui owns geometry, focus,
hit testing and drawing; it knows no PID, procfs path, signal or privilege.

Use one collection worker and one outstanding action request, with bounded
handoff to the Wayland thread. The application consumes pending snapshots
and action results from td-ui's tick callback under its bounded idle wait;
it does not assume a cross-thread wake mechanism or wait for a frame callback
to collect results. Sampling never blocks input or holds a model
lock during filesystem I/O. Replace an undelivered sample with the newest,
mark skipped intervals, and do not queue unlimited work. Monotonic timers
are independent of compositor frame callbacks; a hidden window does not
accumulate frames or a redraw backlog. Workers check cancellation between
bounded operations, and a stalled worker never causes replacement threads
to proliferate. Closing cannot wait indefinitely for a filesystem read.

Initial ceilings are 32,768 process rows per sample, 256 tree levels,
1 MiB per aggregate source file, 64 KiB per process source file, 4 KiB of
retained command detail per identity, 256 interfaces, 1,024 block devices,
4,096 logical CPUs, and 256 pinned targets per action. Per-CPU detail is
scrollable and draws only visible plots; omitted CPUs are disclosed and do
not change the basis of the independently read aggregate CPU counter.
Limit total retained model/history data
to 64 MiB, including strings, maps, and a pinned inspected snapshot; keep
at most 240 samples. td-ui's separate surface/buffer ceilings still apply.
Implementations must enforce byte budgets before growth, not only count
limits after allocation.

Evict oldest unpinned samples to meet the history budget and display the
actual retained duration. If a pinned inspection prevents a new sample
from fitting, stop admitting new history and explain that Live releases
the inspection; never silently move the inspected time. A current scan
that exceeds a bound is partial with explicit omitted counts where known.
It cannot authorize a subtree action. Process counts may be unknown if
enumeration itself fails. Reuse scratch buffers and reserve fallibly;
enumeration, sorting and aggregation must remain bounded under churn.

## Implemented backend

The dependency-free crate currently offers `--sample [COUNT]` with
`--interval 0.5|1|2|5`. The default count is two, the maximum is 240, and
unavailable first-interval rates are printed explicitly. The command is a
read-only backend probe. It does not open a window, send signals or claim td
image integration. The default invocation opens the Wayland window using
td-ui, in its pinned outline face or its compiled font. Process controls
use the desktop caller's existing authority.

The `no_std` td-taskmgr-model library owns measurement parsing, bounded device
records, device continuity and default selection, memory
accounting, identity versions, snapshots, history, process trees, search,
ranking, contributor selection, typed action requests and bounded process
membership planning. It resolves process details within the selected snapshot
and formats process summaries, graph headings and device details into
fixed-size text. The host supplies an `IdentityLock`
backed by its mutex. Poisoning refuses ordinary access and still permits
the snapshot destructor to release each reference.

`parsers` takes bounded bytes and explicit units. `linux_read` owns one
charged reusable source buffer, descriptor-relative process-file reads and
native-width auxiliary-vector decoding for runtime page size/tick frequency.
`collector` owns process/CPU baselines and reuses bounded scratch; `devices`
owns aggregate interface/block baselines and best-effort sysfs topology.
Unknown device continuity produces a rate gap, not a guessed delta. A
process name arena is capped at four MiB per in-flight batch. Duplicate
observed PIDs keep the latest read and mark coverage partial. Malformed or
repeated CPU rows retire per-CPU detail; duplicate aggregate rows retire the
aggregate reading. CPU-list changes reset the aggregate interval without
changing its independently read capacity basis. Retained CPU/interface/disk
arrays reserve the observed count, not the maximum hardware roster; reusable
collector baselines retain their fixed ceilings. Allocation failures during
enumeration reach memory-pressure reclamation instead of silently reducing
the process list. Explicit row/name ceilings still produce partial coverage,
counting remaining numeric entries within the enumeration bound. Reused
procfs/sysfs path buffers avoid per-row path construction allocations.

One shared `Budget` charges owned capacities and fixed model/control state,
including startup Arc counters, before variable storage grows. Capacity
accounting conservatively charges embedded container headers again and
excludes allocator bookkeeping and thread stacks. Collection
batches, baselines, identity strings, temporary model-construction buffers,
retained snapshots and the inspected snapshot use this same ceiling.
`identities` stores immutable name versions in reusable generation-checked
slots with a sorted lookup; each batch sorts new entries once. Snapshot
ownership releases its references automatically. The brief identity lock
never spans filesystem I/O. Hierarchy resolution and totals are iterative;
unknown fields, partial coverage and overflow remain explicit.

`history` enforces both the selected cadence's sample count and the rolling
120-second age limit. An older pinned inspection remains separately
retained, still charged and counted, but does not inflate the reported
rolling duration. `model` admits at most one pending batch and reclaims at
most one unpinned snapshot per tick after a refused allocation. The caller
returns to input dispatch before retrying. Live releases the pin. Process
selection remains a key when the row is no longer observed.

`worker` owns one collection thread and one replaceable pending update.
Overwritten/missed observations are counted. Interval changes wake its
bounded wait; it schedules a fresh interval after an overrun rather than a
catch-up burst. Closing requests cancellation and drops the thread handle
without waiting on a stalled filesystem read. No replacement worker is
started. The window consumes this handoff on td-ui ticks, with the
collector's own monotonic origin for sample-age calculations.

`contributors` chooses at most eight names by peak across the caller's
visible samples, retains a selected observed process, breaks ties by key and
keeps series order by key. Retained named keys keep their palette slots; new
names take free slots. Missing observations and unknown/overflowing Other
observed totals stay gaps. The model retains device selection and computes checked
selected-device sums. The window drives search, sibling ordering and
the visible tree or flat ranking projection. Process controls use a separate bounded action worker.

The affected-check mapping runs the discovered standalone crate and
workspace lock/test/Clippy preflight. The target recipe stages td-taskmgr, td-taskmgr-model,
td-ui, td-json, td-fs, td-alloc and their dependencies, and the tests' dev-dependency
td-test-compositor that cargo reads to resolve the lock, builds offline
with td's Rust toolchain, and installs a static binary with
the standard frame-pointer/debug-companion policy. Its companion check executes the realized binary's help and two
bounded resource observations. Source edits select the local pin and target
recipe checks; DESIGN.md remains excluded from staging and source hashes.
The image and launcher runtime coverage is recorded below.

## Implemented window

`projection` constructs globally ranked metric rows or sibling-sorted
parent/child rows with
search ancestors and selected-row exceptions. Explicit labels identify both
kinds of context without changing the query. `view` adapts those rows to
td-ui's tree table, charging its storage and reusable visible cell cache to
the model budget before painting. A failed working-set allocation pauses
history admission and retries on ticks, reclaiming at most one older
unpinned sample per tick while preserving the newest observation and the
inspection. Painting reuses reserved cells and cannot grow model storage.
The toolkit permits 32,769 visible rows so the 32,768-process ceiling also
fits a synthetic Parent unavailable root. Column widths preserve the
CPU-per-core and shared-RSS basis labels.

`plots` borrows the rolling history into charged visible chart caches.
The model chooses axis bounds, units and labels from the visible peak.
Missed handoffs insert an explicit gap between real observations rather
than drawing a line across the missed interval. Each observation retains its
original predecessor ID, so eviction holes also break the line without
inferring gaps from the current sampling cadence.
`ranking` exposes every retained contributor at an inspected time and
reveals the selected row through the same projection. Its visible formatting
cache is reserved before painting, sharing the view-recovery policy.
`device_selection` retains explicit interface/block membership, including an empty selection;
checked sums become unavailable on overflow or missing members. Device
cards show cumulative counters, interface scope and block IOPS/busy detail.
Busy time is labelled independently of saturation. The list is keyboard
reachable even when a narrow pane displays only one card at a time.

`ui` owns focus, search, split ratio, graph navigation and captures. Its
single dispatcher serves physical input, preview composition and optional
local driving. Synthetic-root selection survives refresh and disclosure.
Pointer-leave gesture cancellation preserves keyboard focus; real keyboard
focus loss removes highlights and focus return restores the active control.
Divider movement updates geometry immediately and coalesces chart-data
rebuilding on ticks; unheld hover movement does not rebuild chart adapters.
Admission pauses during pointer capture; canceled releases outside the
original pane cannot activate a later row or graph. A failed view refresh
releases old plot caches before constructing replacements. If replacement
still fails, it releases the old projection and retries once before painting;
continuing pressure enters the bounded tick-recovery path. An unavailable
view never presents old data as the newly selected sample. The status
reports age, partial coverage, actual history duration, absent selections
and inspections older than the plot. F10/S-F10 and the Process actions
button open the selected process menu. Right-clicking a tree row first
selects that captured row, then opens its menu.

`window` owns the Wayland transport, the fonts, collection worker and
optional control transport. It polls the latest collection handoff at most
once per 50 ms dispatch interval, independently of presentation callbacks;
one dirty flag coalesces paints and td-ui enforces buffer/frame bounds.
Failure to start collection leaves a usable diagnostic window. Closing
drops the worker without joining a stalled read. The optional local endpoint
is enabled only by `--control-socket ABSOLUTE-PATH`, using td-ui's existing
private-socket, bounded-worker and driven protocol contracts. It exposes
state, shared key/pointer/wheel input, composition and four semantic actions
(live, interval, search, quit). Process controls use ordinary shared input
and the same required confirmation. When enabled, the same-UID endpoint
can navigate and confirm process actions; it grants its caller the UI's
ordinary signal authority. Remote
resize/tick injection is refused. Transport failure disables the optional
endpoint; a remote quit allows a bounded reply-drain interval. Transport and
surface buffers retain td-ui's separate ceilings.

`--preview [WIDTHxHEIGHT]` emits a PPM from two actual observations.
`--help` and `--font-license` require no display. C-l returns to
Live, C-i cycles cadence, C-a outside search clears the process
plot filter, and C-q closes; graph PageUp/PageDown scrolls cards,
C-Tab selects another visible graph and arrows inspect times/series.
Network/Disk add a device-list stop to the Tab focus cycle; Space
toggles membership. Escape closes the ranked contributors before
returning from process details or changing focus. Return and double-click
open process details; F10 remains the explicit process-actions shortcut.

The native fixture uses the repository trusted-root test wrapper so the
private endpoint keeps its ordinary ancestor-ownership checks inside the
check host. The native process fixture uses an explicitly built
td-compositor, validates input receipts and correlates capture with
client/commit/output counters. It drives a graph through ranked
contributors into the persistent tree, proves search and tab retention,
and checks continuing collection on another workspace. Its F1 case finds
the key list's title bar painted in the selection's colour after F1 on the
seat, the state's tab, focus, query, live, actions and detail unchanged by
Tab while it is open and by the click on a tab that closes it, and, opened
again, after Escape the state's frame again with Tab moving the focus. Its
Help case selects the first row, opens the list with a click on Help,
holds Down through the 600 ms repeat delay while the list scrolls, closes
it with a click, and finds the selection unmoved after the repeats a live
repeat would have sent, the rest of the state unchanged, and Down then
reaching the state. Unit tests pin Help's `ShowKeys` with the state
unchanged, the captions fitting their buttons at 800 pixels, `keys::check` over every focus, an open menu and a preparing
request, and the control socket answering a click on Help as ignored with
no effect; a unit test pins the sections' order for each focus, an open
menu and a preparing request, and the derived rows equal
`control::BINDINGS`, `confirmations::KEYS` and the results' rows.
td-compositor currently completes hidden-client callbacks, so that case
bounds updates rather than assuming callbacks stop. The separately opt-in
(ignored) Weston fixture runs the `weston` on `PATH`, failing by name
when there is none, scopes protocol evidence to the client that set our
app ID, and checks configure, repeated attachments, frame callbacks,
buffer releases, navigation, continuing observations and clean remote
quit. The host smoke passed with Guix Weston 10.0.2 on x86-64
Linux 7.0.14. These are host compatibility observations, not td
target-image evidence.

## Implemented process controls

`actions` carries the closed named-signal enum, explicit scope and request
revision. `action_plan` validates bounded status/PID-view evidence and
builds iterative deterministic membership. `action_linux` owns fresh
procfs reads, retained directories and per-member results; `signal_sys`
is the sole raw boundary. Preparation never sends a signal. The worker
retains all captured directories until confirmation or cancellation, and
pre-reserves the entire delivery report before exposing a confirmation.

`action_worker` has one thread and one bounded command/reply slot. Request
revisions increase without reuse. Confirmation requires the matching
prepared reply to have been consumed, and consumes the retained preparation
once. A cancellation invalidates queued or in-flight intent and is checked
between target sends; completed sends remain in the report. No I/O holds
the handoff mutex. A stalled read cannot create replacement workers, and
closing invalidates authority without joining that read.

`action_ui` supplies data to shared td-ui submenus and confirmations. It
charges their owned capacities and wrapped-line storage before growth.
Pending menus and requests pause history admission. Physical focus loss,
geometry changes and Escape cancel pending authority and remaining sends,
even after confirmation; already sent signals remain in the result report.
A same-size configure preserves the request. Pointer leave alone does not
cancel keyboard focus. Confirm does not overlap the pointer position that
opened the request. A completed report retains its details and per-member
results if a small window or memory pressure prevents displaying it;
Return retries, resize reflows it, and Escape explicitly closes it. Budget
recovery evicts at most one old unpinned snapshot per tick, shared with the
visible-view recovery policy, while preserving newest and inspected data.

Owned-child kernel tests exercise STOP/CONT/TERM/KILL, stale descriptors,
key mismatch, self protection and cancelled delivery. A captured subtree
excludes a child created after preparation, includes it in a later fresh
request, and reports a captured member that exits before delivery alongside
successful sends. Worker tests cover duplicate/stale confirmation, bounded
cancellation during a stalled preparation and nonblocking close. Shared
widget tests cover default Cancel, all 256 detail rows, explicit submenu
scope, repeated input, resize cancellation, opener overlap and retained
partial results at the byte ceiling. Actual td-compositor routed keys and
correlated captures exercise confirmations against an owned child; Guix
Weston 10.0.2 also passes owned-child stop/resume through the same dispatcher.
These are host tests and do not claim td image delivery.

## Validation and delivery

The implementation must demonstrate:

- Parser/rate fixtures for malformed names, truncated files, overflow,
  unavailable fields, PID reuse, parent loss, cycles, counter reset, hotplug,
  namespace scope, CPU normalization and shared-RSS overcounting.
- Explicit-clock history tests for gaps, eviction, pinned inspection,
  changing contributor sets, historical exits, and a stable selection
  through refresh, sibling sorting, search and graph-tab changes.
- Shared td-ui draw-stream, pixel and interaction oracles for submenus,
  charts, split geometry, nonclosable tabs and the tree table, including
  clipping, keyboard equivalents, disabled entries and focus loss.
- Kernel process tests using only owned children: stop/continue, graceful
  exit, force kill, stale descriptors, denied or unsupported operations,
  subtree churn, partial success and all-or-refuse preparation. Model
  fixtures supplement kernel tests for deterministic PID reuse; no tests
  signal processes found by command-name matching.
- A native td-compositor process test of the actual window, graph-to-tree
  selection and menu actions against owned fixtures, with captured pixels.
  A host Wayland smoke test on Guix and a mainstream compositor such as
  Weston must exercise startup, resize, keyboard/pointer navigation, live
  collection and owned-child controls. Record versions and actual results;
  a fake server alone does not establish host compatibility.
- Budget and churn tests showing responsive input and bounded retention,
  plus measured collector CPU/memory overhead at idle and under a large
  synthetic process population. No unmeasured performance claim.

Completed delivery increments:

1. This design and the td-ui extension contract. Documentation only.
2. Shared td-ui widgets, each with oracles and existing consumer regressions:
   menus with submenus (implemented, including the atomic editor migration),
   confirmation dialogs and nonclosable resource tabs (implemented). No
   task-manager-local fork.
3. Shared charts, split pane and tree table (implemented), each in a
   self-contained tested landing. Reuse the existing text entry and list
   primitives.
4. Standalone crate with bounded collection, metric model and retained
   history fixtures, committed lock and automatically discovered gate
   (implemented). The read-only `--sample` command exercises this backend;
   it is not the graphical version-1 deliverable.
5. Live Wayland window with all five tabs, process tree and linked CPU/RSS
   history (implemented); native compositor and Guix/Weston smoke evidence.
6. Descriptor-bound process and subtree controls, reviewed unsafe surface,
   kernel tests and real menu interaction (implemented), completing the
   standalone v1.
7. td recipe and image/launcher integration with declared sibling trees,
   target debug/profile policy, runtime visibility and launch authority
   reviewed against APPLICATIONS.md and td-compositor/DESIGN.md
   (implemented). The source-built output passed the read-only deployment
   VM fixture described below.

Standalone support and td image delivery are both required outcomes. Image
integration must give the ordinary desktop identity the intended monitoring
view; it must not place this system tool in an application PID namespace
and claim it can see the full system, nor grant extra signal authority.

The host-only td-authd task-manager VM fixture exercises the real target
programs and optionally the read-only deployment EROFS. It checks the
fixed launch request, exact human credentials, zero capabilities, outer
PID view, session membership and null standard descriptors, then drives
live repaint and default-Cancel/confirmed suspend/resume through real
compositor input against a child owned by its driver. This fixture is not
a runtime application interface or an elevation path.

The fixture passes under td-vmm on KVM without the deployment image.
The read-only EROFS path is verified only under QEMU 10.2.1 TCG, where
the final source-built deployment passed it with Linux 7.1.4: all five
tested programs resolved through the read-only image links; the
task-manager runtime and readable debug companion were listed in the
image profiler index. Captures advanced with live updates,
default Cancel left the owned child running, and confirmed STOP/CONT
changed its actual kernel state. Host verdict checks required both the
task-manager and EROFS evidence before accepting PASS. Independent reviews
and the full `ready` gate passed for each implementation increment.

Collector overhead was measured on the Guix Linux 7.0.14 x86-64 host using
the actual static target executable built with source-built Rust 1.96.0.
Ten `--sample` observations at 0.5-second intervals took 4.797 s with
705-706 visible processes, using 0.050 s user plus 0.243 s system CPU;
with 512 additional owned sleeping children (1,218 visible), they took
4.954 s and 0.064 s user plus 0.389 s system CPU. Retained model peaks
were 5,839,762 and 6,739,490 bytes. Linux wait4 process-lifecycle peak RSS
was 13,392 and 13,520 KiB, including startup. The host was concurrently
building other work: these are collector/retention observations for an
idle added workload, not isolated-system or graphical-render benchmarks.
Only recorded Child handles were used to terminate the synthetic children.
