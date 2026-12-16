# td-software

**Status: implemented.** §6's four increments have landed, the
cutover last, and this document is normative like any routed design
document (`AGENTS.md` routes here). Each *As built* note records how
the code realises the section it follows, and where a note and the text
before it differ, the note describes the code. Sections that still say
*proposal* or *would* describe the design as it was reviewed; the notes
beside them are what was built. One item stays outside it:
`applications/packages.md#activation-and-state`'s hide list (§7). The
other it left out, removing the `/bin/<app>` links, has landed
separately (§6, last paragraphs).

td-software is a td-ui program and the only place a session owner
installs, updates and removes applications. The repository user
decided that install-on-demand goes away: starting an application that
is not installed never fetches it. The compositor's launcher shows what
td-software installed, gaining an entry after an install and losing it
after a removal.

Three problems prompted it:

- Firefox's first launch spent minutes downloading from Flathub with
  nothing on screen. Per `applications/updates.md#flathub-applications`
  as it then stood, td-jail waited for `td-app update` when no
  generation served the declaration, and the card's request `0d` is
  answered at once (`84`).
- Claude Code is being removed from td entirely, in a separate change,
  so td-software offers it in no form.
- A jailed application that cannot be started from a terminal should not
  have a `/bin/<app>` entry. None has one now (§6).

## 1. What "installed" means

**Today.** `applications/architecture.md` says there is no application-manager
binary, and `applications/packages.md#activation-and-state` says "there
is no install". Every application the machine can run is fixed by the
deployment. Applications differ only in where their bytes come from:

| kind | example | declaration | bytes |
|---|---|---|---|
| image-shipped, source-built | mail, news | recipe, in the image | `/td/store`, in `root.erofs` (`applications/packages.md#where-packages-live`) |
| Flathub | Firefox | `FLATHUB_SOURCES` row and spec, in the image | the application in the account's `.td/flathub/` cache, its runtime in the runtime store `/var/lib/td/runtimes/<name>/` (`applications/updates.md#flathub-applications`) |

The Claude release stream
(`applications/updates.md#flathub-applications`) is the third kind
today; its removal from td takes it out of scope here.

These are fixed by the deployment, and this proposal keeps them fixed:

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

**Proposed.** A Flathub application is installed when its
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

**Who writes the cache.** The cache is still written only by td-app,
running as the application's account. Root started it the way it
started `firefox-update`: a oneshot that ran `td-app update NAME
--force` as `tda65536` (`applications/updates.md#flathub-applications`).
The design replaced the per-application units with one fixed root
operation, modelled on `application-start`:

```text
application-cache OWNER APP install|update|remove|delete-data|status
```

Root selects the account from the immutable registry and the ledger, as
`check-launch-application` does, allocating a Flathub application's
ledger row on its first install, and runs `/bin/td-app VERB APP` with
the same credential drop. No caller supplies an executable, UID, path or
ref.

*As built (increment 1):* td-authd/DESIGN.md, "Application cache
operation". `install` and `update` both run `td-app update APP
--force`; root answers `status` for mail and news itself, as
`kind=image`, and refuses the other verbs for them. A request waits
behind a running check of the same application and is bounded only
while the operation lives, so the forwarding increment sends one
request per application at a time and never kills one early.

**How a request arrives.** td-software sends `install NAME`, `update
NAME`, `remove NAME`, `delete-data NAME`, `status NAME` and `launch NAME`
on the compositor
control socket. That socket admits only exact human kernel credentials
(td-compositor/DESIGN.md §15, "Access control"), and
`applications/updates.md#relaunching-a-shipped-application` (2) already
plans to expose launches there. The compositor forwards each request
over its pinned private channel. Root validates the name against the
image's registry.

This keeps `applications/privilege-separation.md`'s "no public launch
listener". It also generalizes `0d` from one fixed name to a validated
one; `0e`, the update unit's, is retired with it (§6, increment 4).

