# Account database parsing

One section of `td-login/THREAT-MODEL.md`, which holds the scope, how
far principle 7 holds, the authentication policy and the index of
sections; read it first.

Against A2, the parsers fail closed rather than fail soft:

- A malformed line is a **hard error for the whole lookup**, not a
  skipped line. Skipping is how a crafted entry gets to shadow a real
  one. The tradeoff is deliberate and worth naming: one bad line in
  `/etc/passwd` locks *everyone* out, which on a mutable-`/etc` system
  would be a denial of service. The td deployment base is checked at build
  time; a saved-name projection is completely validated and made read-only
  before consumers start. Invalid retained state still stops boot and
  requires trusted recovery. Between "nobody logs in" and "the wrong person
  logs in", this program picks the first.
- A duplicate user name in `/etc/passwd` is an error.
  Two entries for `root` with different uids is an ambiguity nothing
  downstream can resolve safely, and "first wins" versus "last wins" is
  exactly the kind of ordering assumption this document exists to
  refuse.
- `home` and `shell` must be absolute paths. `login` execs the shell by
  absolute path with no `PATH` search, so a relative shell would
  resolve against the current directory.
- uid and gid must parse as `u32`. No wrapping, no negative-as-huge.
- A `/etc/passwd` record must carry **all seven** fields, not merely the
  name and password the decision reads. The password field is the
  *second* of seven and an empty one means `NoPassword`, so a record
  that loses its tail keeps a name and an empty secret: accepting a
  short line is how corruption of a **locked** account turns into an
  account anybody may log into.
- A `/etc/group` line naming a user is only honoured if the group's gid
  parses; a malformed group file fails the lookup rather than silently
  granting a smaller set.
- A lookup refuses a primary or supplementary GID of 978 or 983 for the
  selected account. Only a launch grant may supply either group.
  td-firstboot excludes both from the deployment tables entirely. The
  shared login and SSH reader can also run on a development host, so
  an unrelated account or empty group with either GID leaves the lookup
  alone. UIDs 978 and 983 and the spelling `td-render` remain ordinary.

For an approved task-manager signal the trusted session resolves the
target's pinned process identity and workload ledger account. The fixed
delivery executable runs through `exec-service-as` as that account in
the host PID namespace, so kernel signal permissions still apply.
td-authd/DESIGN.md specifies the single-use consent and target checks.

Workload accounts come from the workload account ledger
(`td-authd/DESIGN.md`, "Workload account ledger") alone. `tda<uid>`, `tda`
followed by digits, is an application account's reserved form, and
`tdw<uid>` a sandbox's or workspace's; another name that merely begins
`tda` or `tdw` is an ordinary name.

- `exec-service-as tda<uid>` or `tdw<uid>` reads the ledger through the
  shared reader in `engine/src/workload_accounts.rs` (`Ledger::account`),
  which opens `/var/lib/td` without following links, requires it
  root-owned and writable by no one else, and requires `accounts.tsv` to
  be a single-link, bounded, root-owned regular file of mode 0644 at the
  canonical format. The uid must be spelled canonically and a row of a
  kind the form names must hold it: an application row for `tda`, a
  sandbox or workspace row for `tdw`. An application row never answers
  for `tdw<uid>`, nor a sandbox or workspace row for `tda<uid>`, and the
  ranges keep the kinds' uids apart. The account is then fixed, not read:
  gid equal to uid, home `/var/lib/td/applications/<uid>` or
  `/var/lib/td/workloads/<uid>` by kind, shell `/bin/false`, the service
  class, and no group membership from the tables. A missing, hostile or malformed
  ledger, or a uid it does not hold, refuses. Any application row
  resolves, a retired application's (a former install's `tda65539`)
  included, and any sandbox or workspace row: td-login
  reads no declarations or grants, and `exec-service-as`'s caller is root,
  which could run as any uid anyway. Such an account may have no home,
  runtime or cgroup delegation prepared, since firstboot prepares only the
  declared service applications at boot and a sandbox's delegation lasts
  from its allocation to shutdown; td-login only warns when the join
  fails (`td-login/threat-model/assets-and-adversaries.md`), and the
  root launchers that start applications, td-authd's among them, select
  only declared ones and make a failed placement fatal. Root's workspace
  intake launches, and empties a deleted sandbox's home, as a sandbox's
  account only after preparing its delegation again, and makes a failed
  placement fatal (td-authd/DESIGN.md, "Workspace launch intake").
