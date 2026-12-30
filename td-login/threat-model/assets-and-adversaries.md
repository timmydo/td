# Assets and adversaries

One section of `td-login/THREAT-MODEL.md`, which holds the scope, how
far principle 7 holds, the authentication policy and the index of
sections; read it first.

Assets, in the order an attacker wants them:

1. **uid 0.** Root on a td image owns `/dev`, the Btrfs `@var` volume,
   the deployment bookkeeping td-boot writes, and the ability to
   `kexec` a new kernel.
2. **gid 0 and supplementary groups.** A residual group from the
   *previous* credential holder is the classic quiet escalation: the
   uid drops, nobody notices the gid did not.
3. **Another user's session.** The terminal a login session owns, and
   anything reachable through it.

Adversaries considered:

- **A1 — an unprivileged local user** with a shell on the image (the
  auto-login user, or an SSH session), trying to gain uid 0 or another
  user's credentials.
- **A2 — a hostile or corrupted account database**: `/etc/passwd` and
  `/etc/group` with duplicate, malformed, or crafted
  entries. The read-only EROFS deployment supplies the base tables. Before
  starting consumers, firstboot may publish a read-only account projection
  for the validated root-owned saved username; `td-install/INSTALLER.md`
  specifies its complete admission and publication. A build-time tailoring
  mistake or damaged saved setting must refuse, and readers still validate
  the live files. Numeric identities and authentication fields are preserved.
  The workload account ledger, `/var/lib/td/accounts.tsv`, is part of the
  database: it alone names application, sandbox and workspace accounts
  (`td-login/threat-model/account-database.md`).
- **A3 — a hostile caller of td-login**: whatever execs `login`,
  `login-primary`, `exec-as`, `exec-primary` or `exec-service-as` chooses
  argv, the environment, the current directory, and the open file
  descriptors, including which file is on fd 0.
- **A4 — a person at a locked machine** without an enrolled login key and
  its PIN. This adversary exists only under the login-key tier in
  [`TOKEN-LOGIN.md`](../TOKEN-LOGIN.md), which owns that tier's scope, and
  only where a key is enrolled or the login directory is invalid, the
  states the compositor starts locked on; td-login's part is the console
  refusal in `td-login/THREAT-MODEL.md#authentication-policy`.

Explicitly **not** in the model: an attacker who already has uid 0
(nothing here can constrain them), physical DMA, and the kernel itself.

td-sshd is a separate, deliberately narrow credential-changing boundary
(`td-ssh/DESIGN.md`). It starts as root, switches its pre-auth worker
to the locked `sshd` privilege-separation identity, and switches authenticated
sessions to their target account without going through td-login, through a
credential switch of its own that `td-ssh/DESIGN.md` §4 states. It has only
Ed25519 public-key authentication: password, interactive, host-based and
forwarding paths are code it does not have, not settings. This document does
not extend td-login's syscall or post-condition claims to td-sshd; the image
recipe instead pins its configuration, locked account, empty volatile chroot,
and a real unprivileged loopback login, and boot health reads a live pre-auth
worker's uid, seccomp filter and `no_new_privs` from `/proc`.
Before entering the verified deployment, firstboot validates its complete
root-owned account tables and publishes the server policy itself as root:root
mode-0600 `/run/td-sshd.conf`, renaming into place a temporary it created
exclusively without following a link, then writes the volatile cutover
record naming the effective console state (`td-authd/DESIGN.md` amendment 7).
Only the admitted UID/GID-1000 account name selects its SSH Match
block and the desktop allowlist also admits the forced-command
administrator. The policy's remaining bytes are compiled from the shared
source used by the realized `td-ssh-test`. The daemon requires this
configuration file explicitly; there is no optional include or fallback
configuration. A failed validation, boot ID read, or either write stops
boot before user processes. The desktop's SSH policy is fixed at boot.
Its primary account accepts Ed25519 keys from `.ssh/authorized_keys` in
the validated account home. An authorized peer can use that account and
read its files while the display is locked. Processes running as that
account can add keys. Screen lock and hardware enrollment protect the
local console and trusted input. Neither confers an SSH administrator
grant: the dedicated `td-admin` account requires its separately
provisioned key and forces the command interface specified in
`td-update/ADMIN.md`. Enrollment restarts the serial greeter alone. Root
SSH is refused in all profiles.

