# Workloads: accounts, runtimes and grants

This document states td's workload account, runtime and grant contract.
The implementation boundaries are specified in `APPLICATIONS.md`,
`td-authd/DESIGN.md`, `td-sandbox/DESIGN.md`, `td-agent/DESIGN.md`,
`td-software/DESIGN.md`, `td-web/DESIGN.md` and `UNSAFE.md`. Development-host
launches are fixtures, with the exceptions listed below; the account
requirements here describe the installed td system.

A **workload** is anything td starts to run code on the human's behalf
that td did not review as part of the target graph, or that acts on
untrusted input: Flathub applications (Firefox), td's own applications
(mail, news, td-web), every td-sandbox sandbox and every td-agent
workspace.

## The decision

Each confined workload runs as an account of its own, sees a
read-only runtime, owns a private writable home, and reaches anything of
the human's only through a grant the human made and td-authd performed.

Two exceptions are deliberate, and the repository user chose both. The
first is
td-agent's unconfined workspace, which the human picks through
Diagnose or Directory…, unconfined for a conversation, or which is all
the chooser offers where td-jail cannot run and the human enabled
`unconfined_without_jail` (td-agent/DESIGN.md
§8, "Unconfined workspaces"), runs its tools as the human with no jail.
The model drives those tools and its input can be hostile, so this is
the workload the decision otherwise forbids, with everything the human
holds: the whole home, the SSH keys and agent, td-agent's key file, its
store and the repositories it publishes; the compositor's control
socket, whose human-credential check is the one this decision keeps
workloads from passing, so it can grant any application or sandbox any
of the human's directories, or a sandbox the host's network; td-agent's
own control socket, so it can answer its own cards; root's workspace
intake, so it
can create, delete and launch any sandbox and spend workload rows, and
empty or enter any confined conversation's slot; the admin service's
read-only status socket, so it can read every retained update job's
status and log (td-update/ADMIN.md); and no bound on the
processes it leaves (`td-login/threat-model/assets-and-adversaries.md`).

The second is the desktop prompt's `run_command` (Super+A;
td-agent/DESIGN.md §2, "Desktop questions"): td-agent's broker runs a
shell command line the desktop model wrote, as the human with no jail,
in the human's home and session. Such a command holds all of the above.
What the model read before it, a window, a page or a picture of the
screen, can be hostile. The human's rules for every workspace can refuse
or ask, then the classifier allows a command unasked or leaves it to the
human's key in the prompt; in `ask` mode every command is the human's.
These risks stay:

- The classifier is a judgment, not a wall. It sees the command, the
  human's requests and which tools were called, not what they read, and
  can allow a command that a page shaped.
- A spoken request counts as the microphone heard it, another voice
  included.
- A goal runs with nobody at the prompt. Only one the human gave and
  resumed themselves can have a command allowed there, but any command
  that runs has the human's authority over the record of who gave it.
- What a command changes stays, and what leaves its process group, or is
  left in the background, goes on after the task.
- Its output goes to the desktop model's provider.

The desktop worker, which reads files for the same prompt, stays
confined.
Every other td-agent workspace on td is jailed and runs as a workload
account. A template explicitly naming a td-sandbox profile shares that
sandbox’s account, home and grants with its other commands and
conversations (td-agent/DESIGN.md, "Named sandboxes").