- Every lookup, human or service, reads passwd and group whole and
  refuses when any entry is of either reserved form or holds a uid or gid
  in the ledger's ranges (65536 through 131071), or a group lists a
  reserved-form member. Such an entry would be a second account policy
  for a ledger uid, the class confusion the alias rule above refuses
  within passwd: an empty password field the forced paths admit, or
  supplementary groups the ledger's account does not have. The range
  check needs no ledger read, so an ordinary login does not depend on the
  ledger.
- `login`, `login -f`, `exec-as` and `exec-primary` refuse a reserved-form
  name before any lookup, and a primary name of that form stays refused
  by the shared primary validator.
- Reserving a form refuses a human who already holds a name of it. The
  `tdw` form arrived after installs whose primary name was chosen freely,
  so a human named `tdw` and digits (`tdw7`) on such an install loses
  every login lookup and fails primary preparation on each boot of a
  deployment that reserves the form, until rolled back or renamed. The
  risk is accepted as very unlikely: the installer refuses such names from
  then on, and the alternative, a passwd account that can speak for a
  ledger account, is the class confusion this section refuses.

A server's service bundle accounts (SERVICES.md, "Accounts") are
passwd accounts, not ledger lookups. The ledger's `service` rows fix
their uids, and td-firstboot's projection publishes their records,
complete and admitted, before consumers start, so td-login resolves
them from passwd and group as it does an image account, by their
password fields: `!td-service`, or the unsupported hash
`td-service-key-only` of an SSH entry account. The ledger reader never
answers for a service row: no reserved form names one, and a service
uid, 50000 through 59999 or one of the forge's carried 979 to 981, lies
outside the ledger's ranges, so the range check above admits their
entries and none can speak for a workload account.

The graphical session, paired compositor and qualifying browser launches
can receive GID 983. For the human, ordinary `exec-as` (including
`exec-primary`) adds
it to the existing groups for UID/GID 1000 and the fixed program
`/bin/td-authd terminal-exec 1000 GENERATION HANDLE [PROGRAM [APP]]`.
td-login checks the account, path, verb, owner and argument count.
The wrapper validates the remaining arguments and session placement
before running a program. A terminal shell inherits the group. This
does not change the groups assigned by console login, SSH, the notebook
wrapper or boot probes. Only root can add the group. Repeating this
command as an unprivileged account cannot acquire it.

For the compositor, require `exec-service-as tdc1000`, service UID/GID
993 and no supplementary memberships. Require the literal program
`/bin/td-compositor` with leading arguments `run --card /run/td-seat-card`
and the option pair `--terminal-authority stdin` on an argument-pair
boundary. The compositor validates the remaining options. The grant
allows a separate render file for the copy helper. The compositor and
its children inherit it. The human applications it requests start
through the independent td-authd launcher.

For the ledger's Firefox application UID, only
`exec-service-as tdaUID -- /bin/td-authd application-exec UID
1000 firefox PROBE -- ARG...` adds it, with the same canonical UID,
no group memberships from the tables and the exact probe format in
`applications/jail.md`. The probe command itself receives no grant.
The unprivileged wrapper checks the
result, and td-jail requires the installed permission and rechecks
the device and the driver under lease.

For the ledger's web application UID require the same helper, matching
account, UID, owner and separator with `web direct` in place of
`firefox PROBE`. This browser uses the built-in driver. The jail
checks the entry, runtime and explicit permission before exposing
the device. No other workload receives this grant.

The browser key group (978) is reserved separately. Both of these
wrappers receive it, including Firefox with `direct` in place of
PROBE. Require the carried assignments web 65540 and firefox 65536.
No probe, compositor or human session receives this group.

The supplementary set handed to `setgroups(2)` is the user's `/etc/group`
memberships **plus** the primary gid and any launch grant, sorted
and deduplicated. Sorting is
not cosmetic: it makes the set comparable, which is what lets Layer 2
assert equality against `/proc/self/status`.
