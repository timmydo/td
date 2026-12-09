# Environment, and what the session inherits

One section of `td-login/THREAT-MODEL.md`, which holds the scope, how
far principle 7 holds, the authentication policy and the index of
sections; read it first.

A3 controls the environment td-login is handed. For a **login session**
(`login`) that environment is discarded: the session
starts from `PATH=/bin`, plus `HOME`, `SHELL`, `USER`, `LOGNAME` derived
from the account database, plus `TERM` carried through because the
terminal type is a property of the terminal, not of the caller. `login
-p` preserves the rest on the caller's explicit say-so — it is a flag
only root can reach, and root already owns the machine.

No front end other than root's `login -p` keeps the caller's
environment. The root-run boot-health probes run through
`exec-primary -- /bin/sh -c '…'` under the rule below: the probe's
shell inherits only the five identity variables, starts in `/` rather
than the caller's directory, and sees the account's `SHELL`.
`system-x86-64`'s
`every_primary_probe_reads_only_what_it_assigns_or_its_identity` holds
every such body to reading only `HOME`, `USER`, `LOGNAME` and `PATH`
or a variable that a bare top-level `NAME=value` statement of the body
assigned first, and to never reading `SHELL`. It is a conservative scan
of the shell's own parameter reads, not a shell: an assignment inside a
subshell, substitution, group or conditional, or as a command prefix,
does not count, and a body using a construct it does not model —
`eval`, `.`, `[[`, a function, a `for` list, a here-document, `${!…}`,
any name inside `$((…))` (td-sh evaluates one recursively), a program
runner such as `env` or `exec` given an operand that expands, or a
shell's name anywhere but as `which`'s operand without exactly `-c`
and one literal script that holds no `$` and passes the same scan —
fails the test. A program the body runs that reads its environment
sees only what `exec-primary` gave and the body exported.

For **`exec-as`, `exec-primary` and `exec-service-as`** the environment
is discarded ENTIRELY — these are the only front ends where nothing at
all of the caller's survives, `TERM` included, and each starts in `/`.
What they start is a SUPERVISED DAEMON or a root-run probe, whose
environment ought to be a property of its unit or script; td-svc has
no `env=` key to make it one, so preserving would hand a long-lived
unprivileged service whatever the supervisor happened to inherit from the
boot path — undeclared, and not necessarily the same on a restart as on
the first boot. Discarding is also the direction A3 argues for: these are
the front ends whose caller is a root supervisor and whose target runs
indefinitely, so anything carried across is carried into every restart
too.

`TERM` is the exception to the exception and is worth stating, because
the login rule above justifies keeping it. There it is right: the
terminal type is a property of the terminal rather than of the caller.
A daemon has no terminal — td-svc gives a unit with no `tty=` a null
stdin — so `TERM` there is not a terminal's property but the
supervisor's, and it is exactly the kind of value that quietly changes a
program's output between one boot and the next. So the session gets the
five identity variables and nothing else.

`PATH` is `/bin` in all cases. td images have no `/usr` and no `/sbin`;
`/bin` is a pure symlink farm into `/td/store`. A relative or
attacker-influenced `PATH` reaching a root session is the reason this is
set rather than inherited.

Those overrides are **final, not advisory**, which takes one deliberate
step: `environ` is a plain array and `execve` never deduplicates it, so a
caller may pass `PATH` twice. An override that patched only the first
occurrence would leave the second — and the map `Command` builds keeps
the LAST, so the caller's copy would win every one of the five. So
`environment` collapses each name to its first occurrence (what
`getenv(3)` answers with, so the session sees what it would have seen)
before applying the overrides, and `set` removes every entry for a name
before appending its replacement.

Not defended: td-login does not reset `umask`, because safe `std` has no
`umask` API and the syscall is not worth the surface. The session
inherits PID 1's `022`; `/etc/profile` is the place to change it.