A server image's policy also names root-owned keys its volume's builder
provisioned (`TOKEN-LOGIN.md`, "SSH"), in both forms. Possessing one grants
the same session authority and nothing more. The account cannot change them,
and its render refuses a keys file the account could have written. Revoking
one takes a new persistent volume: a new image over the same volume keeps
these keys, and anything the account added to its own `authorized_keys`.
Keys a server's instance metadata offers (td-svc/DESIGN.md §10, "Instance
metadata") are root-owned too, grant the same, and live in volatile `/run`,
written each boot from the attached seed. Whoever can attach a disk can
therefore admit one: the instance's owner on a cloud, and physical access on
hardware, which can already boot a medium of its own (the image's Secure Boot
is off) and read a server's unencrypted volume. That holds for a live medium
too, whose provision is unsigned like the seed's keys: the medium the person
chose to boot is all that vouches for either. Removing the key from
the seed, or the seed, revokes it at the next boot, except on a devbox
(td-forge/DEVBOXES.md), whose volume's builder marked it so that the
keys a seed last offered persist, root-owned, and still admit the
account on boots without one (`TOKEN-LOGIN.md`, "SSH"). There a key is
revoked by a seed that offers keys without it, or by root removing the
copy; a seed that offers none, or no seed, keeps the copy. With no seed, a server whose
firmware's DMI names EC2 takes them from the instance metadata service instead
("Cloud metadata"): the account that launched the instance admits one with its
key pair, fixed for the instance's life. On Azure, whose firmware's chassis
asset tag names it, whoever set the SSH keys the VM was created with admits one.
On GCE, which its product name names, whoever may set the instance's metadata or,
unless the instance blocks it, its project's admits one, by naming the image's
primary account; a key for any other user, an expired one and, where OS Login is
on, every one is refused. A forge there takes none.
The boot-health login uses a fresh volatile key for the unprivileged UI account,
but its root-owned authorization line is constrained by `restrict` and
`from="127.0.0.1"`; possession of that key cannot create a network-reachable
login. Root has no SSH login, and no other interactive one: its password
field is `!` (`td-login/THREAT-MODEL.md#authentication-policy`) and
td-login is no administrative path
(`td-login/threat-model/privilege-drop.md`). The
disposable, unenrolled td-vmm volume is preseeded with a loopback-restricted
root public key in the persistent authorization file and a root-only
matching private fixture; under the autotest token boot health reads
both, never rewriting live authorization state, and requires the daemon
to refuse that key (`td-login/threat-model/real-image-proof.md`).

The resource boundary is also an asset. The application identity must enter
its delegated session cgroup before it loses root, otherwise a
later unprivileged td-jail cannot move its child into a sibling per-instance
leaf: cgroup v2 requires write authority at the source/destination common
ancestor.
The human UID 1000 selects `td-user-1000/session`; the Flathub runtime
account, UID 998, selects `td-runtimes/session`; the ledger's application
UIDs, 65536 through 98303, select `td-app-UID/session`, and its sandbox
and workspace UIDs, 98304 through 163839, `td-workload-UID/session`. Every
other non-root UID has no delegation and joins nothing. Started through
`exec-service-as`, such an account is a system service's, `audio` say,
which stays in the td-svc leaf its unit placed it in, so its having none
is not said; through any other path it is still diagnosed. Firstboot
prepares only the installed, durably reserved application accounts'
cgroups and, on the desktop, the runtime account's at sysinit, and a
sandbox or workspace account's when root allocates or prepares it,
as specified in `td-authd/DESIGN.md`; this selector alone activates
nothing.
The root-configured td-authd application launcher, and its workspace
launch intake for a sandbox's or workspace's account, make a failed
placement fatal before workload code runs, as the terminal launcher does
for the human session. Its active-account admission and post-switch
checks are specified in `td-authd/DESIGN.md`; it uses this existing
service-only credential path.

The human's files reach an application account only through a directory
grant (WORKLOADS.md, "Grants"), and asking for one takes the human's
kernel credentials at the compositor control socket, no PIN, token or
secure attention (td-authd/DESIGN.md, "Grant requests"). So any program
running as UID 1000, not only td-software, can grant any directory of
the home outside the reserved and sensitive trees, read-only or
writable, to any application account the human owns, a networked one
such as Firefox's included, from that account's next launch. Such a
program already reads and writes those files itself, so a grant gives it
no authority it lacked; what it adds is a second party that holds them.
A read-only grant lets that account read the directory and send it over
its network. A writable one also lets the account change what the human
later runs or trusts: a granted repository's `.git/hooks`, its build
scripts, a `Makefile` or a script the human executes, so an escaped or
hostile application can turn a writable grant into code running as the
human. Same-UID isolation is not claimed, as for `.ssh/authorized_keys`
above.

The same holds for a sandbox's account (`tdw<uid>`) once the ledger
holds it: any program running as UID 1000 can grant it any such
directory, read-only or writable, and give it the host's network
namespace, which reaches the network, every service listening on the
host's loopback, abstract-namespace AF_UNIX sockets and netlink,
through the same socket, credentials and writer. That is the same
trust class: the program already holds the human's files and the
host's network itself, and a grant adds a second party holding them,
with the writable grant's way back into what the human runs. Only the
primary human's session may ask, since a grant's source is that
human's home. A grant does not make the account, which allocation
alone does, so grants spend none of the ledger's sandbox rows; they
spend the grant table's sandbox and workspace budget instead, half its
rows and bytes (td-authd/DESIGN.md, "Workload grant table"), so such a
program can use it up, refusing further sandbox grants until the human
revokes some, but cannot crowd out an application's. Nor can a request
set an application's network, which the application's declaration
fixes. A sandbox's grants and network take effect at its launches
through root's workspace intake, its directory views executable by its
account's kind (td-authd/DESIGN.md, "Workspace launch intake"), the
only way a sandbox runs.