*As built (increment 2, the request path):* td-compositor/DESIGN.md §15,
"Application requests", and td-authd/DESIGN.md, "Application requests".
The control socket takes the six verbs above; the compositor forwards
`status`, `install`, `update`, `remove` and `delete-data` as private
request `24`, a verb byte and the name, and root runs `application-cache`
for it as a process of its own, at most one operation per name and
only on its own read of the name's status, ended in the last 30
seconds, that shows no other writer or failed, and answers at once:
`86` for a started operation, or for a status the operation running,
the last one's outcome and refusal, and the last record root read, read
again at most every two seconds or once an operation ends. `launch`
stays the compositor's: it does what the card's application entry does,
for a launcher table application by name since the third increment, and
since the cutover never starts one root says is not installed.

**Consent.** None of these requests is elevation.
`applications/updates.md#flathub-applications`'s argument still holds:
running the application's own account to write its own cache grants the
human nothing new. Install and update do exactly what a first launch and
the forced check did before. Remove deletes only what a reinstall can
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
(`applications/updates.md#flathub-applications`). A new read-only
`td-app status APP` verb would take no lock, as `ready` takes none. Root
would run it through the operation above and relay its bounded typed
answer. The answer gives:

- the kind;
- `current` and `previous`, with refs, commits or versions, timestamps
  and deploy sizes;
- `checked`;
- the last refusal;
- progress: the stage, plus bytes and objects done out of their bounds.

td-app prints no progress today, only final lines. A running check would
write a bounded progress record under the cache's `.work/`, and `status`
would read it. td-software polls status while an install runs, and
treats whatever comes back as untrusted, bounded data.

*As built (increment 1):* `status` never waits for or holds the lock; it
reports progress only while a shared try-lock, released at once, finds a
writer holding it, so a record a killed check left never reads as
running. "Out of their bounds" is the graph's objects done out of those
known so far and of the object bound, and its bytes out of the transfer
bound: OSTree names no total before the trees are read. The record's
exact shape is `applications/updates.md#flathub-applications`'s.

## 4. Behaviour

### 4.1 Launch without a fetch

`td-app ready` keeps answering a serving generation or `absent`. The
change is in td-jail: on `absent` it stops waiting for `td-app update`.
Instead it refuses with a named diagnostic: "NAME is not installed;
install it in td-software". td-jail also stops starting the unwaited
daily check beside a launch: a launch never touches the network, and an
application updates only when the owner asks in td-software (§4.2),
which shows when each was last checked.

There is a case to design. After a system update, `ready` also answers
`absent` for a generation that no longer serves because the declaration
or policy changed (`checks=`,
`applications/updates.md#flathub-applications`). That application is
still installed. Proposal: `status` reports it as installed but stale.
The launch then runs an offline revalidation, which reruns rule 5 over
the deploy trees already present and fetches nothing, and launches if
that passes. If it fails, the launch sends the person to td-software,
whose update fetches as before.

*As built (the cutover):* `td-jail/src/flathub.rs`. "Installed" is the
cache's `current` link, which td-jail reads itself (`installed`), as
td-software's status does. On `ready`'s `absent` with no `current`,
td-jail refuses with exactly `NAME is not installed; install it in
td-software`. With one, it runs `/bin/td-app revalidate NAME` as the
account, with only `HOME`, and holds the generation that answers; when
it answers `absent` too, td-jail refuses with exactly `NAME did not
revalidate offline against this system and its runtime; update it in
td-software` (or the not-installed refusal, should `current` have gone
meanwhile). A generation stops serving when the system's policy or the
runtime store's `current` changed, since an application follows its
runtime's `current` (`applications/updates.md#flathub-applications`);
with no runtime installed `revalidate` answers `absent`, so a machine
whose cache held Firefox's runtime before the runtime store refuses
Firefox until its owner updates it, which installs the runtime. It never
runs `td-app update`: the check beside a launch is gone. The refusal is
td-jail's failed exit, so the unit fails, td-svc's backoff holds a
repeat, and the bar's launch reads `FAILED TO START`; the card lists
only installed applications and the control socket's `launch` refuses
one root says is not installed with the same first text
(td-compositor/DESIGN.md §15), so a person meets the refusal there
first. `revalidate` never waits behind an update: it takes the cache
lock only when no writer that fetches or removes holds it, and otherwise
answers `busy`, which td-jail refuses with exactly `an update of NAME is
running; launch it when it finishes`. A launch during an update
therefore runs the generation `ready` answers while it still serves, as
before, and refuses only once it stopped serving: when the update's
runtime half moved the runtime store's `current` and its application
half has not yet published, which lasts as long as that half's download
and validation. It waits only behind another launch's revalidation,
which fetches nothing, for up to two minutes.

