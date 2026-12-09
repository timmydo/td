# `td-login` — the credential multicall

One surface record of `UNSAFE.md`, which holds the rule and the
roster; read it first.

The `td-login` credential multicall (`login` and the `exec-*`
subcommands; there is no `su`), whose one `syscall2` body in
`td-login/src/sys.rs` carries EXACTLY three syscalls —
`setgroups(2)`, `setgid(2)`, `setuid(2)` — issued once each, in that
order, from the single `creds::apply`, which then re-reads
`/proc/self/status` and refuses to `exec` unless the kernel agrees with
what was asked for. This one is NOT reachable through safe `std`:
`CommandExt::groups` is unstable (`feature(setgroups)`), so the only
stable behaviour drops every supplementary group, and `std` applies
credentials in a forked child where nothing can read back what took — and
the readback is the defence, because a `setuid(2)` issued before
`setgroups(2)` starts a working session that silently keeps the previous
holder's groups. Deliberately NOT in that surface:
`getuid`/`getgid`/`getgroups` (`/proc/self/status` answers all three and
has to be read anyway), `setresuid`/`setreuid` (a second way to set the
same thing is a second way to get it wrong), `execve` (safe
`CommandExt::exec`), and `umask`. `td-login/THREAT-MODEL.md` is the
normative specification for that crate and its confinement tests assert
what it says — including the ORDER of the three calls, which no compiler
checks; a fourth syscall, or relaxing the fail-closed authentication
policy, is an amendment there AND here.

Before those credential calls, uid 1000 attempts to join its fixed delegated
session cgroup through safe filesystem writes and exact `/proc/self/cgroup`
readback. Failure is diagnosed without withholding the console; td-jail still
fails closed unless the placement succeeded. No caller selects the path, and
this adds no syscall to the unsafe roster.