That intake is reachable by every program running as UID 1000, its
socket the human's at mode 0600 and its peer check the kernel's
credentials, with no PIN, token or secure attention. Such a program can
start a shell or a command of its choosing in any sandbox the ledger
holds, as that sandbox's account, with its grants and network, and
speak to it over the connection; change those grants and that network
as the grant request above can; create a sandbox under any name that is
not held, a creation over a sandbox holding files or grants being
refused `exists`, so a creation destroys nothing; and delete any
sandbox, which clears its grants and empties its home.
That is the same trust class as the grant request: the program could
already grant the sandbox those directories and that network, and holds
them itself; what a launch adds is code it chooses running as the
sandbox's account, which can do no more than the account already may,
and the writable grant's way back into what the human runs is the
grant's, not the launch's. A deletion destroys what the sandbox's home
held, which no program of the human's could reach before: the human's
programs act for the human, and the human may delete a sandbox. A
creation adds a permanent ledger row, so such a program can spend the
sandbox rows, half of the sandbox and workspace rows, by cycling names,
after which a new sandbox is refused for good, but not crowd out a
workspace's row or an application's (td-authd/DESIGN.md, "Workload
account ledger"). The intake creates workspace slots too (WORKLOADS.md
step 8), so such a program can spend the workspace rows, but root admits
only td-agent's own slot names for them, so it can make td-agent's
slots before td-agent does, which td-agent adopts, and not deny it one
unless an earlier deployment's sandboxes already hold `WORKLOAD_ROWS`.

The same program can create, delete and start an instance in any
workspace slot, with any plan root admits of the human's home: any
directory a grant may name, read-only or writable by its role, and
td-agent's own repositories, object stores and conversation scratch
trees, td-agent's own state that no grant reaches, each in its one role;
deleting a slot ends every process its account runs and empties its
home and scratch tree, so such a program can end another conversation's
instance's leftovers and destroy what its slot held. That is the same
trust class as request `2c` and td-ctl: the program already reads and
writes everything a plan can name, td-agent's trees among them, as the
human, and what an instance adds is td-agent's tool host, root's fixed
entry, running as the slot's account with those directories, whose
writable ones are the same way back into what the human runs as a
writable grant's (below). A plan also holds the slot account's views for
as long as its instance runs, so such a program can keep a directory
from another instance of the same slot at the other access until its
own ends, and fill a slot's 32 instances and the 128 in all, but not a
sandbox's launches.
At most 148 connections are served at once, at most 16 of them sandbox
launches and 128 workspace instances, so such a program can hold the
intake's launches up until its shells and instances end and its other
verbs for as long as each takes, but not an application's
launch. Root admits only the request's fixed grammar, writes the jail's
spec itself and runs only td's own td-sandbox relay in the jail, with
the shell root names or the command the request names inside it, or
td's own td-agent with td-txt beside it and the arguments the request
names; a request names no environment, descriptor or spec, and a path
only as a grant row the writer validates or a plan entry root
validates. The account a sandbox or slot runs as cannot reach the
intake: its socket's mode admits the human alone, and the peer check
refuses any other uid.

A writable grant is what lets a sandbox reach back into what the human
runs, and its view's execute permission does not bear on that. The
account can write scripts, git hooks, Makefiles, build files and
entries in the human's `~/bin` or `.local/bin`, were the human to grant
those, into a writable view; through the idmap the files land on disk
owned by UID 1000, as if the human had written them, and run with the
human's authority when the human later runs them outside any jail. The
view's nosuid keeps a setuid or setgid bit from taking effect within
the view, not when the human runs the file from its own path. Only the
grant decides this; the human's later runs are not confined.

The intake admits the human's kernel credentials. Applications, sandboxes
and confined td-agent workspaces and reviews run as separate accounts,
which fail that peer check. Their jails also exclude `/run/td-authd` and
the compositor control socket: td-jail reserves `/run` from workspaces by
path and alias, and applications receive only the public Wayland socket.
An unconfined td-agent workspace, and a command the desktop prompt runs
with `run_command`, deliberately run as the human with no jail and can
reach both authorities: each can grant, launch, empty and delete as the
human's own programs can (above), in a command a model wrote after
reading text that can be hostile. The human's rules, the classifier and
the human's answer on a card come before it, and none of them is a
boundary once it runs (WORKLOADS.md, "The decision"). Root's grant writer
still refuses a
source not owned by the human or reached through a link.