### 4.2 Install, update and remove

- **Install** runs `td-app runtime update RUNTIME --force` as the
  runtime account, then `td-app update APP --force` on an account with
  no `current`. Every admission rule of
  `applications/updates.md#flathub-applications` applies unchanged,
  including the feed transport under the autotest token. The runtime's
  separately polled status supplies progress during this first step.
- **Update** is the same command on an installed account, and the only
  way an installed application updates. It replaced the launcher's
  per-application UPDATE row and the daily check beside a launch, and
  with them td-app's 24-hour throttle and its unforced form: `td-app
  update NAME --force` is the one update form, and every one asks.
  td-software offers "Check now" per application and shows `checked`;
  it schedules nothing in the background.
- For Firefox, **Install** and **Check now** also check GL.default as
  the runtime account after the Platform and Firefox succeed, on every
  machine. During this step the operation stays active without a
  separate driver progress record or catalog entry. A driver failure
  appears in the existing operation error with a reminder to retry
  through Check now. Firefox remains installed and the launcher follows
  its `current` as usual. Removing Firefox or the Platform keeps the
  driver store. Launch still fetches nothing.
- **Remove** is a new td-app verb. It clears `current` and `previous`,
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
  runs. *As built:* td-app knows that from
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

**Before this design** (as built since, §6 increment 3). The card had
a terminal entry, one image-named application
(`--launcher-application`), that application's UPDATE row, six
desktop-program entries and close. That is exactly the ten entries the
card reserves, and `registry_entries_are_searchable_and_fit_the_card`
refuses overflow (td-compositor/DESIGN.md, the launcher). The compositor
reads no launcher table: "fully table-driven compositor discovery
remains later work" (`applications/architecture.md#the-launcher`,
"Launcher integration").

**The source stays immutable; the selection is root's.** The compositor
would read the builder-authenticated `/etc/td-launcher.tsv` for each
row's name, display name and search terms. It would ask root which of
those names are installed. That answer contains only names from that
table, and root derives it from each account's cache, never from
anything td-software says. Root computes it with `status` at session
start and again after every install, update or remove it performs (as
built, on demand from its status records: §6, increment 3). A
name outside the table, or a malformed answer, fails the generation, as
any malformed private-channel response does today. No mutable file
holds the selection: the caches are the record, so nothing can disagree
with them across a reboot.

**How the compositor learns of a change.** Every install and remove
reaches root through the compositor. The compositor therefore asks for
the installed set again when that request's handle retires, and at
startup. It needs no file watch and no event that root pushes. A change
made some other way, such as an oracle's install unit, shows up the next
time the compositor asks. The proposal is that it also asks each time
the launcher opens, which costs one bounded exchange.

**Matching windows.** Activating an entry raises a mapped surface whose
app id matches. Today the image passes that id as
`--application-app-id` for Firefox alone. Matching by table needs the
manifest's alias
(`applications/architecture.md#application-identity--short-names-not-reverse-dns`)
as a fourth launcher-table column, or a second immutable table built by
the same compiler (as built, the fourth column: §6, increment 3). Each
entry's start request then carries its name instead of being the
name-free `0d` (as built: §6, increment 3).

**The slot limit.** The launcher table admits up to 256 applications.
The proposal:

