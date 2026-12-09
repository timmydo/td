# Privilege can only be dropped, never gained

One section of `td-login/THREAT-MODEL.md`, which holds the scope, how
far principle 7 holds, the authentication policy and the index of
sections; read it first.

td-login is **never installed setuid-root**. `system-x86-64` packs it as
a plain `/bin` symlink into a store path, exactly like busybox; no step
in its recipe sets a setuid bit, and the crate's own confinement test
(`no_mode_this_crate_sets_carries_a_setuid_bit`) refuses one in the only
mode td-login itself ever sets.

That is a promise about packaging, so it is *checked* in two places
rather than assumed:

- The recipe's shape check inspects the **packed artifact** and refuses
  a build whose `/bin/td-login` carries a setuid or setgid bit. The
  crate's own tests cannot see this — they only see modes td-login
  constructs, never the one the packer left on the file.
- `creds::may_switch` requires **all four uid columns** to be 0, not
  just the effective one. Under a setuid-root exec the real uid stays
  the caller's while the effective one is 0, so an "is the effective uid
  0" gate would admit an unprivileged caller — and since `exec-as` takes
  the forced policy path (`td-login/THREAT-MODEL.md#authentication-policy`),
  that caller would reach root *without authenticating*. The two checks
  are independent: one would have to fail silently and the other be
  edited for the boundary to move.

It follows that:

- A1 cannot use `exec-as` or `exec-primary` to become another user.
  `creds::may_switch` refuses a caller that is not root in every uid
  column, and the kernel would refuse the syscalls anyway; the check
  exists so the failure is a named diagnostic rather than an `EPERM`
  from somewhere in the middle of a switch.
- So no td-login front end is an administrative path: each drops
  privilege, and only root's use of one changes credentials. td ships no
  `su` (`applications/privilege-separation.md#elevation`): root-run
  boot-health probes use `exec-primary`
  (`td-login/threat-model/environment.md`,
  `td-login/threat-model/real-image-proof.md`); a stale `/bin/su` link
  or `td-login su` reaches usage and exit 2, and the image's shape check
  refuses a packed `/bin/su`.
- `exec-as`'s program and argument tail, which in a setuid program would
  be an escalation surface (choose the program root runs), are inert:
  only root can change credentials, and root can already exec anything,
  as an account naming itself can exec what it runs as itself. Its
  grammar has no options and a mandatory `--`, so no argument word is
  ever consumed as one.
- A switch to the credentials already held is a no-op — `apply` returns
  early when the kernel's view already equals the target — so it attempts
  no privilege change. An account naming itself reaches it and runs its
  program as itself; a td image's locked root is refused
  (`td-login/THREAT-MODEL.md#authentication-policy`). The session-cgroup
  join is independently idempotent: a same-user invocation already in
  the leaf performs no write.

This is why the crate is `#![deny(unsafe_code)]` with a three-syscall
exception rather than a program with a carefully audited setuid entry
point: the entire "gain privilege" half of a traditional `su` does not
exist.
