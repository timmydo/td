# td-login threat model

td-login is the credential-switching half of td's login chain: the
`login` applet, replacing busybox's, plus the `exec-as` and
`exec-service-as` subcommands that run supervised daemons as another user.
`login-primary` and `exec-primary` select the deployment's UID-1000 human
and then call the existing `login -f` and ordinary `exec-as` front ends;
root's boot-health probes drop to that human through `exec-primary`.
td ships no `su` (`applications/privilege-separation.md#elevation`).
It is the only
td-owned general-purpose program on a td image whose job is to *change* a
process's Unix credentials, so a
bug here is not a malfunction — it is privilege escalation. This
document states what it defends, what it does not, and which invariant
each defence rests on. It is normative: the crate's tests assert the
invariants named here and in its sections under `threat-model/`, and
widening the surface means amending them in the same landing.

The release/source administrator (`td-update/ADMIN.md`) is a separate SSH
principal, UID/GID 986, with a forced fixed-command interface and root-owned
keys enrolled through one physical settings approval. It remains admitted
across desktop enrollment and lock changes. Its password-field marker is
`td-admin-key-only`, an unsupported hash to td-login, not an empty password
or service marker. td-sshd uses public-key authentication alone; td-login
cannot authenticate that marker. The build/download account UID/GID 985
uses the `!td-service` path and cannot log in. Neither account belongs to
another account's supplementary groups.

