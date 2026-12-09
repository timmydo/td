# The core invariant: ordering, and then proof

One section of `td-login/THREAT-MODEL.md`, which holds the scope, how
far principle 7 holds, the authentication policy and the index of
sections; read it first.

The bug class this program exists to not have is **partial credential
change**. Every one of these is a real, historical escalation:

- `setuid(2)` before `setgroups(2)`/`setgid(2)` — after the uid drops,
  the process no longer has `CAP_SETGID`, so the group changes silently
  fail and the session keeps the *previous* holder's groups.
- Not calling `setgroups(2)` at all when the target has no
  supplementary groups, leaving root's set attached to an unprivileged
  uid.
- Ignoring a return value. `setuid(2)` can fail (RLIMIT_NPROC); a
  program that carries on has kept uid 0 and is about to `exec` the
  user's shell with it.
- Checking the uids and stopping there. A capability is a credential
  too. The kernel normally clears the permitted and effective sets when
  every uid leaves 0, but `SECBIT_NO_SETUID_FIXUP` turns that off — and
  unlike `SECBIT_KEEP_CAPS` it survives `execve`, so an ancestor can set
  it and every descendant inherits the changed rule. Under it,
  `setuid(1000)` produces a *perfect* four-column readback and a full
  `CapEff`.

td-login answers this in three layers.

Before Layer 1, `session::enter` performs one non-credential root operation:
for uid 1000 it writes its own pid to the fixed
`/sys/fs/cgroup/td-user-1000/session/cgroup.procs` and requires
`/proc/self/cgroup` to read back exactly `0::/td-user-1000/session`. Root
sessions do nothing; application UIDs select their canonical
`td-app-UID/session` path, sandbox and workspace UIDs
`td-workload-UID/session`, and the runtime account `td-runtimes/session`.
Other nonroot UIDs have no configured delegation and do nothing here
either; the diagnostic is withheld only for a service account's
`exec-service-as`.
No argv or account-database path field selects the path. This uses safe
filesystem I/O
and does not widen the unsafe surface. It must precede `creds::apply`; after the
uid drop, a process still outside the delegated subtree cannot acquire the
common-ancestor permission needed to enter it.

Placement failure is diagnosed but does not withhold a login session. The
cgroup is an application-resource boundary, not credential authority, and the
serial console must survive a failed delegation setup. td-jail independently
requires the delegated root and exact child membership before release, so an
unplaced session can use the console but cannot launch an application while
claiming resource enforcement.

**Layer 1 — one site, correct order.** `creds::apply` is the *only*
function in the crate that changes credentials, and it does so in this
order, checking each return value:

1. `setgroups(2)` — the full supplementary set, while still root.
2. `setgid(2)` — the primary group.
3. `setuid(2)` — last, because it is the call that removes the
   privilege the other two need.

`Credentials` cannot be constructed without all three of uid, gid and
group list, so "forgot to set the groups" is not a reachable state.

**Layer 2 — a post-condition, not an assumption.** After the three
calls, `apply` re-reads `/proc/self/status` and asserts the kernel's own
view: all four uid fields (real, effective, saved, filesystem) equal the
target uid, all four gid fields equal the target gid, the supplementary
set equals the requested set exactly, and — when the target is not root
— `CapPrm`, `CapEff` and `CapAmb` are all empty. Two capability fields
are deliberately NOT checked. `CapBnd` is a *bounding* set, not a held
privilege. `CapInh` survives the uid drop but grants nothing until an
`execve` of a file carrying inheritable file capabilities, and td ships
none — they are xattrs, and NAR does not carry them; it is also
routinely non-zero for ordinary processes, so requiring it empty would
refuse real sessions to defend against a conversion that cannot happen
here. `CapAmb` is the set that needs no file capability, and it *is*
checked. Only then does
the caller `exec`. A partial switch therefore *cannot* reach a shell — it
fails closed with a diagnostic naming what did not take. This is the
defence that does not depend on having reasoned correctly about
Layer 1.

**Layer 3 — the confinement tests.** `main.rs`'s `confinement` module
asserts against the crate's own source that there is exactly one
`syscall2` body, exactly one scoped `#[allow(unsafe_code)]`, exactly the
three credential syscall numbers, and exactly one call site for each of
`setgroups`/`setgid`/`setuid` — all inside `apply`, in that order. It
also asserts the crate never uses `CommandExt::uid`/`gid`/`groups`, so
there is no second, unverified credential mechanism, and that the only
two file modes it ever writes are the pinned `TTY_MODE` and a mode read
back off the same inode (`td-login/threat-model/terminal.md`), so no
path through this program can set a setuid bit. The compiler cannot
check any of that.

## Why raw syscalls rather than `Command::uid()`

`std`'s pre-exec path applies credentials in the correct order, but on
stable Rust `CommandExt::groups` is unstable (`feature(setgroups)`), so
the only reachable behaviour is `setgroups(0, NULL)` — every
supplementary group dropped. That is safe but not faithful: a user in
`wheel` would silently lose it. More importantly the changes happen in a
forked child that then execs, so there is no moment at which td-login
can *verify* them; Layer 2 would be impossible. Three confined syscalls
in our own process buy the fidelity and the proof.

The cost is recorded as a target-side `unsafe` exception
(`unsafe/td-login.md`), and it is exactly three syscalls through one
`syscall2` body.

## Single-threadedness

The raw syscalls change the calling *thread*'s credentials; glibc's
wrappers broadcast to all threads. td-login never starts a thread, and
`apply` refuses to proceed unless `/proc/self/status` reports
`Threads: 1`. If a future change introduces a thread, this check turns a
silent partial switch into a refusal.

## Dependence on `/proc`

Layer 2 requires `/proc`. If `/proc` is not mounted, `apply` fails and
no session starts. This is deliberate: an unverifiable credential switch
is refused rather than trusted. On a td image `/etc/inittab` mounts
`/proc` at sysinit, long before any tty session.
