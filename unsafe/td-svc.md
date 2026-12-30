# `td-svc` — the service supervisor

One surface record of `UNSAFE.md`, which holds the rule and the
roster; read it first.

The `td-svc` service supervisor, whose one `syscall2` body in
`td-svc/src/sys.rs` carries EXACTLY ONE syscall — `kill(2)` — reached
only from the single `send_signal` in `supervise.rs`. Calling td-util's
`/bin/kill` would make service shutdown depend on the applet's presence
at that path and its parsing of `-<pgid>` as a process group. Dropping
`kill` from the image's applet list could break `stop`, `restart` and
ordered teardown without a build-time error. Each signal would also
cost a `fork`+`exec` on the shutdown path. Hosts lacking `/bin/kill`
would skip td-svc's own stop-path tests. The surface excludes `killpg(2)`
(it is `kill(2)` with a negated argument), the `rt_sig*` family (td-svc
installs no handlers, and DESIGN.md §5 turns on there being none),
`getpid`/`getpgid`/`getsid` (`/proc` answers those, and I3 requires
reading it anyway), and `waitpid` (`Child::wait`/`try_wait` cover it). A
SECOND syscall is an amendment here; `td-svc/src/main.rs`'s confinement
tests assert the roster and its one value-pinned number, the whole
`asm!` block including which register each argument lands in, that the
crate names the unsafe lint exactly twice, that the entry point is
private to `sys.rs` and named nowhere else, that `send_signal` is the
wrapper's only caller, and that NOTHING imports out of `sys` — an alias
would give the one audited call a name none of those scans looks for.
`sys.rs`'s own tests then issue the syscall, because every assertion
above is about source TEXT and a `kill` that returned `Ok(())` without
issuing anything satisfies all of them.

Everything else td-svc needs is reachable through safe `std`, which is
what keeps that surface at one. That includes cgroup-v2 delegation: PID
1 mounts the hierarchy through the audited mount applet, while td-svc
creates cgroups, enables controllers at the root exception, and changes
ownership through safe filesystem APIs. This includes the `cpu`,
`memory`, and `pids` controllers; no controller operation adds an unsafe
call. The early OOM killer (`td-svc oom-watch`, `oom.rs`) adds no call
either: it kills a whole instance leaf by writing `1` to its
`cgroup.kill`, and one process of a `session` leaf through the same
`send_signal`, with `SIGKILL`, to a pid above 1 whose start time it has
just read back.
The power button watcher (`td-svc power-button`, `button.rs`) adds
none: it reads whole `input_event` records from `/dev/input` with
`std::fs::File` and asks for `poweroff` over the control socket.
`send_signal_has_one_borrower_and_it_kills_a_checked_pid` holds oom.rs
to that one call and every other module but supervise.rs to none.
`td-svc/DESIGN.md` is its normative specification, recording both that
and the invariants no compiler checks (no `pre_exec`, liveness read from
`/proc` rather than inferred from an exit status, and a console that is
neither skippable nor indefinitely delayed).