The opt-in forge server also uses an unsupported hash marker
`td-git-key-only` for UID/GID 980. Only a per-key forced command
with an SSH original request can enter the forge dispatcher. This
identity owns private submissions, checks, decisions and the database.
The primary account has no implicit forge authority. UID/GID 981 is
service-only and owns the outbound SSH keys. While an update that the
administrator installed waits for the checks to end, the Git account's word
moves its restart within a limit of two hours; it can neither cause nor
prevent one (`../td-update/ADMIN.md`, "Restart when idle"). Root also tells
that account how far each update is: its number, a fixed word and the commit,
and no error, address or log. The Git account can
request publication to the fixed peers and must be trusted with that
authority. When the operator configures
[devbox consoles](../td-forge/DEVBOXES.md#browser-console), the Git
account also holds dedicated guest SSH keys. Trust it, the review
gateway and signed-in operator browsers with the attached sessions
and therefore the guest accounts. The keys grant no builder access.
The paired review gateway (979) is also service-only. It
has its own persistent keys and can reach only the review handler
socket. In direct mode the gateway's service launcher passes the two
fixed TCP listeners on stdin and stdout through `exec-service-as
td-review-https`. The gateway needs no capability to bind additional
privileged ports. Trust it with HTTP-01 validation and active review
sessions. The root-provisioned enrollment decides whether the gateway
runs and fixes its ACME contact and issuer. The Git account's operator
decides its hostname alone, as it decides
issuance: `set-review-host` changes forge configuration within the
forge operator's existing authority and leaves HTTPS deferred. It is
neither elevation nor authentication, changes no Unix credential and
needs no root, so it is not a principle 7 exception. HTTP-01 confines
issuance to names routed to the machine. Only the handler running
as the Git account can create the owner-only pairing control socket.
An agent's forge key writes the branches of its grant and reads the state of
the project and what its checks printed; what a stolen one learns is in
[td-forge](../td-forge/DESIGN.md#what-an-agent-may-read). It approves, lands
and restarts nothing.
See [forge deployment](../td-forge/DESIGN.md#td-server-profile).

The opt-in mail server uses the marker `td-mta-key-only` for UID/GID 970 in
the same way. Its shell is the mail program, which runs only the commands of
the role that the key's forced command names: `operator` for the root-owned
keys of the volume, `backup` for the one key the operator set. This identity
owns the store with all mail and credentials, and is in the groups of the
four service-only accounts (971 to 974) to give each its database socket.
Those hold no privilege and see only their own role's part of the store. The
primary account and the administrator have no mail authority.
See [the mail server](../td-mta/SERVER.md#accounts-and-units).

The native desktop connection extends primary-account SSH authority to
ordinary application pixels, input and text selections while the session
runs. Full-credential processes of that account can reach the same local
compositor socket. Confined workloads use other UIDs. The physical lock,
credential prompts and the td-admin forced command keep their respective
input and authorization paths (`REMOTE-DESKTOP.md`).

## How far principle 7 holds

`AGENTS.md` principle 7 is a target, not a current claim. The stock VM
writes an empty password field for `tester` and auto-logs in. Root is
locked (`!`) and there is no `su`; no console or SSH login reaches root.
Administration is the session owner's consent operations; without
consent, recovery is td-boot's automatic rollback or physical access
(`applications/privilege-separation.md#elevation`, "Recovery"). The
paired compositor and `td-authd` provide physical secure attention,
explicit token enrollment and token-gated secret release. File and
TPM-only stores cannot serve application credentials. Typed credential
writes require their own presented token operation; they cannot use an
existing session release. The stock VM remains unenrolled. See
`applications/privilege-separation.md#elevation`. The device-bound
encrypted default, which the installer chooses on machines with a usable
TPM and a keyboard console unless the person chooses unencrypted
storage, releases storage to TPM possession alone; it is device binding
under principle 7 and advances no authentication or
protector-authorization claim. The TPM-free login-key tier
(`TOKEN-LOGIN.md`) lets the installed account's owner enroll FIDO2 keys
on the attention screen, trading automatic console login for a key plus
PIN at boot and session lock. Until a key is enrolled, local login,
updates and the lock change only where the login directory is invalid,
though every paired session consumes `Super+l` and shows `L`. That
document says when the tier may be called usable and what it does not
protect.

The attention menu's `U` is principle 7's fourth exception: one
physical press, which no process of the account can make, starts
trusted main's no-reboot installation without a prompt
(`td-update/ADMIN.md`, "The attention menu's U").

The trusted password notebook is principle 7's third exception
(`AGENTS.md`): its window, a human-account process, takes its key's
approval and PIN in its own prompt, while root owns the token slot and
binds each step to the operation the window asked for
(`td-pass/DESIGN.md`, "Trusted td backend"). A FIDO2 PIN belongs to the
token, not to one credential. When the notebook's key is also an
enrolled login key, human-account code that can read the td-pass process
or imitate its prompt learns the PIN that guards boot, login and the
session lock; with the key stolen as well, a person at the locked
machine (A4) holds both factors. Use a separate key for the notebook, or
this computer's TPM (td-secret/PORTABLE.md, "This computer's TPM as a
key") under a PIN other than the disk's, rather than a login key. A
TPM key's PIN learned the same way needs no touch: code that can also
drive a trusted notebook step on this machine can unlock with it. Code
that can drive the td-pass window can, without a touch, spend the TPM's
dictionary-attack counter, which the disk's TPM PIN shares, wrong PIN by
wrong PIN, down to the eight tries root leaves the disk: a notebook step
is refused below that headroom, so the notebook alone cannot lock the
disk's TPM PIN out, though it can leave the disk eight tries until the
counter recovers (one every ten minutes). A mistyped confirmation of a
new notebook PIN costs one try.

## Sections

The authentication policy follows here; the other sections are one file
each under `threat-model/`:

- [Assets and adversaries](threat-model/assets-and-adversaries.md)
- [The core invariant: ordering, and then proof](threat-model/core-invariant.md)
- Authentication policy (below)
- [Privilege can only be dropped, never gained](threat-model/privilege-drop.md)
- [Environment, and what the session inherits](threat-model/environment.md)
- [The terminal](threat-model/terminal.md)
- [Account database parsing](threat-model/account-database.md)
- [What proves this on a real image](threat-model/real-image-proof.md)

## Authentication policy

td-login **does not verify password hashes** and does not prompt for a
password. Turning off terminal echo needs `termios`/`ioctl`, which safe
`std` does not reach and which would widen the `unsafe` surface for a
capability no shipped td image uses. The policy is therefore fail-closed
by construction — `/etc/passwd`'s password field is classified, and only
one class authenticates. There is no `/etc/shadow`: td's accounts hold
markers, never a secret, so nothing about them needs a root-only file, and
td-sshd's admission reads the same field through this crate's `db.rs`
(`td-ssh/DESIGN.md` §5):

The `login -f` and `exec-as` columns below are the *forced* paths,
which skip authentication because the caller has by then already
established the right to start the session. They are not reachable
only by root: what root is needed for is a switch that CHANGES
something, and `creds::may_switch`
(`td-login/threat-model/privilege-drop.md`) is what refuses one, over
all four uid columns. A switch to the credentials the caller already holds
takes `creds::apply`'s early return instead and starts a program with
no privilege that caller lacked. So `exec-as tester` or `exec-primary`
run as tester just runs the program as tester, which tester could have
done, and non-root `login tester` or a service account's
`exec-service-as` of itself likewise, while on a td image root's field
is `!`, which the forced path refuses (below). Such a run works only if
the caller's groups already match, resets its environment and directory
as any session does, and tries the session-cgroup join first, which is
the caller moving itself where the kernel lets it, a warning otherwise.
The forced path skips a password; it does not hand one out.

Ordinary `exec-as` shares `login -f`'s forced policy, and by construction
rather than by coincidence: both human-session front ends, `login` and
`exec-as` (with the primary selectors that forward to them), reach ONE
decision, `login::authorize`, which `the_session_policy_is_decided_in_one_place`
holds them to by refusing any module but `db` and `login` to name
`may_start_session` at all. So a locked or service-only account is refused on
every one of them. `exec-service-as` reaches the same account lookup and the
same credential switch, but a disjoint policy decision accepts only the exact
`!td-service` marker. It rejects an empty field, a hash and an ordinary
lock, so a unit cannot turn the service path into a second way to enter a
human account.

`login-primary` takes no operands; `exec-primary -- PROGRAM [ARG…]` takes
the same absolute program and literal argument tail as `exec-as`. Neither
accepts a name, UID, account-file path or environment override. They resolve
the primary name through the shared `td-authd/src/primary_account.rs` reader:
a root-owned, regular mode-0644 `/etc/passwd`, bounded canonical records,
unique names and UIDs, UID/GID 1000 and its canonical named home. The normal
front end then independently authorizes that name's password field, resolves
groups and enters the existing credential switch. Publication must precede
sessions; concurrent privileged account-file rewriting is outside this model.
These selectors neither authenticate nor grant authority: `login-primary`
retains the all-root caller requirement of `login -f`; `exec-primary` retains
the ordinary forced policy and same-credentials no-op behavior. Locked and
service-only accounts remain denied. A missing or malformed primary record
refuses without a fallback name. Environment and terminal handling follow
their existing front ends exactly. The applet/symlink roster is `login`
alone.

The shared reader is compiled beneath `forbid(unsafe_code)` and is included
in the source-level confinement scan alongside the local modules. Exactly
four reviewed external paths are admitted. The second is the shared
std-only login-state predicate `td-secret/src/login_state.rs` (below),
which forbids `unsafe_code` on itself and is compiled under a reasoned
`dead_code` allowance, since td-login calls only its predicate; the
confinement scan holds that its temporaries sweep, the one place it
unlinks, is named nowhere else. The third is the workload account ledger
reader `engine/src/workload_accounts.rs`
(`td-login/threat-model/account-database.md`), compiled beneath
`forbid(unsafe_code)` with a reasoned `dead_code` allowance, since
td-login reads the ledger and never seeds it; its two owner checks are
its only zero-argument UID and GID reads. The fourth is the borrowed
stat record parser `td-svc-model/src/stat_fields.rs` under `forbid(unsafe_code)`.
It locates the terminal field. The device check remains in td-login.
Other path attributes and code inclusion remain forbidden.
Metadata's zero-argument UID and GID reads are distinct from credential
setters and are pinned per file; the shared sources' and the terminal
tests' test-only mode fixtures are pinned separately from the two
production terminal mode writes, and no shared source writes a mode
outside its tests. The predicate adds no credential syscall or policy
decision; the console refusal below adds a hand-back to root that reuses
the terminal's identification and mode write
(`td-login/threat-model/terminal.md`) in its own order.

| `/etc/passwd` field | class        | interactive `login` | `login -f` | `exec-as` (forced) | `exec-service-as` |
| ------------------- | ------------ | ------------------- | ---------- | ------------------ | ----------------- |
| empty               | `NoPassword` | allowed             | allowed    | allowed            | denied            |
| `!td-service`       | `Service`    | denied              | denied     | denied             | **allowed**       |
| `!`, `!!`, `*`, `x` | `Locked`     | denied              | **denied** | **denied**         | denied            |
| anything else       | `Hashed`     | **denied**          | allowed    | allowed            | denied            |
| no entry / no file  | —            | denied              | denied     | denied             | denied            |
| ledger `tda<uid>`   | `Service`    | denied              | denied     | denied             | **allowed**       |
| ledger `tdw<uid>`   | `Service`    | denied              | denied     | denied             | **allowed**       |

The last two rows are no passwd entries: an application account, and a
sandbox's or workspace's, is the workload account ledger's row
(`td-login/threat-model/account-database.md`), of the service class by
construction.

Consequences worth stating plainly:

- An account with a real password hash **cannot log in interactively**.
  This build cannot verify one, and treating an unverifiable secret as
  absent would be the escalation. Root can still start a session for it
  (`login -f`, `exec-as`) — that grants nothing root did not already have,
  and denying it would only break the ordinary "root may become anyone"
  semantics.
- `Locked` is denied even on the forced paths, which is stricter than
  busybox (whose `-f` skips the account database entirely) and stricter
  than `su(1)`. A locked account is an explicit administrative statement
  that no session may run as it; the cheap way to honour that is to make
  the primary selector resolving a locked primary account fail loudly
  instead of quietly working. Nothing on a td image needs the other
  behaviour.
- **A service account is a distinct credential class, not an ordinary lock
  with a special caller.** `system-x86-64` writes the exact
  `!td-service` marker only for identities a unit starts through
  `exec-service-as`. The marker still begins with `!`, so software that does
  not know td's extension sees a conventional lock. td-login distinguishes it
  before the general `!` rule, refuses it through every human-session path,
  and refuses every other class through the service path. Making the audio
  account passwordless to satisfy ordinary `exec-as` would therefore red both
  the image contract and the credential policy.

  The shipped image has eight infrastructure service identities in passwd;
  its application identities are the ledger's carried rows. td-sshd's `sshd`
  privilege-separation account, `td-profiler`'s `profiler` account and
  `td-netd`'s `td-netd` account are not td-svc `exec-as` targets; each daemon
  performs its own fixed-purpose drop. td-netd's keeps CAP_NET_ADMIN and
  CAP_NET_BIND_SERVICE, which this crate's drop could never do by design
  (`unsafe/td-netd.md`), and has a `/bin/false` shell and a volatile
  `/run/td-netd` home. The `sshd` account has a `/bin/false` shell and
  an empty root-owned `/run/sshd-empty` chroot recreated before the
  daemon starts. The `audio` account has a `/bin/false` shell and a
  volatile `/run/td-audio` home and is an `exec-service-as` target. The
  compositor account `tdc1000` has UID/GID 993, a `/bin/false` shell and
  `/run/td-compositor/1000` home; its paired service uses the same
  checked service path. The broker account `tdb1000` has UID/GID 992, a
  `/bin/false` shell and `/run/td-bus/1000` home, and also uses
  `exec-service-as`. The portal `tdp1000` has UID/GID 991, a
  `/bin/false` shell and private `/run/td-portal/1000` home, and uses
  the same service path. The live installer wizard's `tdi1000` has
  UID/GID 990, a `/bin/false` shell and a `/run/td-setup` home nothing
  creates, and is entered through `exec-service-as` on live boots only.
  None can be entered through td-login's human forced modes or an
  interactive login.
- **A class is a property of a name; the uid is what the kernel
  enforces.** `classify` reads one account's password field, so
  `!td-service` says that the NAME `audio` is refused by every human
  path. It says nothing about uid 994. A second passwd entry sharing
  that uid carries its own password field and its own `/etc/group`
  membership. An empty field is `NoPassword`, which is admitted on
  EVERY path in the table above — interactive `login` included, where no
  caller has established anything and none is asked to. So the alias is
  not merely a root-operated `exec-as` shortcut: an unauthenticated
  console caller reaches the daemon's uid, with any argv and any
  supplementary groups, never consulting the service class at all.

  `account_in` therefore refuses to resolve a uid two names claim, in
  either direction: asking for `audio` fails as surely as asking for the
  alias. A second name for one uid is a second account policy for one
  kernel identity, and refusing only the alias would leave "which name
  did you ask for" deciding which policy applies — the thing being
  removed. `the_service_class_is_reached_by_a_uid_no_other_name_claims`
  is what holds the class and the uid together.

  This is not a defence against root, which
  `td-login/threat-model/privilege-drop.md` places outside the threat
  model: root writes `/etc/passwd`. It is what lets the rest of this
  crate reason about a uid rather than a name, and what makes "who may
  be 994" answerable by reading the file. The generated image never
  contains such a pair — `system_def_is_self_consistent` requires each
  declared uid to belong to exactly one user, and a separate assertion
  keeps every declared account off the `sshd` privilege-separation uid —
  so the parser refuses a case the image generator already cannot
  produce, on any machine and however `/etc/passwd` got there.
  `the_generated_passwd_gives_each_uid_exactly_one_name` is the one that
  parses the generated file rather than the declaration, which is what
  covers a line `build_passwd` appends outside its loop over
  `SYSTEM.users`.
- `system-x86-64`'s `system_def_is_self_consistent` test refuses to ship
  a `SYSTEM` definition whose auto-login user is not passwordless, so the
  image cannot be tailored into a machine that will not let anyone in. It
  also requires that user to be the primary account `login-primary`
  selects, and `build_autologin` refuses the build otherwise: the console
  logs in only through that selector.
- The stock image's one interactive account, `tester`, is
  `passwordless: true`, so the console is trusted **by image
  configuration**, not by td-login. Root's field is `!`
  (`applications/privilege-separation.md#elevation`): `Locked`, which
  every column above refuses, the forced paths included, and which
  `system_def_is_self_consistent` holds for uid 0. Root needs no session
  of its own: td-svc runs root's units and probes directly, and
  `exec-as` and `exec-primary` only drop from root. A failed boot opens
  none either: td-init fails the boot instead of starting a console
  shell when `switch_root` refuses or the inittab is unusable
  (`applications/privilege-separation.md#administration-today-and-retiring-the-escape-hatch`).
  The service identities above are locked. These are properties of the
  shipped `SYSTEM` const.

**Login keys: the console refusal.** Under
[`TOKEN-LOGIN.md`](TOKEN-LOGIN.md), enrolling a FIDO2 login key publishes
`/var/lib/td/login/1000`; the session owner enrolls one through the
compositor's attention screen. td-login reads no CTAP and does not
parse that record; it asks only whether one may exist, through the
directory-and-name predicate it shares with firstboot and td-authd, on
the real root and before anything else that could start a session:
`login-primary` before it resolves the primary account,
interactive `login` before it prompts or looks a name up. Unless the
root-owned mode-0700 `/var/lib/td/login` opens with valid metadata,
neither the record name nor the protected marker (`TOKEN-LOGIN.md`, "The
login record") is in it, and the boot left no `/run/td-admit`,
interactive `login` and `login-primary` refuse
**every** account, root included, so no console path bypasses the key.
The gate concerns a caller root in some uid column. A caller root in none
can switch to nobody but itself
(`td-login/threat-model/privilege-drop.md`), so it reaches no session it
lacked, and it cannot read the root-only directory: it keeps its
existing behaviour, which is what keeps an unenrolled machine's
unprivileged `login` unchanged. Before refusing, a root caller takes a
terminal that passes the terminal checks
(`td-login/threat-model/terminal.md`) back for root:root with the pinned
`TTY_MODE`, so no unprivileged process can open the line afresh. It
writes the owner first, then the mode, then reads both back off the open
file. The order is the reverse of the terminal handover, which grants:
here the node still belongs to the account the console last served, and
an owner may chmod its own node, so a chmod first would let that account
set 0666 again before the chown and leave the line root's and open to
everyone. Once root owns it, only root changes its mode. A hand-back
that fails or reads back wrong is warned about as the handover's is, and
the refusal goes on. It does not revoke a descriptor already open
(TOKEN-LOGIN.md, "Cutover"). Each then writes
the one fixed line
`td-login: login keys enrolled or unavailable; console login refused`
to standard error and parks until killed, on its own thread in safe `std`
(`std::thread::park` in a loop, starting no thread) and with no new
syscall surface, rather than exit: the greeter's wrapper reboots the
machine when its session chain succeeds (`&& exec /bin/td-svc reboot`),
and its td-svc unit restarts it whenever it ends (`restart=always`), so
any exit would be a reboot or a respawn loop. A signal still ends it:
Ctrl-C or Ctrl-\ typed on the serial line, `SIGHUP` or `SIGTERM` ends
td-login with a non-zero status, so the `&&` skips the reboot and td-svc
respawns the greeter into the same gate. td ships no `su`
(`td-login/threat-model/privilege-drop.md`), root's password field is
`!`, neither SSH form admits root
(`td-login/threat-model/assets-and-adversaries.md`) and td-init starts
no console shell (the stock-image bullet above), all before any machine
can enroll (TOKEN-LOGIN.md, "Enrollment requires elevation"). The forced
paths (`login -f`, `exec-as`, `exec-primary`, `exec-service-as`) keep
this section's rules: they change credentials only for an all-root
caller (`td-login/threat-model/privilege-drop.md`) and are otherwise
no-ops. A greeter must therefore use `login-primary`:
`build_autologin` has no `login -f` fallback for a non-primary autologin
account, refuses the build for one, and `system_def_is_self_consistent`
requires the autologin account to be the primary one. A console session
started before enrollment does not survive it: td-authd's cutover
(`td-authd/DESIGN.md` amendment 7) hands this line back to root and
restarts the greeter, whose stop ends every process holding the line as
its controlling terminal,
before it records the enforced form; a revocation that fails reboots
once, guarded, or holds. TOKEN-LOGIN.md's "Cutover" owns how. The stock
image ships no record and firstboot ensures the directory at every boot,
so until its owner enrolls a key its console behaviour and the table
above stand; the refusal acts only where a record or an invalid
directory exists, and removing the last key cuts back over to that
behaviour (TOKEN-LOGIN.md, "Cutover"). The compositor starts every
generation locked on exactly those states, so this refusal prevents a
serial login from bypassing the lock.

The future hardware-backed disk and session unlock contract lives in
[`td-install/ENCRYPTION.md`](../td-install/ENCRYPTION.md). It binds
primary authentication to one enrolled account and distinguishes
recovery from login.

Credential-store enrollment and token-gated session release are separate
root-owned operations in td-secret and td-authd, specified by
`td-secret/DESIGN.md`. They do not switch process credentials or replace
td-login's auto-login policy. Firstboot clears volatile keys and leaves
all sealed stores locked. The paired compositor selects physical enrollment
or unlock and presents each immutable request before token I/O. Only a
verified assertion and the recorded TPM platform state permit release;
file and TPM-only stores cannot serve applications. Firstboot reserves
compositor, broker, portal, and per-app identities in a persistent
ledger, and refuses account records that alias a reservation. The image
activates the compositor assignment as service account `tdc1000` at
UID/GID 993 and the broker as `tdb1000` at UID/GID 992. Firstboot
prepares the broker and portal runtimes after durable enrollment, whose
success td-svc requires before startup. The portal consumes UID/GID 991;
firstboot transfers credential-store ownership to it before human
sessions and clears volatile releases independently of application-home
validation. Sealed stores remain locked until a presented token operation
succeeds; file and TPM-only stores cannot serve application credentials.
That is a rule of td-secret's stores: td-mail's `password_file`
(`applications/updates.md#the-credential-manager`) is a file the
application reads itself, outside them by its owner's choice, and
nothing in this document protects it. Every application runs as its
ledger account, including mail and news. The broker joins the immutable
deployment declarations with that ledger, binding each installed name to
its UID and exact bus grants. Registered jail lineage is required before
a name is exposed to the portal. The human UID cannot register an
application. Applications have private homes under
`/var/lib/td/applications/APP_UID`, runtimes and cgroups. Mail and news
receive only their own human configuration directories through explicit,
noexec grants. The root launcher checks the retained reservation and the
execution assignment, then uses `exec-service-as` for every application.
The paired compositor service receives the render group for its copy
helper. The installed web and Firefox wrappers receive the browser
key group, including a software-rendered Firefox. Among applications only the direct web wrapper and the private
Firefox launch with a valid probe format can add
the render group to the ledger account's credentials
(`td-login/threat-model/account-database.md`).
`td-authd/DESIGN.md` specifies this reservation and launch contract. The
image's paired td-authd terminal launcher uses ordinary `exec-as` after
a read-only reservation check and private-channel authentication. It
fixes the human account in root-owned service configuration and replaces
every standard descriptor before spawning this helper. For its
UID/GID 1000 `terminal-exec` launches, td-login adds the render group
to the normal human groups. This includes native desktop programs and
shell descendants (`td-login/threat-model/account-database.md`).
Its unprivileged
terminal-exec wrapper refuses a failed session-cgroup placement before
terminal code runs, and a new process group keeps the user terminal
independent of the authority generation. This adds no credential-switch
mechanism or human authentication policy here. One such launch can begin
in a web page: a `td-mux://HOST/SESSION` link opens a terminal that
connects to that machine with the person's own ssh keys. It needs a
physical key or press on the compositor's card, which shows both names
whole; the link can hold nothing but the two names, whose grammar the
portal, the compositor, td-authd and td-mux each check with one parser;
and td-mux connects only to a machine the person's own ssh configuration
names (`td-compositor/DESIGN.md`, "Opening a session from a link"). A page
that gets that yes has shown the person their own session and learns
nothing of it. The paired compositor
reserves physical Ctrl+Alt+Esc, and Ctrl+Alt+Delete beside it, for a
trusted screen with exclusive input. It selects enrollment with a second
token or explicit unrecoverability, and primary or recovery unlock. Each
immutable step must be presented before root token I/O; an assertion
binds the exact request. Session startup clears old releases before
graphical input begins, and generation teardown reaps any worker before
clearing its release. Typed credential writes use a human-authenticated
sealed descriptor and physical W selection of one queued request; one
presented token assertion authorizes that operation. There is no
root-console write bypass. No login or keyboard-consent behavior
substitutes for that authorization.

Local system installation is a separate named root operation,
`deploy-publish`, which the principal table must grant the account. The
paired compositor selects one queued build with physical I and presents
its full manifest ID; Enter, pressed first and at least 500 ms after
complete presentation, authorizes only that installation.
td-authd passes its pinned source directory to the fixed
installed helper, which verifies it and uses the existing boot
transaction. td-login does not elevate the
caller. This does not change human login, hardware authentication, credential
release or sensitive protector policy. See td-authd/DESIGN.md and
td-install/DESIGN.md for admission and lifetime limits.
