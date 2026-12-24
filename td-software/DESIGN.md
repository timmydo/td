# td-software

td-software is a td-ui program and the only place a session owner
installs, updates and removes applications. Starting an application that
is not installed never fetches it: the compositor's launcher shows what
td-software installed, gaining an entry after an install and losing it
after a removal.

## 1. What "installed" means

Every application the machine can run is declared by the deployment.
Applications differ only in where their bytes come from:

| kind | example | declaration | bytes |
|---|---|---|---|
| image-shipped, source-built | mail, news | recipe, in the image | `/td/store`, in `root.erofs` (`applications/packages.md#where-packages-live`) |
| Flathub | Firefox | `FLATHUB_SOURCES` row and spec, in the image | the application in the account's `.td/flathub/` cache, its runtime in the runtime store `/var/lib/td/runtimes/<name>/` (`applications/updates.md#flathub-applications`) |

These are fixed by the deployment:

- the registry `/etc/td-applications.tsv` and the launcher table
  `/etc/td-launcher.tsv` (`applications/architecture.md#the-launcher`,
  "Launcher integration");
- the workload account ledger `/var/lib/td/accounts.tsv`, whose carried
  rows give Firefox 65536, mail 65537, news 65538, web 65540 and pdf 65541 (and a
  retained install keeps Claude's 65539)
  (`applications/privilege-separation.md`; td-authd/DESIGN.md, "Workload
  account ledger"); rows are never removed, and the one added at run
  time is a Flathub application's, by its first install;
- the accounts, cgroups and runtimes that firstboot prepares at sysinit
  (td-authd/DESIGN.md, "Application runtime preparation" and
  "Application state preparation");
- the specs, policies and the ledger of reservations, which never reuses
  a UID.

A Flathub application is installed when its
account's cache has a `current` generation. Install, update and remove
change only that cache, which the account owns, and the runtime store
of the runtime it declares, which the runtime account owns and which
also holds runtimes installed explicitly for workspaces (td-authd/DESIGN.md,
"Application cache operation"). The registry and
principal table still list every declaration the image ships, so the set
an owner can install is the reviewed set in git. It changes through `td
update` and `td upgrade`, as principle 6 and `applications/updates.md`
say. Image-shipped source-built applications are always installed.
td-software lists them but cannot remove them, because their bytes are
part of the deployment.

As a result there is no mutable registry and no new elevation
operation. The only new mutable things are which of the image's
declarations currently have a payload, from which §5 derives the
launcher, and the account a Flathub application's first install
allocates in the ledger, which its removal keeps, so a reinstall runs as
the same account and finds its state (td-authd/DESIGN.md, "Workload
account ledger").

## 2. Non-goals

These stay out because principle 5,
`applications/packages.md#deliberately-not-built` and
`applications/no-server.md` refuse them:

- No application repository, catalogue server, mirror or index that td
  hosts.
  td-software does not browse Flathub and does not take arbitrary refs.
- No authority of its own. It never runs a payload, never writes a cache
  or table, and never runs an upstream `Exec=` line.
- No package tier for store-shipped applications, which is
  `applications/updates.md#system-updates-and-the-applications-inside-them`'s
  deferred column.

## 3. Trust boundaries

**Process.** td-software runs as the human, UID 1000, like td-taskmgr or
td-dua. Fixed private request `22`, beside `07` to `0c`, starts it
(td-authd/DESIGN.md, "Fixed program launch prerequisite"). It gets no
root credentials, no capability and no authority channel
(`applications/privilege-separation.md`).

**Who writes the cache.** Only td-app, running as the application's
account, writes the cache. One fixed root operation, modelled on
`application-start`, runs it (td-authd/DESIGN.md, "Application cache
operation"):

```text
application-cache OWNER APP install|update|remove|delete-data|status
```

Root selects the account from the immutable registry and the ledger, as
`check-launch-application` does, allocating a Flathub application's
ledger row on its first install, and runs `/bin/td-app VERB APP` with
the same credential drop. `install` and `update` both run `td-app update
APP --force`. Root answers `status` for an application the image ships
itself, as `kind=image`, and refuses the other verbs for it. No caller
supplies an executable, UID, path or ref. A request waits behind a running
check of the same application and is bounded only while the operation
lives, so one request per application is sent at a time and none is killed
early.

**How a request arrives.** td-software sends `install NAME`, `update
NAME`, `remove NAME`, `delete-data NAME`, `status NAME` and `launch NAME`
on the compositor control socket, which admits only exact human kernel
credentials (td-compositor/DESIGN.md §15, "Access control" and
"Application requests"). The compositor forwards all but `launch` over its
pinned private channel as request `24`, a verb byte and the name. Root
validates the name against the image's registry and runs
`application-cache` for it as a process of its own: at most one operation
per name, and only on its own read of the name's status, ended in the last
30 seconds, that shows no other writer or failed. It answers at once: `86`
for a started operation, or for a status the operation running, the last
one's outcome and refusal, and the last record root read, read again at
most every two seconds or once an operation ends (td-authd/DESIGN.md,
"Application requests").

`launch` stays the compositor's: it does what the card's application entry
does, by name, and never starts an application root says is not installed.
There is no public launch listener (`applications/privilege-separation.md`).

**Consent.** None of these requests is elevation.
`applications/updates.md#flathub-applications`'s argument still holds:
running the application's own account to write its own cache grants the
human nothing new. Remove deletes only what a reinstall can
fetch again, and keeps `/var/lib/td/applications/APP_UID` state (§4.2).
Delete data deletes only state the application's own account wrote under
its own home. No td-software operation takes the secure path: each
changes only what one application account owns, never the human's files,
a system location or another application.

The cost is that any human-UID program can reach the control socket. Such
a program could remove Firefox's payload, start a large download, or
delete an application's state, which cannot be undone. It could not
reach the human's files, an admission rule, a system location or
another account. td-software asks for Remove and Delete data with td-ui's
confirmation dialog; that dialog protects against a slip, not against a
hostile program running as the human, which the repository user accepted
in exchange for no secure prompt.

**Status.** The human cannot read the cache: each application home is
mode 0700 and owned by its account, and so is the cache
(`applications/updates.md#flathub-applications`). Root runs the read-only
`td-app status APP` through the operation above and relays its bounded
typed answer, which td-software treats as untrusted data:

- the kind;
- `current` and `previous`, with refs, commits or versions, timestamps
  and deploy sizes;
- `checked`;
- the last refusal;
- progress: the stage, objects done out of those known so far and of the
  object bound, and bytes out of the transfer bound, since OSTree names no
  total before the trees are read.

`status` never waits for or holds the cache lock. It reports progress only
while a shared try-lock, released at once, finds a writer holding it, so a
record a killed check left never reads as running. The record's exact shape
is `applications/updates.md#flathub-applications`'s.

## 4. Behaviour

### 4.1 Launch without a fetch

A launch never fetches and never runs `td-app update`; an application
updates only when the owner asks in td-software (§4.2), which shows when
each was last checked.

"Installed" is the cache's `current` link, which td-jail reads itself
(`installed` in `td-jail/src/flathub.rs`), as td-software's status does.
`td-app ready` answers a serving generation or `absent`. A generation stops
serving when the system's policy or the runtime store's `current` changed,
since an application follows its runtime's `current`
(`applications/updates.md#flathub-applications`). On `absent`:

- with no `current`, td-jail refuses with exactly `NAME is not installed;
  install it in td-software`;
- with one, it runs `/bin/td-app revalidate NAME` as the account, with only
  `HOME`. That reruns rule 5 over the deploy trees already present, fetches
  nothing, and td-jail holds the generation that answers. When it answers
  `absent` too, td-jail refuses with exactly `NAME did not revalidate
  offline against this system and its runtime; update it in td-software`
  (or the not-installed refusal, should `current` have gone meanwhile).

With no runtime installed `revalidate` answers `absent`, so a machine whose
cache held Firefox's runtime before the runtime store refuses Firefox until
its owner updates it, which installs the runtime.

The refusal is td-jail's failed exit, so the unit fails, td-svc's backoff
holds a repeat, and the bar's launch reads `FAILED TO START`. The card lists
only installed applications and the control socket's `launch` refuses one
root says is not installed with the same first text (td-compositor/DESIGN.md
§15), so a person meets the refusal there first.

`revalidate` never waits behind an update: it takes the cache lock only
when no writer that fetches or removes holds it, and otherwise answers
`busy`, which td-jail refuses with exactly `an update of NAME is running;
launch it when it finishes`. A launch during an update therefore runs the
generation `ready` answers while it still serves, and refuses only once it
stopped serving: when the update's runtime half moved the runtime store's
`current` and its application half has not yet published. It waits only
behind another launch's revalidation, which fetches nothing, for up to two
minutes.

### 4.2 Install, update and remove

- **Install** runs `td-app runtime update RUNTIME --force` as the
  runtime account, then `td-app update APP --force` on an account with
  no `current`. Every admission rule of
  `applications/updates.md#flathub-applications` applies unchanged,
  including the feed transport under the autotest token. The runtime's
  separately polled status supplies progress during this first step.
- **Update** is the same command on an installed account, and the only
  way an installed application updates: `td-app update NAME --force` is
  the one update form. td-software offers "Check now" per application and
  shows `checked`; it schedules nothing in the background.
- For Firefox, **Install** and **Check now** also check GL.default as
  the runtime account after the Platform and Firefox succeed, on every
  machine. During this step the operation stays active without a
  separate driver progress record or catalog entry. A driver failure
  appears in the existing operation error with a reminder to retry
  through Check now. Firefox remains installed and the launcher follows
  its `current` as usual. Removing Firefox or the Platform keeps the
  driver store. Launch still fetches nothing.
- **Remove** clears `current` and `previous`,
  and collects every generation, deploy and object graph that no launch
  holds. Held generations follow
  `applications/updates.md#flathub-applications`'s lease: they outlive
  their last launch until the store's next write collects them, a later
  update, revalidation or removal. Removing an application keeps its
  shared runtime; that is removed explicitly from its runtime entry.

  It keeps `admitted`, so a reinstall cannot admit a commit older than
  one already admitted. It also keeps the jail state under
  `/var/lib/td/applications/APP_UID/.td/app/NAME`, so a reinstall
  finds the profile again.
- **Delete data** is a separate action on a removed application that
  deletes that jail state, run as the application's account. It cannot
  be undone; td-software confirms it with td-ui's dialog and it takes no
  secure path (§3). It refuses while an instance of the application
  runs. td-app knows that from
  `applications/updates.md#flathub-applications`'s lease: every launch
  holds its generation's selection, so once `remove` has run and a
  collection under the cache lock leaves a generation, an instance runs.
  It also refuses while `current` or `previous` exists.

### Runtimes and download progress

The window takes ownership of the allowance used to assemble its runtime
catalog. Catalog strings, list growth, progress text, detail lines,
owned action lists and confirmation text share that allowance. Checking an
action, laying out the button strip and hit testing use fixed storage. The registry's Unicode lowercase sort keys
remain part of its recorded allocation debt.
A refused catalog append preserves the receiving list. A refused detail
line discards the incomplete presentation. A refused runtime removal
confirmation leaves the selection in place and queues no operation.
The rest of the window retains its recorded allocation debt.

The list includes every compiled `FLATHUB_RUNTIMES` declaration as a
`Runtime: NAME` entry, even when no application names it. A runtime uses
the same status and operation requests with its reserved td name; root
selects the runtime operation and the UI parses `kind=runtime` separately
from application records. The runtime shows its exact ref, current and
previous commits, size and check time, and the command to select it in
td-sandbox. Its actions are Install, Check now and Remove. It has no
Launch, Delete data or folder grants. Remove asks first and explains that
future sandbox launches need a reinstall; root refuses while an installed
application needs the runtime. Running sessions retain their generation.

Runtimes are retained until explicitly removed, including those Firefox
installed. No application removal discards a runtime a workspace may need.
Installing or updating a runtime grants no new authority to the human;
only td-app running as the runtime account writes its store, under the
same admission rules as the runtime half of a Firefox install.

During an application's install or update, its runtime is polled at the
active interval as well. Its details show the application's current writer
when present, otherwise the runtime's current writer, with the runtime
name. A failed read clears that entry's progress; an older record is never
shown as a live download. Status polls do not block a download. Mutations
of a runtime and every application naming it are serialized by root's
request dispatcher; status reads remain independent. The catalog and
runtime names are immutable deployment declarations, never arbitrary refs.

### 4.3 Folders it can reach

`f` on a Flathub application opens its folders panel in place of the
details: the directories of the human's its account is granted, as
root's grant table holds them (WORKLOADS.md, "Grants"), read with the
control socket's `grants application NAME`. Share read-only (`r`) and
Share writable (`w`) take a folder typed below the home in a td-ui text
field (a leading `~/` is dropped; Tab switches the access) and send
`grant application NAME ro|rw PATH`; Stop sharing (`x`) sends `revoke
application NAME PATH` for the selected row. Each answer, `added`,
`changed`, `unchanged` or `revoked`, or root's refusal by its reason,
shows in the status row, and the panel reads the listing again after
every change whatever the answer said, so it shows what root holds. One
request is out at a time. A change applies from the application's next
launch: a running window keeps what it was launched with. Only a
Flathub application has the panel. Root admits a grant for any
application with an account of its own (td-authd/DESIGN.md, "Grant
requests"), so image-shipped mail, news and td-web take grants through
`td-ctl` alone. Mail and news retain human-editable configuration through
their own exact configuration-directory grants.

td-software writes no table here either: root's writer validates and
writes, and td-software reads the answers as untrusted bounded text (a
listing at most 40 KiB and 32 rows, each path shown with control and
reordering characters as `?`). As with Remove, any program running as
the human can make the same requests on the control socket; a grant
needs the human's credentials, not secure attention, because it
delegates only the human's own authority over the human's own files
(td-login/THREAT-MODEL.md).

## 5. A launcher that follows installs

**The source is immutable; the selection is root's.** The compositor
reads the builder-authenticated `/etc/td-launcher.tsv` once at startup,
before it connects to root or opens a device; a missing or malformed table
ends the start. Each row holds an application's name, display name, search
terms and the app id its windows announce: the manifest's alias, or for an
application without one its entry's file name, which a td-ui program gives
its window (`applications/architecture.md#the-launcher`).

Which of those names are installed is request `23`'s answer
(td-authd/DESIGN.md, "Application requests"): a row for each of the
registry's Flathub declarations, with whether its last status read found
`current` and whether that may change soon. Root derives it from each
account's cache, never from anything td-software says, and follows it
through `24`'s own per-name entries, so the set costs no more reads than a
status. Root follows 16 names and a test holds the declarations to 8; a
registry with more answers no set. A name the answer leaves out is one the
image ships, which is always installed. A name outside the table, or a
malformed answer, fails the generation. No mutable file holds the
selection: the caches are the record.

The compositor asks when it connects, each time the card opens and when an
operation has started, then each second while a row may change. Before
root's first answer the card shows no table application.

**The card** (td-compositor/DESIGN.md, the launcher) shows:

- fixed entries first: the terminal, td-software, the desktop programs and
  close;
- then the installed applications by display name, in a window of at most
  eleven rows that scrolls with the selection over all of them;
  `the_window_fits_and_every_entry_is_reachable` holds it for a table of
  256;
- for a query that matches nothing else but an application root says is not
  installed, one row, `INSTALL` and its uppercase display name, which opens
  td-software at that entry with request `22 NAME`.

Activating an application's entry raises a mapped toplevel with its row's
app id or starts its unit with `0d NAME`. Root starts or reads the unit of
that name only when its registry holds it (`ff 04` otherwise), with at most
one start per unit and 16 in all in flight; a recipe test holds that the
image names every application's unit after it. The card offers no update.

## 6. The program and its proof

### 6.1 The window

`td-software/` is a td-ui window over the `no_std` td-software-model,
which parses the registry, launcher, grants and status replies using
td-app's shared record (`engine/src/flathub_app.rs`), tracks status
requests, measures transfer rates and derives standing, actions and
confirmation identity. The window reads the image's registry and launcher
table (each at most the builder's 1 MiB) and lists every application: the
Flathub declarations first, then those the image ships, which show as built
in with no action and whose status it never asks.

A Flathub application shows its standing (reading, not installed,
installed, or installed but needing a check after a system update); then
what is changing (a status it cannot read now, a writer's progress, root's
operation and the last one's outcome); then the current version's commits,
dates and sizes, the previous version kept, when it was last checked and
the last refusal.

Progress names the stage and the runtime or application being fetched,
downloaded bytes and completed objects of those discovered so far, elapsed
stage time and the observed rate between changed samples. Totals remain
unknown; safety ceilings are not presented as totals. After five seconds
without a changed sample the rate reads waiting for progress. A new stage,
part or decreased counter resets measurement; a failed or older record
clears it.

The buttons are:

- for an application not installed, Install, with Delete data once a check
  has run or been refused and no previous version is kept;
- for an installed one, Launch, Check now and Remove;
- Remove alone when every read root made in this window failed, which a
  damaged download can cause.

A failed read keeps the last record root read and its buttons, but not a
writer's progress: a writer killed mid-download can be what left the cache
unreadable, and Remove must not wait on it. While something writes the
cache, or root's record predates the operation that just ended, only Launch
stays on, and not during a removal. Remove and Delete data ask first in
td-ui's confirmation dialog, which a change to the application's state
closes at once, unanswered; nothing else asks. Return launches or installs,
and every button has a key (F1 lists them).

`--select APP`, a name in the registry grammar, opens with that application
selected when the registry lists it, or at the first entry when it does
not. It grants nothing.

### 6.2 Requests and polling

Each request is one control-socket conversation (`$TD_CONTROL_SOCKET`) on
a worker thread, its answer bounded to seven seconds and 8 KiB once
connected. The window asks a status every second while something writes, an
operation is asked for, or root's record is unread, older or failed; every
15 seconds otherwise (60 if root says the image ships it after all); and
five seconds after a failure, which the list and details then show.

An `error` says root did not act on a request. An `unavailable`, or a
conversation cut after the request was sent, may have reached root, so the
next status decides whether the operation ran, ended or never started, and
how each operation ended is reported from `last=`. Root's refusals (§3)
reach the status row as text.

### 6.3 Starting it

The image ships the static binary at `/bin/td-software` (recipes
`td-software` and `td-software-test`). The card's SOFTWARE entry, in
authority mode, sends td-authd's request `22`, which starts it as the human
from `/` with only `WAYLAND_DISPLAY` and `TD_CONTROL_SOCKET` added to
td-login's environment (td-authd/DESIGN.md, "Fixed program launch
prerequisite").

A window application has no `/bin` name: td-jail refuses a by-name launch
under any UID but the application's own account
(`applications/architecture.md#the-launcher`), and the image's shape check
refuses such an entry.

### 6.4 The install oracle

Under the autotest token the `firefox-fetch` unit runs `/bin/td-authd
application-cache 1000 firefox install` as a root oneshot, bounded at 900
seconds, so the oracles install through the operation that ships.

The `software-evidence` stage follows it and precedes Firefox, bounded at
120 seconds. As the human it sends the control socket's `install firefox`,
the verb td-software's Install and Check now send, which the compositor
forwards as `24` and root runs as `application-cache`. It then polls
`status firefox` until root reports `last=install ok` with a record read
after it that names a `current` generation, and prints
`TD-SOFTWARE-INSTALL-OK`, which every system boot oracle requires. It also
requires a current generation in the runtime store and an application cache
that holds deploys of its application alone. It drives the control-socket
verbs, not td-software's window.

## 7. Decisions

The repository user settled the open questions:

1. **Fresh installs.** Nothing is installed by default and nothing
   fetches during installation or boot, as
   `applications/updates.md#flathub-applications` says. td-software
   lists Firefox first with Install, so the first download is one the
   owner asked for and can watch.
2. **Removal and state.** Remove keeps the jail state by default; a
   separate "Delete data" action deletes it (§4.2).
3. **Confirmation.** No td-software operation takes the secure path.
   td-ui's confirmation dialog guards Remove and Delete data (§3).
4. **Updates.** Only from td-software: no launch checks and no background
   timer does.
5. **Stale after a system update.** Offline revalidation at launch (§4.1);
   a failure sends the owner to td-software.
6. **Status transport.** Root relays `td-app status` (§3); no status
   file is provisioned.
7. **Applications in the image.** td-software shows mail and news as
   built in and offers no hiding.
   `applications/packages.md#activation-and-state`'s hide list can
   follow later.
