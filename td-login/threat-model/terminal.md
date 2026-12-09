# The terminal

One section of `td-login/THREAT-MODEL.md`, which holds the scope, how
far principle 7 holds, the authentication policy and the index of
sections; read it first.

`login` gives the terminal to the user it logs in: `chown` to
uid:gid and `chmod 0600`, so the *next* session cannot read the
previous user's terminal.

That `chown` is the sharpest edge in the program. A3 chooses what is on
fd 0; a `login` that blindly chowns "whatever fd 0 is called" hands the
target user ownership of any file the caller can open — `/etc/passwd`,
a store path, a device node. td-login therefore validates before it
chowns, and treats a failed validation as "do not chown" rather than
"do not log in":

1. Resolve fd 0 through `/proc/self/fd/0`. No path is accepted from
   argv — busybox `login`'s `-h HOST` and friends never name a file
   here.
2. The resolved path must be under `/dev/`, with every remaining
   component a plain name (no `.`, `..`, or empty component).
   `/dev/../etc/shadow` starts with `/dev/` and is not a device.
3. The *open file* must be a character device. A regular file, a
   directory, a socket, or a pipe is refused.
4. The named path and the open file must be the same object — same
   device and inode. This is what rejects a `/proc/self/fd/0` that
   resolves to a name someone has since re-pointed.
5. That object must be this process's **controlling terminal**: its
   `rdev` must equal `tty_nr` from `/proc/self/stat`. Without this step
   `/dev/null` — a character device, correctly named, under `/dev` —
   passes 1–4 and gets handed to the user. A caller with no controlling
   terminal (`tty_nr` 0) is not an error: there is simply nothing to
   hand over.

A failed check means *do not chown*, not *do not log in*. Refusing the
session over a terminal-ownership detail would brick the console for a
cosmetic property; the caller warns and continues.

The two writes are ordered `chmod` then `chown`, and the pair is not
atomic. If the `chown` fails, the terminal is 0600 and still root's —
the session about to start cannot read or write its own console, which
is a *worse* outcome than not having touched it. So a failed `chown`
puts the previous mode back (read off that same inode before the first
write) and the warning then means what it says: nothing was handed
over. If the restore itself fails, that is said too, because at that
point the console really is unusable and the warning is the operator's
only notice. The order is `chmod` first on purpose: `chown` first would
leave a window in which the terminal is the user's with the *old*,
group-readable mode. That reasoning is for a grant; the console
refusal's hand-back to root writes `chown` first, for the reason
`td-login/THREAT-MODEL.md#authentication-policy` gives.

Residual risk, accepted and stated: steps 2–5 read the filesystem more
than once, so a sufficiently fast attacker who can create entries in
`/dev` could in principle swap the object between the check and the
`chown`. On a td image `/dev` is a root-owned devtmpfs and `login` runs
as root out of PID 1's respawn, so there is no unprivileged writer to
race with. Closing it properly needs `fchown` on the borrowed
descriptor, which safe `std` does not expose.

Also not done: ownership is **not** restored when the session ends —
td-login `exec`s the shell and is gone. getty re-runs `login` on the
next session, which re-chowns; a terminal between sessions stays owned
by the last user. That matches busybox and util-linux.