The alternative, every workload as the human with sharing by plain bind
mounts, is simpler and was rejected. Its jail is then the only wall: an
escape from Firefox, a sandbox or an agent's tools holds the human's whole
home (SSH keys, the td-agent key, every application's state) and can
signal the human's unconfined processes. It also passes the compositor
control socket's check, which admits "exact human kernel credentials"
(td-compositor/DESIGN.md §15), so the compositor could not tell a request
from the human apart from one from an escaped workload.
`applications/privilege-separation.md` already makes distinct
application identities a prerequisite for elevation ("`td-compositor`
must NOT share a uid with anything an application can become").

## Where things stand

| Workload | Account today | Started by |
| --- | --- | --- |
| Firefox | `tda65536` | td-authd `application-start` |
| mail, news | `tda65537`, `tda65538`, each with its own fetch service | td-authd `application-start` from the launcher card |
| td-web | `tda65540`, with a fetch service of its own; on a host, the human | `application-start` from its launcher card; on a host, `./install-apps`, unjailed |
| td-pdf-view (`pdf`) | `tda65541`, with no network; on a host, the human | `application-start` from its launcher card or the open-with card; on a host, beside the application that opens it, unjailed |
| td-sandbox | `tdw<uid>`, the sandbox's own, from 98304 up | `td-sandbox` → root's workspace intake → `td-jail --workspace` as the account |
| td-agent conversation tool jails | a per-conversation `agent-N` ledger account on td, or the existing sandbox account explicitly named by its template; the caller on a development host | td-agent → root intake → td-login → td-jail |
| td-agent desktop worker | a dedicated persistent agent-N slot, isolated native runtime, existing Documents and src writable | the supervised broker through the workspace intake |
| td-agent reviews | a leased `review-N` ledger account on td; the caller on a development host | td-agent → root intake → td-login → td-jail |
| td-agent unconfined workspace | the human, no jail | td-agent `--unconfined` |
| td-agent desktop prompt's `run_command` | the human, no jail | the broker, for a Super+A request or a background goal |

Already built and reused by this design:

- the workload account ledger `/var/lib/td/accounts.tsv`, the one source
  of an application's uid, which firstboot seeds with the carried rows
  and the retained reservations of `/var/lib/td/principals.tsv`, in
  which td-software's install of a Flathub application allocates its
  row through td-authd, and which never reuses a uid; td-login resolves
  application accounts from it and every application identity consumer
  reads it (td-authd/DESIGN.md, "Workload account ledger");
- td-jail's application mapping of an external uid to 1000 inside the
  jail; workspace jails map the caller's uid to itself;
- the workload grant table `/var/lib/td/grants.tsv`, root's alone,
  whose directory rows keyed by account td-authd publishes as idmapped
  views at each application launch and lists in the account's manifest,
  seeded once with Firefox's and mail's writable Downloads and each of
  mail and news's own human-editable configuration directory (td-authd/DESIGN.md,
  "Workload grant table" and "Application filesystem grants";
  `unsafe/td-authd.md`); td-jail binds only the views a manifest lists, each
  compared with the identity td-authd published it by, one derivation
  (`engine/src/mount_identity.rs`) for both: the mount covering the
  human's home, the home's path below it and the row's path;
- the request path that lists, adds and revokes an application's or a
  sandbox's directory rows and sets a sandbox's network row: the human's
  `grants`, `grant`, `revoke` and `network` on the compositor control
  socket (td-ctl, and for applications td-software's folders panel),
  forwarded as td-authd's private request `2c` to td-firstboot's
  `grant-table`, the table's one writer, which admits a sandbox only
  once the ledger holds its account (td-authd/DESIGN.md, "Grant
  requests"); td-sandbox's `share`, `unshare` and `network` reach the
  same writer through root's workspace intake;
- the portal's fixed read-only Downloads view (1000→991), present while
  Firefox holds the Downloads grant, and its separate read-only home
  view (1000→991) for td-web's chooser (`td-authd/DESIGN.md`, "Portal
  file preparation");
- the signed Flathub runtime fetch and its generations, in the runtime
  store below, and the leases a launch holds on them
  (`applications/updates.md#flathub-applications`);
- td-jail's one runtime mount at `/usr`, shared by the application kind
  and the workspace kind, whose spec may name a runtime (`runtime=`) and
  which td-sandbox sandboxes set with `td-sandbox runtime` and td-agent
  templates with their `runtime` key;
- td-portal's caller identity from the bus broker's uid and jail lineage
  (`applications/portals.md`).

Each sandbox runs as an account of its own, `tdw<uid>`
from 98304 up, which root's workspace intake allocates through
`td-firstboot allocate-workload 1000 sandbox NAME` with an empty home
under `/var/lib/td/workloads` and a `td-workload-UID` delegation, and
which td-login resolves from the ledger alone (td-authd/DESIGN.md,
"Workload account ledger"). td-sandbox asks the intake to create and
delete sandboxes, change their grants and network, and start a shell or
command in one; root starts it as the account in td-jail's workspace
kind with the sandbox's directory rows published as executable views and
its network row applied (td-authd/DESIGN.md, "Workspace launch intake";
td-sandbox/DESIGN.md). The sandbox may mount its account storage at the
human's canonical home path inside the jail. Shares default to their home-relative paths in the private home. Their
original absolute paths remain available unless the human selects another
mount point. Only those views contain the human's files. A deletion clears the name's rows, empties the
home as the account and marks it deleted, keeping the ledger row; root
never creates over a sandbox holding files or grants, which td-sandbox
adopts instead. The profiles td-sandbox kept before are imported once,
their old homes left in place (td-sandbox/DESIGN.md, "Import").
td-sandbox calls no td-jail, and td-jail refuses the human caller on td.

Confined td-agent conversations use root's workspace intake and reusable
ledger accounts, with private scratch and per-launch directory plans.
Reviews use the same intake with leased `review-N` accounts.

Not built: subordinate accounts, the `map-subuid` operation
`applications/packages.md#writable-state-stays-in-the-home-directory`
names, and socket grants, whose rows the table already parses and no
request writes. Workspace directories travel in each launch plan rather
than through persistent grant-table requests.

## A launch

Every confined workload launch combines the same four parts:

| Part | What it is | Who may write it |
| --- | --- | --- |
| Runtime | read-only trees at `/usr` (and `/app` for a Flathub application) | the runtime account, through td-app |
| Account | the ledger uid outside; 1000 inside an application jail, the same ledger uid inside a workspace jail | root allocates it |
| Home | the account's private home | the workload |
| Access | directory views, declared service sockets and network policy | root, through td-authd and the admitted launch policy |

What differs between Firefox, mail, a sandbox and an agent workspace is
only what fills each part and which td-jail launch kind applies its
policy.

## Runtimes

A runtime is a read-only tree set, versioned, stored once, and shared by
every workload that names it:

- **native**: no `/usr`; td's `/bin` and `/td/store`, as today's
  source-built applications and workspaces see;
- **native-glibc**, for a workspace alone: native, with td's own glibc
  and `libgcc_s.so.1` linked at `/lib` and `/lib64` in place of the
  host's, so a program built for another glibc system runs by its
  `/lib64/ld-linux-x86-64.so.2`; it stores and installs nothing
  (`applications/jail.md`). Outside a workload, only a devbox's root
  links the same layout, for its unconfined primary account
  (td-forge/DEVBOXES.md, "Foreign glibc programs");
- **a Flathub runtime**, such as `org.freedesktop.Platform//25.08`, at
  `/usr`, with td-jail's `/bin /sbin /lib /lib64` aliases into it for
  application launches and `/lib /lib64` only for workspace launches,
  where `/bin` stays first on the system path and its `sh` and `curl`
  links select the runtime’s Bash in sh mode and its curl;
- **a layered application**: a Flathub runtime at `/usr` plus the
  application's tree at `/app`.

Runtime declarations are a table of their own, `FLATHUB_RUNTIMES`
(`engine/src/flathub_app.rs`): each runtime's ref and its td name, which
its environment policy and, with the application, its dynamic-library
policy are keyed by. Every Flathub declaration uses the one repository
constant. Application declarations name the runtime they accept.
Workspaces name a runtime by its td name (td-sandbox/DESIGN.md,
"Runtime"; td-agent/DESIGN.md §8, Runtime; `applications/jail.md`) and
install none. td-software lists every declared runtime, including
`freedesktop-sdk-25-08`, and installs or updates it through root's
`runtime-cache` operation. A workspace launch without a runtime's
`current` refuses and directs the human there. `td-sandbox runtimes`
lists the supported names and refs. A runtime no application names has
no application environment or dynamic-library policy.

Runtimes live in one store, `/var/lib/td/runtimes/`, one store per
runtime named by its td name, owned by the runtime account `td-runtimes`
(UID 998, the desktop's alone) and written only by td-app running as it,
with `applications/updates.md#flathub-applications`'s layout and
admission rules 1–3 and 5. Deploy trees are readable by every account. A
workload can therefore no longer write its own runtime. td-firstboot
makes the store root and the account's cgroup delegation; root's
`runtime-cache` operation, and `application-cache`'s install and update,
are the only ways anything runs as the account (td-authd/DESIGN.md).

The same account owns the separate GL.default extension store for the
25.08 Platform. Only td-app's runtime verbs recognize the extension
name. It cannot supply a workspace runtime or appear in the runtime
roster. Only Firefox's `application-cache` install and update request
it, as the runtime account, after the Platform and Firefox succeed.

Each runtime keeps its `current` and `previous` generations and any
generation a running launch or an application's validation holds
(`applications/updates.md#flathub-applications`'s shared `flock`).
Applications and workspaces follow `current`; installing or updating an
application checks it against the runtime's `current` under rule 4 and
rule 5's dynamic validator, and an application whose runtime's `current`
moved revalidates offline at its next launch or is refused; no
application pins an older runtime commit. Installing an application
installs or updates its runtime first. Removing an application keeps the
shared runtime; explicit runtime removal in td-software refuses while an
installed application needs it. A running workspace keeps its held
generation, but its next launch requires a reinstall.

Runtimes are never recipe inputs and are outside every closure, as
`applications/updates.md#flathub-applications` already requires of
Flathub bytes. No Flathub byte enters the image.

## Accounts

Every workload account comes from one root-owned ledger, keyed by kind
and name (`application firefox`, `sandbox default`, `workspace <id>`).
td-authd allocates the uid when the workload is first installed or
created, on the human's request; no caller supplies a uid. A uid is never
reused, after removal included, which the reservation ledger already
guarantees. An application is allocated when td-software installs it, not
when the image declares it.

The uids the image reserves today carry over as rows already present:
Firefox 65536, td-web 65540 and td-pdf-view 65541, and mail 65537 and news
65538, in active use. A
workload's kind and name join the ledger to its policy: an application's
reviewed declaration in the image, or the grants the human made for a
sandbox or workspace. So the bus broker and td-portal take an
application's uid from the ledger, not from a build-time table.

A workload account's home is root-created at mode 0700:
`/var/lib/td/applications/<uid>` for applications, as today, and
`/var/lib/td/workloads/<uid>` for sandboxes and workspaces. A sandbox's
home is there; the per-profile homes td-sandbox kept before stay where
they were, untouched (td-sandbox/DESIGN.md, "Import"). Sandbox and workspace
accounts also have a scratch tree, `/var/lib/td/workload-scratch/<uid>`,
holding the sandbox's persistent `/tmp` and `/var/tmp`. Workspace
accounts also keep `/dev/shm` and `/run` there. The tree is outside the home since a
jail's directories may not nest (td-authd/DESIGN.md, "Workload account
ledger").

The ledger is `/var/lib/td/accounts.tsv`, root:root mode 0644, with one
`KIND<TAB>NAME<TAB>UID` row per account (td-authd/DESIGN.md, "Workload
account ledger"). Uids are split by kind: applications take 65536 through
98303, so the reserved rows lie inside it, and sandboxes and workspaces
98304 through 163839. Every rollback target must read that entire
range before a deployment can issue numbers above 131071. A reader
that rejects one row refuses the whole ledger.
The application range's first 1024 uids, 65536
through 66559, are the carried block: the carried rows, the reservations
that predate the ledger, and the uid of any application a later image
ships, which takes its carried row from the block. An install allocates
from 66560 up and never enters it, so a carried row or retained
reservation can never meet an installed application's uid. Only an
account of the block can hold the human's legacy state, so boot
migrates only into one of those. A removed application keeps its row,
and its reinstall the same uid. A lost ledger forgets its allocations,
but an install never re-issues a uid whose home, cgroup or runtime
directory remains. Besides the four carried rows, the ledger imports
every application row the reservation ledger retains, so a former
install's Claude Code keeps 65539. Rows are keyed by kind and name,
not by human owner, sandboxes' and workspaces' as applications': a
second human would share them, and serving one is a later decision.
Sandbox and workspace rows stop at 2048 together and at 1024 each, where
a new sandbox takes the place of a deleted one of which nothing is left,
never its uid, so a
session that cycles sandbox names can spend neither the rows
applications need nor td-agent's workspace rows; a workspace's name is
one of td-agent's own slots, so spending those only makes slots
td-agent adopts (td-authd/DESIGN.md, "Workload account ledger").

The sandbox account's cgroup has two shared leaves. Launches enter
`session`. A native development sandbox can move its td-builder check
host and descendants into `builders` through one membership file
(applications/jail.md, “The workspace kind”). Both leaves belong to
the same account and are drained together on deletion.

## Grants

Directory views, service sockets, devices and network policy bound what a
confined workload reaches outside its runtime and home:

- **a directory** of the human's: a detached idmapped bind mount mapping
  filesystem uid/gid 1000 to the workload's account, read-only or
  writable, and always nosuid and nodev. No row asks for execution: an
  application's views are always noexec, and a sandbox's or workspace's
  are executable, by its account's kind alone (`unsafe/td-authd.md`).
  Rows are validated (account, directory, mode) triples. td's own trees
  in the home (`.td` and every top-level `.td-*`, `.cache`, `.config`
  whole, `.local/share`, `.local/state`), the sensitive trees td-agent
  refuses a workspace (credentials, keyrings, profiles such as `.ssh`,
  `.gnupg`, `.password-store`, `.mozilla`, `.var/app`) and where the
  human's programs live (`bin`, `.local/bin`, `.cargo/bin`) are never
  grantable, nor any ancestor of one; that is one list, the grant
  format's, which td-agent reads. One account's directories do not nest,
  and a path holds no control or bidirectional format character. A row a
  later deployment's rules refuse is kept inert, listed and revocable but
  never published, rather than failing the whole table. The exact
  `.config/td-mail` and `.config/td-news` directories are exceptions only
  for application `mail` and `news`, respectively. Parents, descendants
  and other accounts receive no exception; these views remain noexec;
- **service sockets**: an application's reviewed launch policy admits
  services such as Wayland and its fetch service. General socket grants
  are not implemented; no request writes the socket rows the table can
  parse;
- **network**: a sandbox's `off` or `host`, with one `host` row per
  account and no row for `off`. An application's network comes from its
  reviewed declaration. A td-agent workspace's network comes from its
  per-launch profile, `development` or `isolated`, never a grant row;
- **KVM**: a sandbox profile may add the fixed KVM request to the human's
  launch. Root provides a private device node for that session, owned by
  the sandbox's account. A running session holds its original device view.
  This grant is effective only inside named sandbox launches and requires
  desktop KVM access for the primary. See `td-sandbox/DESIGN.md` and
  `td-authd/DESIGN.md`, "Workspace launch intake".

Persistent grant requests admit applications and sandboxes. A td-agent
workspace instead carries a directory plan with each launch. Root admits
its role/path pairs, including only the fixed td-agent staging exceptions
to the directory exclusions above, and publishes the views its instances
need (td-authd/DESIGN.md, "Workspace instances"). The workspace's jail
binds only the directories its own plan names.

The human requests a grant through the compositor control socket, as
td-software's install requests arrive. A grant is not elevation: it
delegates the human's own authority over the human's own files, so it
needs the human's credentials, not secure attention. td-authd keeps the
grant table root-owned and readable by root alone, performs the mounts at
launch below a root-owned tree outside every workload-writable home, and
writes each account a manifest of its views that only it and root can
read. The table's rows are root's alone, but a mounted view is visible
in the host's mountinfo to any unjailed process. A revoked grant's view
is released at the account's next launch, or at shutdown, whichever
comes first; until then the root mount stays, and a running jail keeps
what it was launched with. These standing-row revocation rules apply to
applications and sandboxes; workspace views follow their active launch
plans. A confined workload cannot grant itself anything. An application's
FileChooser request goes through td-portal's existing view and copy rules
(`applications/portals.md`); it does not create a standing grant. td-web
receives the files the person picks in the portal's trusted dialog as
read-only descriptors of those files alone, for that request: no view,
mount or path reaches its jail (`applications/portals.md`, "Caller
authentication").

There is no FUSE document portal: `CONFIG_FUSE_FS` stays off, and grants
are mounts.

## Launch path

All confined workload launches on td go through root:

- applications: `application-start` checks the application's ledger
  account, publishes its grant views and uses `exec-service-as` to start
  it as that account;
- sandboxes and confined td-agent workspaces: root's workspace launch
  intake checks the sandbox or workspace ledger row, publishes the
  sandbox's grant-table views or the instance's directory plan, and runs
  `td-jail --workspace` as that account. The human's admitted connection
  becomes the jail's channel (td-authd/DESIGN.md, "Workspace launch
  intake" and "Workspace instances"). td-jail admits only the ledger
  account caller class (`applications/jail.md#the-workspace-kind`).
  The account's uid is the jail's inside as well as out; mapping workspace
  processes to uid 1000 would require subordinate mapping, which is not
  built.

td-sandbox launches no jail itself; it asks root's intake for a launch,
as do td-agent's confined conversations and reviews. td-agent's unconfined
workspace and its desktop prompt's `run_command`, which run tools as the
human with no jail, stay as the decision's two deliberate exceptions, with
what they hold (above); every other agent workspace is jailed under its
own account.

## Open questions

- How the human reads a sandbox's or workspace's home: a reverse idmapped
  view, as the portal's handoff maps Firefox to the portal, or only
  through grants the workload already writes into.
- Which human sockets an agent workspace may be granted (the SSH agent,
  git credential helpers), and whether any may be.
- Whether a workload's request for a directory grant is answered by
  td-portal's dialog alone or also recorded as a standing grant.

### Browser render group

The human graphical session's render group (GID 983) does not cross
the workload credential switch. Only Firefox and the packaged td-web
browser may receive their own grant among workloads. The installed Firefox
permission, a successful offline probe and the ledger assignment must
agree before the launch can use it. The probe and updater keep only the
primary group. Software rendering retains the browser key grant. If eligibility changes after the
credential switch, the jail refuses that attempt and the next request
probes again (`applications/hardware-rendering.md`, "The render-node
grant").

For td-web the ledger's `web` wrapper receives GID 983 on direct
launch. The static browser spec must request `devices=dri`. The jail
exposes only the selected render node when eligible. Script workers
inherit the account's groups but start with only their private socket,
then deny device opens, descriptor transfer and ioctls before taking
any page input (`td-web-content/DESIGN.md`).

### Browser hardware security keys

On td, the installed Firefox and td-web workloads have read and write access
to each admitted physical USB FIDO hidraw node while it is plugged in. Each
node stays owned by root. `td-seatd watch` gives a node that passes the
FIDO check mode 0660 with the reserved browser key group (978) whenever
one is plugged in, and changes no other hidraw node.
Only the browsers' final wrappers get that supplementary group. This shares
no primary group or application state. Scripts run with the device
restrictions above. A compromised browser can issue raw key commands.
td-jail verifies and pins each node and its read-only sysfs leaf, shows
them to the running browser and takes them out at unplug
(`applications/jail.md`, "Security keys while a browser runs").
Other application and workspace mounts keep their existing device view.
See `applications/private-home-frontend.md#using-a-website-passkey-in-firefox`.
