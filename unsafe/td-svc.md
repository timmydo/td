# `td-svc` — the service supervisor

One surface record of `UNSAFE.md`, which holds the rule and the
roster; read it first.

The `td-svc` service supervisor, whose one `syscall2` body in
`td-svc/src/sys.rs` carries EXACTLY ONE syscall — `kill(2)` — reached
only from the single `send_signal` in `supervise.rs`. Shelling out to
the uutils `/bin/kill` instead would trade an `unsafe` block for
something worse. The supervisor's ability to stop ANYTHING would become
a runtime dependency on a third-party multicall existing at an absolute
path and reading `-<pgid>` as a process group rather than as a flag,
with nothing tying the two together — dropping `kill` from the image's
applet list would leave every `stop`, every `restart` and the whole
ordered teardown silently unable to signal, with no build-time
complaint. It would also cost a `fork`+`exec` per signal on the shutdown
path and skip td-svc's own stop-path tests on any host lacking
`/bin/kill`, so the code most needing coverage would be the code least
often run. Deliberately NOT in that surface: `killpg(2)` (it is
`kill(2)` with a negated argument), the `rt_sig*` family (td-svc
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
The listeners `listen=` passes and the runtime directories
`services-prepare` makes add no call either: the `leaf-exec`
trampoline binds with `std::net::TcpListener` and places each listener
through `Stdio`, and `services-prepare` uses std's `mkdir`, `fchown`
and permission calls on a descriptor opened `O_NOFOLLOW`. The power
button watcher (`td-svc power-button`, `button.rs`) adds none: it reads
whole `input_event` records from `/dev/input` with `std::fs::File` and
asks for `poweroff` over the control socket.
`send_signal_has_one_borrower_and_it_kills_a_checked_pid` holds oom.rs
to that one call and every other module but supervise.rs to none.
`td-svc/DESIGN.md` is its normative specification, recording both that
and the invariants no compiler checks (no `pre_exec`, liveness read from
`/proc` rather than inferred from an exit status, and a console that is
neither skippable nor indefinitely delayed).