- The card keeps fixed entries: the terminal first, then td-software,
  the desktop programs (td-compositor/DESIGN.md, the launcher), and
  close.
- Installed applications follow, sorted by display name.
- The card shows a window of rows that scrolls with the selection.
- The existing filter narrows the list. The keyboard already walks
  matches the card did not draw.
- The UPDATE row goes away (as built: §6, increment 4).
- The test becomes "the window fits, and every entry is reachable by
  filter and selection", with a stated maximum row count.
- A search that matches only an application that is not installed shows
  one row, "Install NAME", which opens td-software at that entry.

## 6. Increments and migration

Principle 4 asks that a migration cut over completely and delete the old
mechanism in the same landing. Every increment below stays green on its
own, and install-on-demand is deleted only in the last one, so Firefox
can be installed at every commit.

1. **td-app.** Add the `status` verb, the progress record, the `remove`
   and `delete-data` verbs and offline revalidation. Add the root `application-cache`
   operation. Nothing that users see changes, and on-demand still
   works.
2. **td-software.** The program, its launch request and its card entry.
   It lists applications and their status, and can install, update,
   remove, delete data and launch through the control socket. It runs beside
   on-demand: both paths go through the same td-app admission into the
   same cache, so they cannot disagree.

   *As built (the program):* `td-software/` is a td-ui window, std plus
   td-alloc, td-civil, td-fs, td-ui and td-software-model. The `no_std`
   model parses the registry, launcher, grants and status replies using
   td-app's shared record from `engine/src/flathub_app.rs`. The model
   tracks status requests and refreshes, measures transfer rates from
   samples timed by the window, formats progress lines into the caller’s
   sink and derives standing, actions and
   confirmation identity from borrowed records. The window
   reads the image's registry and
   launcher table (bounded to the builder's 1 MiB each) and lists every
   application: the Flathub declarations first, then those the image
   ships, which show as built in with no action and whose status it
   never asks. For a Flathub one it shows the standing (reading, not
   installed, installed, or installed but needing a check after a
   system update); first what is changing (a status it cannot read now,
   a writer's progress, root's operation and the last one's outcome),
   then the current version's commits, dates and sizes, the previous
   version kept, when it was last checked and the last refusal.
   Progress names the stage and the runtime or application being fetched,
   downloaded bytes and completed objects of those discovered so far,
   elapsed stage time and the observed rate between changed status samples.
   Totals remain unknown; safety ceilings are not presented as totals.
   After five seconds without a changed sample the rate is replaced with
   waiting for progress. A new stage, part or decreased counter resets
   measurement; a failed or older record clears it.

   Its buttons are Install for one not installed, with Delete data once
   a check has run or been refused and no previous version is kept (a
   removed application), and Launch, Check now and Remove for an
   installed one; when every read root made in this window failed,
   which a damaged download can cause, Remove alone. A failed read
   keeps the last record root read and its buttons, but not a writer's
   progress: a writer killed mid-download can be what left the cache
   unreadable, and Remove must not wait on it.
   While something writes the cache, or root's record predates the
   operation that just ended, only Launch stays on, and not during a
   removal. Remove and Delete data ask first in td-ui's confirmation
   dialog, which a change to the application's state closes at once,
   unanswered; nothing else asks. Return launches or installs, and every
   button has a key (F1 lists them).

   Each request is one control-socket conversation
   (`$TD_CONTROL_SOCKET`) on a worker thread, its answer bounded to
   seven seconds and 8 KiB once connected. It asks a status every second
   while something writes, an operation is asked for, or root's record
   is unread, older or failed; every 15 seconds otherwise (60 if root
   says the image ships it after all); and five seconds after a
   failure, which the list and details then show. An `error` says root
   did not act on a request; an `unavailable`, or a conversation cut
   after the request was sent, may have reached root, so the next
   status decides whether the operation ran, ended or never started,
   and how each operation ended is reported from `last=`. Root's
   refusals (§3) reach the status row as text.

   *As built (the card entry):* the image ships the static binary at
   `/bin/td-software` (recipes `td-software` and `td-software-test`),
   and the card's SOFTWARE entry, in authority mode, sends td-authd's
   request `22`, which starts it as the human from `/` with only
   `WAYLAND_DISPLAY` and `TD_CONTROL_SOCKET` added to td-login's
   environment (td-authd/DESIGN.md). The card's UPDATE row stayed
   until the cutover (step 4) removed it with `0e`, so the card grew by
   one row.
3. **A table-driven card.** The compositor reads the immutable table,
   asks for the installed set and uses the scrolling window from §5.
   Starts carry a validated name. The image stops passing
   `--launcher-application`.

   *As built (the table and the installed set):* the launcher table's
   fourth column is the app id an application's windows announce: the
   manifest's alias, or for an application without one its entry's file
   name, which a td-ui program gives its window
   (`applications/architecture.md#the-launcher`). No second table was
   needed. Root answers the installed set as request `23`
   (td-authd/DESIGN.md, "Application requests"): a row for each of the
   registry's Flathub declarations, with whether its last status read
   found `current` and whether that may change soon, followed through
   `24`'s own per-name entries rather than a request of their own. So
   the set costs no more reads than a status, an operation on a name and
   the set never wait on each other, and the 16 names root follows bound
   it: td-software names only Flathub declarations too, and a test holds
   them to 8, so the two never fill what root follows; a registry with
   more answers no set. A name the answer leaves out is one the image
   ships, which is always installed, so an answer bounded by the
   compiled-in declarations still covers a table of 256.

   *As built (opening at an entry):* td-software takes `--select APP`, a
   name in the registry grammar, and opens with that application
   selected when its registry lists it, or at the first entry when it
   does not. The card's Install row is to ask for it as request `22`
   with the name (td-authd/DESIGN.md, "Fixed program launch
   prerequisite"), which root checks in the same grammar and passes on;
   a name selects td-software's entry and grants nothing.

   *As built (starts by name):* `0d` and `0f` carry the application's
   name, in the registry grammar, and root starts or reads the unit of
   that name only when its registry holds it (`ff 04` otherwise), with
   at most one start per unit and 16 in all in flight; the image names
   every application's unit after it, which a recipe test holds. `0e`
   stayed name-free, Firefox's update unit, until the cutover removed
   it, so §3's generalization covers `0d` alone.

   *As built (the card):* the compositor reads `/etc/td-launcher.tsv`
   at startup, before it connects to root or opens a device, a missing
   or malformed table ending the start, and asks
   `23` when it connects, each time the card opens and when an
   operation has started, then each second while a row may change
   (td-compositor/DESIGN.md, the launcher). The card's fixed entries
   come first in this section's order; installed applications follow
   by display name, a window of at most eleven rows scrolling with the
   selection over all of them, held for a table of 256 by
   `the_window_fits_and_every_entry_is_reachable`. A table
   application's entry raises a mapped toplevel with its row's app id
   or starts its unit with `0d NAME`; the bar's launch is per
   application, a launch of another taking its cell. A query matching
   nothing else but an application root says is not installed shows
   one row, `INSTALL` and its uppercase display name, which sends `22
   NAME`. The image stopped passing `--launcher-application`; the
   UPDATE row and `--update-application`, kept beside an installed
   Firefox until step 4, went in the cutover, as did control `launch`'s
   start of an application not installed. The Firefox oracle's
   readiness observer flags stand apart from the card. Before root's
   first answer the card shows no table application.
4. **Cutover, in one landing.**
   - td-jail stops fetching on `absent` and stops starting the check
     beside a launch (`check_beside`). td-app's 24-hour throttle and
     its unforced `update` form go with it; `checked` stays as the
     last-check time td-software shows.
   - The UPDATE row and `0e` go, as do the per-application update
     units.
   - Under the autotest token, `firefox-fetch` becomes a root
     `application-cache … install` run, so the oracles install
     through the path that ships.
   - One oracle installs through td-software's request path.
   - `applications/updates.md#flathub-applications` and the matching
     sections of td-authd/DESIGN.md and td-compositor/DESIGN.md are
     amended in the same landing.

   *As built (the cutover):* one commit. td-jail's launch is §4.1's
   note. `td-app update` has no throttle and one form, `update NAME
   --force`; `Outcome::Throttled` is gone, and `checked` is written by
   every check that completes. The compositor's update row,
   `LaunchRequest::UpdateApplication`, `Supervised::Update` and
   `--update-application` are deleted; control `launch` refuses an
   application root says is not installed (`error NAME is not
   installed; install it in td-software`) and, before root's first
   answer or while root's row for it is settling uninstalled, is an
   `unavailable`; both ask root's installed set again. Request `0e` is retired in td-authd's
   decoder, refused like any unknown request and never reassigned, as
   `05` and `06` are; the `firefox-update` unit and its timeout are
   gone, and a recipe test holds that no unit has that name. Under the
   autotest token `firefox-fetch` runs `/bin/td-authd application-cache
   1000 firefox install` as a root oneshot, still bounded at 900
   seconds and naming `/run/td-applications-on-demand`. The oracle
   stage is `software-evidence`, after `firefox-fetch` and before
   Firefox, bounded at 120 seconds: as the human it sends the control
   socket's `install firefox`, the verb td-software's Install and Check
   now send, which the compositor forwards as `24` and root runs as
   `application-cache`, then polls `status firefox` until root reports
   `last=install ok` with a record read after it that names a `current`
   generation, and prints `TD-SOFTWARE-INSTALL-OK`, which every system
   boot oracle requires. It drives the control-socket verbs, not
   td-software's window: a GUI-driven install would need the screen
   oracles' input path for a second program, and the request it would
   make is exactly this one. Because Firefox is installed by then, the
   install checks the same three refs again. The oracles'
   first install, through the same operation, is `firefox-fetch`'s.
   `DEFAULT_BOOT_TIMEOUT_SECS` grows by the stage's 120 seconds.

**Existing machines.** The cutover changes no cache format. A machine
whose Firefox account already has `current` therefore reads as having
Firefox installed: its launcher entry appears and its next launch starts
without a fetch, after offline revalidation if the update changed its
policy. An account with no
`current`, because the application was never launched or the machine is
freshly installed, shows the application as not installed in td-software,
and it has no launcher entry. Existing jail state is untouched either
way.

**Claude Code.** td does not ship it in any form: its declaration,
account, policy, `/bin/claude` and release-stream support are removed in
a separate change, and td-software offers it neither as built-in nor as
installable. A terminal application td-software installs later uses the
terminal presentation
`applications/updates.md#relaunching-a-shipped-application` plans.

**`/bin/<app>` for window applications.** The image has none; a
separate change removed them. td-software's launches go through
td-authd's direct presentation, whose application-exec wrapper execs
`/bin/td-jail` with the application's name as its `argv[0]`
(td-authd/DESIGN.md, "Fixed application launch prerequisite"), and
`applications/architecture.md#the-launcher` resolves the application
from that `argv[0]`. td-jail refuses a by-name launch under any UID but
the application's own account, so a shell cannot start one. The
application names stay a farm in the system recipe's tests
(`bin_farms()`), whose disjointness guard keeps any applet from taking
one, and the image's shape check refuses a `/bin` entry under any of
them.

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
4. **Updates.** Only from td-software. The unwaited daily check beside a
   launch goes (§4.1, §6); no background timer replaces it.
5. **Stale after a system update.** Offline revalidation at launch, as
   §4.1 proposes; a failure sends the owner to td-software.
6. **Status transport.** Root relays `td-app status` (§3); no status
   file is provisioned.
7. **Applications in the image.** td-software shows mail and news as
   built in and offers no hiding.
   `applications/packages.md#activation-and-state`'s hide list can
   follow later.
