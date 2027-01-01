# `td-sh` — the shell

One surface record of `UNSAFE.md`, which holds the rule and the
roster; read it first.

The shell confines thirteen Linux syscalls to one instruction in
`td-sh/src/sys.rs`, and a fourteenth, `rt_sigreturn(2)`, to the
trampoline its one signal handler returns through. The `umask` and
`trap` builtins and process guards use `umask(2)` and `rt_sigaction(2)`,
and `rt_sigaction` also installs that handler. An interactive shell uses it
for the keys and a script for the signals its traps answer. A shell can
also use it for a catchable signal it ignores when starting a program
with the default. The line editor uses three value-pinned `ioctl(2)`
requests. `read -t` and waits an interrupt can end use `poll(2)` on one
descriptor.

`ulimit` uses x86-64 `prlimit64(302)` with PID zero and a typed
resource (CPU, file, data, stack, core, processes, descriptors or address
space). Exactly one pointer is present per call, to the two-u64 C layout
for the soft and hard limits. The main interpreter can set its own limits
while it is the sole shell environment. The kernel enforces the new
limits immediately and child processes inherit them on fork and exec.
A guard counts each live thread-backed shell environment through its
teardown. These environments and any main shell sharing the process with
one can query limits. A change in either context returns an error and
directs the caller to launch a separate shell process with `sh -c`.

For a foreground external command, an interactive shell that owns stdin's
terminal (`TIOCGPGRP`, 0x540f, returns its PID) and retains child exit
statuses starts a fresh group with `CommandExt::process_group(0)`.
`TIOCSPGRP` (0x5410) on fd 0 hands the terminal to that child or back to
the shell. Around this ioctl `rt_sigprocmask` blocks SIGTTOU (22) on the
caller and restores the prior eight-byte mask. The exact-child
`wait4` can request stops (WUNTRACED, 2) or poll background changes
(WUNTRACED | WNOHANG | WCONTINUED, 11). A stopped child stays waitable.
`fg` restores its terminal modes and foreground ownership before resuming
it. `bg` resumes it in place. Five signals can be sent: SIGTERM (15),
SIGCONT (18), SIGTSTP (20) and SIGTTIN (21) to the negative group ID of an owned
unreaped child whose PID exceeds one, and SIGKILL (9) and SIGTSTP to one owned
unreaped child. A program started with `&` at a prompt leads a group in the
same way. A prompt that leaves sends its stopped jobs SIGTERM and SIGCONT.

`wait4`, `kill` and a handover of the terminal to a child take no PID. They
are methods of `sys::OwnChild`, which only a spawn makes, and once its own
`wait4` has seen the child end they signal nothing and hand nothing over.
So is `waitid(P_PID, pid, NULL, WSTOPPED | WEXITED | WCONTINUED | WNOWAIT,
NULL)`, which waits for such a change and collects nothing. It writes
nothing either: both of its pointers are null. Its fifth argument is why the
instruction has a fifth register, which holds zero for every call.

That look comes before the `wait4` for each program of a job with a holder.
Ctrl-C is for the program in front where that one lives through it, and for
the job where it dies of it. A program that ended with a status of its own
says neither, as the key can have come when it was ending, which the kernel
then drops. So the shell asks `/proc/PID/stat` whether SIGINT is caught or
ignored: of each running program when the holder reports the key, and of
one that has ended while it still has its PID. One that does neither has
not answered the key, and the job ends by it.

A prompt's pipeline, subshell or other asynchronous list runs on interpreter
threads, and has no one process that lives as long as it does. The shell
starts itself through `/proc/self/exe` with `td-sh-holder` as argv[0] to
lead the group (`td-sh/src/group.rs`). It inherits a pipe on stdin, a pipe
on stdout and no environment, and runs nothing. It records SIGINT and
SIGTSTP with the handler below, ignores the signals meant for the job's
programs, writes one byte for each event, answers a byte on stdin after the
events before it, and ends at end of file. One such byte asks it to read one
from `/dev/tty`, which it opens itself, non-blocking: a thread of the job
that reads the terminal has it do so, as only the group in front may. It
ignores SIGTTIN, so the kernel refuses that read once the prompt is in front
again; one that something other than the shell sends to the group stops the
programs of the job alone. Four others have it ignore SIGTERM or SIGHUP, or
take the default back, as a `trap` of the job's own shell says. `TIOCGPGRP`
answers on the session's own terminal alone, which tells it from any other that
the thread may read. The job's programs join the group with
`CommandExt::process_group`. A program that joined after a Ctrl-Z was typed
is sent the SIGTSTP it missed. A thread that reads the terminal while the job
is in the background has the group sent SIGTTIN, as the kernel does where a
program reads, or fails with `EIO` where its shell ignores that signal. The
terminal goes to the holder's group until the job stops or ends. The holder is
killed and waited for once no program can join its group any more. Where no
holder can be started, and in every script, these lists share the shell's
group.

Anybody who may signal the holder can stop or kill it, so the shell waits for
nothing that it alone can give. Every 50 ms of a wait it reads the holder's
state from `/proc/PID/stat`, which it opens when it starts the holder, and
which, unlike `wait4`, does not collect one that has ended. A stopped holder
makes its job a stopped one. An answer that does not come is given up after ten
seconds, and a byte is not written to a full pipe. A program that a signal
stops after it has joined the group and before its `exec` blocks the thread
that starts it. The group is then sent SIGCONT, and SIGTSTP again once the
program has started if the job is to be stopped. Once a signal has ended the
holder, a program of the job that stops or that joins the group is killed.

An interactive shell that owns its terminal ignores SIGTSTP and SIGTTOU:
the keys stop its jobs and not itself. Its children get the default back as
described for `trap` below, and so does a program it becomes with `exec`.

The thread a shell starts with only waits for the one that runs it. It
blocks every signal that a trap may catch with `rt_sigprocmask` before it
starts that one, which first restores the prior mask. The kernel then gives a
signal to the shell's own thread, unless other threads run a part of a
pipeline or a job, so the handler has run before a `wait4` there returns the
child a key was meant for, or the `kill` that sent the signal.

The foreground command starts only once its group owns the terminal. `Command`
returns after the child has executed, so the shell spawns itself,
through `/proc/self/exe` and with `td-sh-launcher` as argv[0], in the
new group. The launcher waits for a byte on a pipe whose number is its
first operand; the shell writes it after `TIOCSPGRP`, and closing the
pipe unwritten ends the launcher. It then executes the command in place,
keeping the PID, and reports a refused exec itself. The pipe's end
crosses the spawn as one more descriptor mapping, and the launcher
adopts that one descriptor, by its number, in the startup import every
td-sh makes; the command's own stay where the spawn put them. The
handshake adds no system call, request or adoption. Where the launcher
cannot start, as without procfs, or the shell cannot vouch that the file
is an x86-64 ELF program or a `#!` naming one, the command is spawned
directly and may run before the handover. A file or interpreter the
shell may not read still goes to the launcher. A script found out by
`ENOEXEC` is then started behind the gate. A `pre_exec` hook that took
the terminal in the child would need new `unsafe` and be wrong: Ctrl-Z
between the handover and the exec would stop a child whose exec
`Command` is still waiting for, and hang the shell.

At startup, before starting an evaluator thread, the shell adopts
inherited descriptors above stderr into its numbered table. It checks
`F_GETFD` (1) for zero flags, sets `FD_CLOEXEC` (1) with `F_SETFD`
(2), and takes ownership once with `File::from_raw_fd`. Descriptors
opened by Rust already have close-on-exec set. The table retains the open
file description and its offset and locks across clones. The interpreter's
own procfs file descriptor numbers can differ from the shell numbers.

For a command with extra descriptors, the shell borrows file sources
whose numbered slot keeps its open description. It duplicates other sources
with `F_DUPFD_CLOEXEC` (1030), starting at 3 and skipping live destinations.
It duplicates in the same way its open working directory, where the child
can enter that only through `/proc/self/fd`.
The same operation probes a requested redirection number against the
current descriptor limit before committing it. Each transfer owns the
successful duplicate and closes it once. A fresh
thread uses `close_range(u32::MAX, u32::MAX, CLOSE_RANGE_UNSHARE)`
(flag 2) to obtain a private copy of the fd table. The range contains no
valid Linux descriptor. It installs the numbered duplicates with
`dup3(source, destination, 0)` and sets close-on-exec on explicitly
closed high destinations. A source already at its destination has its
close-on-exec flag cleared with `F_SETFD` (argument zero) in the
private table, including inherited fds above a lowered soft limit.
The worker only spawns or execs a command with
inherited standard streams. All prepared file owners remain with the
caller. A successful process replacement keeps the shell's PID. After a
spawn, the worker drops the standard child handle in the private table and
returns the child as a `sys::OwnChild`. It exits before the shell waits,
releasing its snapshot of other pipeline ends. The shell reaps the child
through that alone, with `wait4(pid, &status, 0, NULL)` for its positive
PID, retrying interruption. No new executable
or mounted procfs is needed for the descriptor setup. Startup discovery of ambient
descriptors uses procfs when mounted, or the POSIX range 3–9 before
procfs is available. A here-document up to Linux PIPE_BUF (4096 bytes)
fits in a pipe before launch. Larger documents require Linux 6.3 or
later for the no-exec seal, including in standalone builds. They use an
anonymous file created with `memfd_create("td-sh-here", MFD_CLOEXEC |
MFD_ALLOW_SEALING
| MFD_NOEXEC_SEAL)`. The shell adopts the new descriptor, writes and
rewinds the contents, then sets `F_ADD_SEALS` (1033) with
`F_SEAL_SEAL | F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_WRITE`. The bytes
and cursor survive exec independently of any shell thread. The scoped
File adoption also owns each successful close-on-exec transfer duplicate.

`umask(2)` cannot fail, so there is no `check()` on that path; what it
does is RETURN THE PREVIOUS MASK, and both wrappers are built out of
that. Reading is a set-and-restore (`umask(0)` then put it back),
because there is no reading syscall; and `umask_set` proves its own
effect by asking for the same mask a second time, which changes nothing
and returns what the first call left. That dance happens EXACTLY ONCE,
from `main` before the shell runs anything, and every later READ answers
from the shell's own record. The window it opens is the reason: for the
two instructions between clearing the mask and putting it back the
process has none at all, and pipeline stages stream concurrently — a
sibling stage creating a file in that window gets it world-writable, and
nothing about the file says why. `umask_set` holds that record across
its own install-and-readback for the same reason, or two stages setting
a mask interleave and each reads back the OTHER's.

What that does NOT close, and must not be read as closing, is a stage that
SETS a mask. `umask(2)` is per-PROCESS and a pipeline's stages are threads
of one, so `{ umask 000; … } | { …; : > f; }` really does create that file
world-writable — a window the length of a stage rather than of two
instructions, in the same direction and with the same consequence. It is
bounded to the pipeline (the mask is restored after) and it is a
divergence from every forking shell, which gives each stage its own. Real
isolation needs the mask applied per stage at each file creation, or
stages in processes of their own; neither is here, and the record above
is only sound for the read.

A BACKGROUND JOB is in that same paragraph and reaches further, because
it outlives the statement that started it rather than a pipeline.
`umask 077; { umask 022; sleep .05; } & umask 027; wait; umask` prints
0027 under bash and 0077 here: the job restores the mask it captured
when it was cloned, over the one the parent chose while it ran. Same
mechanism, same absent fix — a mask is per-PROCESS and these are threads
of one — and the same answer, which is a job in a process of its own.

A stage that sets NONE is a different matter and is closed: a clone
restores only a mask it actually CHANGED. A clone that put back the mask
it captured whenever it ended would reach into a SIBLING's lifetime:
`umask 022; { umask 077; sleep .2; : >a; } | sleep .1` would create `a`
as 0644, because the right-hand stage — which asked for nothing — would
restore 022 between the left one's `umask` and its file. The direction
is why it is not merely untidy: the file comes out more permissive than
the stage that created it asked for, and nothing about the file says so.

That readback is not ceremony: nothing observable distinguishes a mask
that did not take, since the wrong bits surface later as a file created
with permissions nobody asked for — the same argument that made
`losetup` re-read its read-only flag out of sysfs.

`rt_sigaction(2)` installs one of three actions, and the type system is
what holds the line: `Disposition` has exactly three arms, and no other
handler word is constructible outside `sys.rs`. `SIG_DFL` and `SIG_IGN`
run no code. The ignore is not shell bookkeeping. POSIX makes `trap ''
SIG` a real kernel disposition, INHERITED ACROSS `execve`, so it is the
half of `trap` that has to reach the children a script starts; recording
it in a table would leave `trap '' INT; long_job` interruptible and every
other shell's scripts wrong under this one.

The third, `Record`, installs the shell's one signal handler. A script can
then answer a signal with a trap and an interactive shell can notice
Ctrl-C. `record` adds one to the signal's own static `AtomicU32`, found by
a checked index. It takes no lock, allocates nothing and calls nothing,
so it may run on any thread between any two instructions. Its empty mask
allows another signal to interrupt it.

The kernel returns from a handler through a function the program
supplies, which on x86-64 is all of `restore`: `mov rax, 15` and
`syscall`, in a naked function because the kernel's frame must be at the
stack pointer when `rt_sigreturn(2)` is called. Those are the two
instructions, in the encoding, by which a debugger or an unwinder
recognises a signal frame. Its scoped `unsafe_code` allow is for the
attribute, and it holds no `unsafe` block. Only the kernel calls it.
`SA_RESTORER` says it is there. `SA_RESTART` has every system call but
the ones Linux never restarts go on after the handler: of those the
shell issues `poll`, which counts its remaining time itself, and the
sleeps and timed waits of `std`, which do the same. The holder's `poll`
returns to it instead, since the signal is what it waits for.

`trap 'action' SIG` in a script selects `Record` for a catchable signal
whose disposition the shell may change. The interpreter runs the action
on its own thread after the command during which the count moved, including
a whole pipeline. A foreground program finishes first. A caught signal
can interrupt `wait`, `read` or the opening of a fifo, giving that command
status 128 plus the signal number. An open or descriptor error keeps
its own status even with a trap pending. An untrapped SIGINT that kills a
foreground command ends the script even if another signal has an action
pending. A wait inside an action polls only for other signals that
can end that wait.

Deliveries of one signal before its action starts share that action.
The interpreter checks all pending signals again when the action
finishes normally, including another delivery of the same signal.
The action has its own conditions for `set -e`. A bare `exit` or a bare
`return` that leaves the action uses the status on entry to it. A
function called by the action handles its own `return`.

The script can still answer signals during its EXIT action. Once that
action finishes, `stop_catching` puts the signals the script still
catches back at their defaults before it waits for process substitutions
and background jobs. It leaves ignored signals alone.

Only the script itself runs signal actions. An interactive shell runs
only the EXIT action, including under `-i -c`. A clone shares the script's
process. Its own signal actions stay in its trap table, and the script
can still catch a signal sent during the clone's work. `sys::may_catch`
excludes SIGKILL and SIGSTOP, SIGCHLD for the reason below, the two
signals reserved by the C library, and signals that would recur on return
from the handler. The latter include processor faults that repeat the
faulting instruction and SIGTTIN and SIGTTOU on a restarted system call.

A signal received while reading the next line of script text from stdin
is answered after the next command, or at EOF before EXIT if there is
no next command. With a job or a pipeline running, the kernel may give a signal
to another thread of the shell, and the action can come one command
later. The kernel discards a signal while the process
has it at `SIG_IGN`. In a non-concurrent `( … )` or `$( … )`, `trap '' SIG`
installs that ignore immediately. It lasts until changed again or until
`Subshell::drop` restores the enclosing disposition. A concurrent clone
(a pipeline stage, background job or process substitution) installs its
own ignore only for the duration of a spawn.

At a prompt, `start_listening` installs `Record` for SIGINT and SIGQUIT
before the login profiles are read. At session end, `stop_listening`
restores the default for each key the shell may change and the operator
has not ignored. Ctrl-C can then end the EXIT action or the wait for jobs.

During a spawn, a child can need the default for a signal the shell
ignores. A guard can stand while the foreground waits for a program and
a background job or process substitution starts another one. A pipeline
stage or a job can also reset a `trap ''`. For a catchable signal,
`spawn_uninherited` uses `Record` until the spawn returns and then puts
back the old disposition. `execve` gives the child the default. The
shell therefore survives the signal without changing the mask that
`Command` passes to the child.

Job stops must reach the child even before `execve`, so the spawn uses
the default directly for those. The same holds for any signal excluded
by `sys::may_catch`. Even a temporary handler for a processor fault
could loop on the faulting instruction. `signal_set` refuses `Record`
for every excluded signal.

Inside a PIPELINE that install is deferred to the spawn rather than made
when `trap` runs, because a disposition is one cell the concurrent stages
share: a stage that installed its ignore would hand it to whatever a
SIBLING spawned at that instant, and — since each stage restores what it
SAW — two stages touching the same signal leave the parent holding one
forever, outliving the pipeline that caused it. So a stage records the
ignore and `spawn_uninherited` installs the SPAWNING stage's own intent
for as long as it takes to create the child, which is the only moment a
disposition is read. Nothing about `trap ''` reaching a script's children
changes; what a stage gives up is protecting ITSELF from the signal,
which a pipeline already gave up to the guard exemption below, for the
same reason. The set installed is the stage's whole ignore roster and not
just the two the guard moves, so `trap '' TERM` in a stage reaches its
children as bash's does; it also covers every signal the shell has
INSTALLED an ignore for, which the trap table alone cannot name — a stage
that CLEARS its parent's `trap '' TERM` no longer mentions TERM, while
the process is still holding it, and the child would inherit an ignore
the stage asked to be rid of. SIGCHLD is refused there as it is
everywhere, since ignoring it is POSIX's request to AUTO-REAP and would
cost the very status the spawn is about to wait for.

Three things confine the syscall beyond its three-armed argument.
FIRST, `action` is the one place an action is written out: the handler
and three zeros for the two that run no code, and for `Record` the
handler, `SA_RESTORER | SA_RESTART`, `restore` and an empty mask. The
word count is pinned because `sys_rt_sigaction` copies `sizeof(struct
sigaction)` through the pointer with no length negotiation, so a short
buffer is an out-of-bounds kernel write from code the compiler reads as
safe. The
struct is a plain `[usize; 4]` rather than a `#[repr(C)]` type so its
field ORDER is a tested function, as td-ui's winsize is: a handler
written at the wrong offset is a well-formed `sa_flags` and a disposition
left alone. SECOND, `signal_set` re-queries and REFUSES unless the kernel
agrees, the same argument as the mask above — a signal the kernel still
defaults on kills the shell at the moment the script was written to
survive it. THIRD, td-sh only ever changes a signal it found at `SIG_DFL`,
asked ONCE per signal and cached (dash's `sigmode`, and for dash's reason:
after the first change the process can no longer be asked what it started
with). The one exception is SIGTSTP, SIGTTIN and SIGTTOU around the spawn
of a job with its own terminal group: an inherited ignore gives way to
`SIG_DFL` for the child, unless `trap ''` asked for it, and is put back
after the spawn. The shell provides that job's control itself, and a job
ignoring SIGTTIN would read `EIO` in the background instead of stopping.
Every signal is asked at STARTUP rather than on first use, because
lazily is too late once stages run at once: a sibling's guard is an
ignore, and so is the one a sibling's spawn installs for the length of a
`fork`, and a stage resolving a signal inside either window would cache
POSIX's never-touch-this for a signal that started at the default — and a
cache is answered once and kept. `execve` resets every caught signal to
default, so a non-default
answer on first touch was installed by someone else — a parent that
ignored it, which is POSIX's rule that a signal ignored on entry cannot be
trapped or reset and is what makes `nohup` stick, or Rust's own runtime,
which ignores SIGPIPE and handles SEGV/BUS before `main`. The SIGPIPE case
is not academic: un-ignoring it would turn every `yes | head` into a dead
shell. SIGKILL and SIGSTOP are refused before the call rather than after
it, so every refusal that does surface is the kernel disagreeing about
something it could have done — and SIGCHLD is refused as well, though the
kernel would take it, because `SIG_IGN` there is POSIX's request that
children be AUTO-REAPED and would leave every external command reporting
`ECHILD` instead of its status.

`builtin::may_install` leaves an ignore inherited at startup in place
even when `trap` lists a non-empty action for that signal. A script can
replace its own `trap ''` with an action on a catchable signal, which
installs `Record`. SIGPIPE has a separate limit on inheritance.
`std::process::Command` undoes the runtime's ignore in every child it
spawns, so `trap '' PIPE` cannot carry that ignore into a child.

This surface PASSES POINTERS, which is why `options(nomem)` stays
absent: the option is a promise about the FUNCTION, not about today's
calls, and the kernel both writes the previous action through one
address and reads the new one through another — addresses that escape
only as integers, so a `nomem` promise could let the compiler keep a
stale buffer across the call or drop the one it is about to read.

Deliberately NOT in that surface: reading the mask out of
`/proc/self/status`'s `Umask:` field (real and safe, but it answers only
half the builtin, so it would buy a `/proc` dependency without removing
the syscall); `chmod`/`fchmod` (`std::fs::set_permissions` covers them);
`sigaltstack(2)` — this shell runs on no alternate stack. No handler
does more than count. All evaluation of trap text takes place outside
the handler.

An additional syscall or another `ioctl` request is an amendment here;
`td-sh/src/main.rs`'s confinement tests assert the roster and its
value-pinned numbers, that the five ioctl REQUESTS are value-pinned too
and named three times each — the declaration, the roster the gate checks
against, and the one wrapper that issues them — with the five refused
neighbours (`TCSETSW`, `TCSETSF`, `TIOCSWINSZ`, `TIOCSTI`, `TIOCSCTTY`)
absent from `sys.rs` entirely, since `TCSETS` mistyped as `0x5404` is
`TCSETSF` and the in-code roster cannot tell them apart, that the two
code-free handler words are pinned by value and named in `sys.rs` alone,
that `signal_set` checks `may_catch` for `Record` and which signals that
excludes, that the three actions, the body of `record` and the whole of `restore`
are as written and no other function is `extern "C"`, the whole `asm!`
block including which register each argument lands in and that
`options(nomem)` stays absent, that the crate names the unsafe lint only
at the root denial, three scoped allows and the forbids in the shared
allocation and hash map modules, that seven named modules are the
wrappers' only callers, that no module aliases OR IMPORTS OUT OF the
syscall module, that `syscall4` has exactly the admitted call sites and
that each passes the NAMED number rather than a bare literal (the number
reaches the kernel as an argument, so pinning the declarations alone
does not pin what is issued), that `sys.rs` carries no block comment — a
backstop for the shared comment strip in the one file that may hold
`unsafe`, since a `/* */` between two tokens changes nothing the
compiler sees — and that the scan COVERS every module `main.rs`
declares, whatever its visibility, since a module missing from that list
is one no other assertion can see, and that the pollfd length is pinned
in the SHIPPED build for the reason the termios and winsize lengths are.
`sys.rs`'s own tests then exercise the interfaces. Two are checked
against `/proc/self/status` — `Umask:` for one, the `SigIgn:` mask for
the other — `poll` is asked about a real pipe, whose readiness the
test controls from both ends, and a process of the test's own installs
`record`, receives SIGQUIT, SIGINT and SIGTSTP, and checks their separate
counts. `term.rs`'s test issues the `ioctl` against a descriptor that is
not a terminal and requires `ENOTTY` back, since
the gate has no terminal to ask. Every assertion above is about source
TEXT, and a wrapper that returned a plausible value without issuing
anything would satisfy all of them.

The shell shares td-util's mode and window-size requests and adds the two
foreground-group requests above. The five values form the checked roster
at the single `ioctl` entry point. Deliberately NOT in it: `TIOCSWINSZ`
(the setter; nothing td ships has a reason to resize an operator's
terminal), `TCSETSW`/`TCSETSF` (they drain or discard pending terminal I/O
another process may own), and `TIOCSTI` (it injects input into a terminal,
the classic escape from a restricted session).

`term.rs` is the only module that knows what a `termios` byte means, and
it is a copy of `td-util/src/term.rs` down to the argument for each check:
a termios is never CONSTRUCTED — the kernel's own bytes are read, known
offsets are patched, and the untouched original is what `Drop` writes back
— and raw mode is read back and REFUSED unless the kernel agrees, because
a terminal still in canonical mode is indistinguishable from one whose
reader has not typed yet. Three things are compared on that readback: the
flag bits cleared, `VMIN`/`VTIME` took, and NO OTHER BYTE moved, the last
being what makes "never constructs a termios" a property rather than a
claim, since a ZEROED buffer passes the first two while `c_cflag = 0` is
B0, a hang-up on a serial console. The guard holds a `BorrowedFd`, not a
bare `RawFd`: it issues a syscall from `Drop` on a descriptor it does not
own, so the borrow checker is what stops the terminal being closed — or
closed and RECYCLED — before the restore reaches it.

Where td-sh DIFFERS from the pager is `ISIG`. td-util keeps signal
generation on so Ctrl-C can kill a pager stuck on a huge file. A shell's
prompt wants the reverse: with `ISIG` cleared, Ctrl-C arrives as a byte,
in its place among the keys typed, and the editor abandons the line. The
trade is bounded by the guard's lifetime: raw mode is taken PER LINE and
dropped before any command runs, so a child still gets all three of
Ctrl-C, Ctrl-\ and Ctrl-Z. A foreground external job can be stopped and
resumed as described above.

Ctrl-C while a command is RUNNING goes to the terminal's whole foreground
group. For an INTERACTIVE shell that is `Record`, and every shell
environment of its foreground — the prompt's own, a subshell, a pipeline
stage — keeps the count its command list started at. A different count
is an interrupt it has not answered, so one key reaches all of them. Each
asks after every command it runs and abandons the list, and the prompt's
shell then sets `$?` to 130, ends the line and prompts again. The count
does not end a system call another thread is in, so what can wait long
looks up from it every 50 ms (`td-sh/src/interrupt.rs`): `read`, a write
to a full pipe, `wait`, a captured command's output, and the opening of a
fifo, which is done on a thread the shell can leave behind. A child that
got the interrupt in the shell's own group is waited for, and its end
says whose the interrupt was: one that died of it, or exited 130, was
interrupted and so is the list, and any other end means that the child
answered the key itself, as an editor or a nested shell does, and the
list goes on. In a pipeline the last stage says it, as in bash. An
interrupt sent to the shell alone while such a child runs is taken for
answered too.

A job of a prompt with a group of its own keeps a count of its own, which
the holder's reports advance, and its programs get SIGINT and SIGQUIT at
their defaults: the terminal sends the keys to the foreground group alone.
There a normal end of a program alone does not make a Ctrl-C the program's. It
has to have lived through the key, which the shell asks the kernel as said
where `waitid` is.
A Ctrl-C typed while a part of the job that a thread runs is stopped, or about
to be, is counted once the job goes on, as a stopped process gets its SIGINT.
It has its number from the start, so a program that lives through it meanwhile
has answered that one, and not another one that comes later in the same stop.
A program counts as having had the key once it is in the group. A key that
came while it was joining is taken for its own if `/proc/PID/stat` says
that it catches or ignores SIGINT, and for the list's otherwise. The keys go
to the job's group also while a thread of the job reads the terminal, since
the holder reads it for the thread. What the prompt does with a signal does
not change meanwhile, an ignore of `trap '' INT` included. The next paragraph
is about a shell that has no job control, and about `&` within a job.

A background job of an interactive shell has no count, and SIGINT and
SIGQUIT are ignored in what it starts, as POSIX has it for an
asynchronous list without job control: its threads and children share the
terminal's foreground group with whatever the operator means to
interrupt. The ignore is process-global for the length of that spawn, and
a key typed in that moment is lost. The spawn puts back what it found, so
a change made by another thread in that moment would be undone, and could
leave the shell deaf for good: `trap`, `exec`, the end of a subshell and
the end of the session change a disposition under the lock a spawn holds.

The following rules concern scripts with SIGINT and SIGQUIT at their
defaults. The wait guard leaves an ignore or a recording handler in
place. For a default signal the guard installs an ignore while a script
waits for a foreground program. A successful disposition change under
the same lock cancels the guard's restoration for that signal. A
refused change leaves it in force. The terminal's signal reaches the child,
and the shell infers its own interrupt from a child dying of SIGINT.
The guard does not cover a pipeline. That exception
is load-bearing: stages are threads of one process, so a guard taken by
the stage waiting on `cat` covers the stage running `while :; do :;
done` as well — and that one can only ever be stopped by a signal. The
pipeline would become unkillable with no in-band way out, which is
strictly worse than the death the guard replaces. So a pipeline is not
covered, which is also what a bash script does with one — for a signal
delivered to the process GROUP, which is what the terminal driver sends
and what the Ctrl-C above means. For one aimed at the SHELL ALONE bash
does not agree, and that half is a real cost of the exemption rather
than a tie: `sleep 1 | cat; echo AFTER` under `kill -INT <shell>` prints
`AFTER` under bash and ends td-sh by SIGINT.

A script's BACKGROUND JOB is exempt for the same reason and by the same
flag, which is named `concurrent` rather than `in_pipeline` because a
job and a stage are the same kind of thing to every mechanism that
cares: both
are threads of one process, so neither may take a guard that covers its
siblings or install a disposition they share. Exempting the job is what
keeps `while :; do cmd & done` killable: a job that took the guard would
cover the LOOP. A background job dying of a signal is not the shell
dying of one, which is what bash reports too.

`a_shell_with_a_background_job_can_still_be_interrupted` asserts the
exemption, the background half of the pipeline's, on the shape that
isolates it: `{ sleep 30; } & while :; do :; done`, where the job holds a
guard for thirty seconds while a loop only a signal can stop runs inside
it, and a group SIGINT must end the shell. A job that is one external
command holds nothing: its thread ends once the process is started.

The guard ignores both SIGINT and SIGQUIT, because Ctrl-\ reaches the
shell exactly as Ctrl-C does and a shell that survived one and died on
the other would be a coin toss from the keyboard. The ignore is taken
AFTER the child exists, which is what keeps the child interruptible — a
disposition is copied when a process is created, so one installed later
cannot reach it. The guard therefore covers the WAIT and nothing else:
between commands — PATH resolution, expansion, parsing, the gap between
`spawn` returning and the ignore, and any builtin that blocks (`read`
most of all) — the shell is back at `SIG_DFL` and a signal there ends the
script, which is what the key is for. A signal that lands INSIDE the
guard with nothing left to die of it is lost outright rather than
deferred, since the ignore records nothing.

`kill` is the exception, since it is an external command here and a
builtin in dash and bash: `kill -INT $$` is the POSIX idiom for a script
to end itself as if by the terminal, and no child dies of that signal.
So no guard is taken for a command of that name, and SIGINT and SIGQUIT end
the shell before `kill` returns, as SIGTERM and SIGHUP do with any command.
A program of another name that signals the shell, as in
`env kill -INT $$`, is waited for like any other, and the signal is lost if
it does not die of it, as in bash.

Inside a pipeline no guard is held, so `{ kill -INT $$; echo alive; } |
cat` ends the whole shell where bash prints `alive`, and a `( … )` or a
`$( … )` is a part of the shell's process, so a `kill -INT $$` in one
ends the shell at once.

A BACKGROUND JOB can run while that guard is held, on a terminal whose
`ICANON`, `ECHO` and `ISIG` the editor has cleared for the line being
typed. At a prompt with job control the job has a process group of its
own, so the kernel stops it before it changes a mode or reads a key. In an
interactive shell that does not lead the terminal's group, the job shares
the shell's: it can set modes, and the editor's restore-what-was-there
writes back over them. The guard's lifetime is one line.

Clearing `ISIG` also removes the operator's last in-band escape if the
restore never runs, which is worth stating because `Drop` is not a
guarantee: this crate builds with `panic = "abort"`, so a panic inside
the editor would leave the terminal with no `ECHO`, no `ICANON` and —
unlike the pager, which keeps `ISIG` for just this — no Ctrl-C either,
so `stty sane` would have to be typed blind from elsewhere. What holds
that shut is the crate's own no-panic rule rather than the guard: every
path through the editor returns `Option`/`Result`, `pos` moves only
through the two boundary walkers, and the escape parameter saturates
rather than overflowing a debug build. It is tested the only way an arm
that needs a terminal to type can be — the dispatch is driven headlessly
over a generated keystroke stream, in `line.rs`'s
`no_keystroke_sequence_panics_the_editor`.

`poll(2)` serves `read -t`, whose whole question is the one poll answers
— would a read return without waiting, and if not, does that become true
within a deadline — and the reads and writes of an interactive shell,
which must notice an interrupt while they wait. A write asks for room in
a pipe first and is made in pieces of at most `PIPE_BUF` bytes, which is
what the answer promises. The writes of a background job that `&` still
waits for are made in the same way, and `&` goes on where one finds no
room. `std` exposes no readiness primitive at all,
and the two safe ways round it are each worse than a syscall. A blocking
read is the thing the timeout
exists to avoid. A read on a thread abandoned when the deadline passes
has already CONSUMED what it read — for a shell that is a line of the
script's input lost rather than returned late, on a descriptor a parent
process usually shares.

`poll` has a single meaning, so unlike `ioctl` there is no request roster
to gate; what is pinned instead is the ARGUMENT, and in three parts. The
buffer LENGTH is asserted in the SHIPPED build rather than only in a
test, for the reason the termios and winsize lengths are: `poll` reads
`nfds * sizeof(struct pollfd)` through the pointer and writes `revents`
back through it with no length negotiation, so a short buffer is an
out-of-bounds kernel write from code the compiler reads as
`deny(unsafe_code)` clean. `nfds` is pinned WITH it and by name, because
a length alone is only half the bound — the kernel writes `nfds` structs
whatever the buffer is, so a bare `2` at the call site reaches past an
eight-byte one exactly as a short buffer would. And the EVENT is pinned:
`POLLIN` and `POLLOUT` by value and named in the wrappers that ask for
them and no more, `POLLIN` in two and `POLLOUT` in one, the three output-only bits by value
beside them, and `POLLPRI` absent — each of those over the SHIPPED half
of `sys.rs`, since the crate's own tests name what they assert about, as
the `ioctl` roster's scan does.

The struct is a plain `[u32; 2]` rather than a `#[repr(C)]` type so its
field ORDER is a tested function, as td-ui's winsize is: the two
`short`s share the second word, and a swapped pair is a well-formed
request for a DIFFERENT event, which the kernel accepts and answers.
Composing and reading that word are two named functions for a reason no
runtime observation covers — the event asked for is itself a member of
the ready set, so a wrapper that read the REQUEST back as though it were
the answer would report ready whenever poll returned at all and agree
with every other test in the file.

Two arguments are refused before the call rather than passed on, and both
are about an ANSWER rather than a failure — `losetup`'s argument again.
`poll` IGNORES a negative descriptor, reporting it neither ready nor in
error, so `read -t 5` on one would wait the full five seconds and report
a timeout that never happened; and a negative timeout is poll's spelling
of "wait forever", which is the one thing this option exists to prevent.
Neither is reachable from today's callers, which is why they are guards
rather than error handling.

Three output-only bits count as ready beside the event: `POLLERR`,
`POLLHUP` and `POLLNVAL`. The kernel reports them whether or not they
were asked for, and each means a read or write returns AT ONCE rather
than blocks — end of file on a pipe whose writer is gone, an error
condition, or a descriptor that is not open. That is `read -t`'s
question, and it is
already what this shell answers for a here-document at EOF and for a
closed descriptor, so the bits agree with the table rather than adding a
rule to it.

What poll can answer bounds how the shell may READ, which is the one way
this syscall reaches past its own call site. `read -t` carries ONE
ABSOLUTE DEADLINE and polls with what is left of it before EVERY byte,
as ash does: a single poll before the loop bounds only the FIRST byte,
so a writer that sends a partial line and keeps the pipe open would
leave `read -t 1` blocked forever, past the deadline it was given. And
the shell must not read AHEAD, because bytes in its own buffer are
invisible to poll, which sees only what is still in the kernel — reading
stdin through `std::io::Stdin`, a `BufReader`, would take up to 8 KiB
off a shared descriptor and then report a timeout for a line already in
hand. So the `read` BUILTIN takes stdin ONE BYTE at a time through an
unbuffered handle, as this shell does for every other descriptor and as
its line editor does in raw mode. Nothing in the shell reads ahead on
stdin: the editor's cooked fallback and the reader for a script arriving
on stdin end every line with the descriptor exactly past it, so the
script and the commands in it cannot disagree about where in that
descriptor they are.

HOW that position is reached depends on whether the descriptor can be
given back to, and only the `read` builtin needs it a byte at a time —
poll is the reason there, and a pipe has no way to return an over-read.
A script on stdin that is a REGULAR FILE does not need either: `sh <
script` reads a block and REWINDS to the byte after the newline, which
is what bash does and what costs two syscalls a line rather than one a
byte. Regular rather than merely seekable, because a descriptor can
answer a position query and still refuse the negative seek this ends
with, and by then the block is read. That is not a silent loss — the
failing seek becomes a `ScriptLine::Failed` and the shell stops — but a
script that stops is still not a script that ran, so the narrower test
is the one taken.

The rewind is not tidiness but the whole of that path's correctness:
without it the block takes lines the script's own `read` is owed, which
`a_file_stdin_script_agrees_with_a_piped_one` pins by running both paths
over one script and holding each to the same expected output rather than
to the other. It is issued before `read_line_block` returns, so the
descriptor is ahead only between that read and that seek. NOTHING td-sh
itself starts can observe that window: a pipeline's stages are threads
joined before the list returns, and a BACKGROUND JOB — which really does
run while the parser reads — is given `/dev/null` for stdin, as POSIX
2.9.3 requires of an asynchronous list wherever job control is disabled.
What could is a process OUTSIDE the shell holding the same file
description: a daemonising child, or a sibling of whoever set up the
redirect. For one of those the cost is worse than seeing a transient
offset: the rewind is RELATIVE, so a sharer that moves the position
inside the window sends it to the wrong absolute place and the reader
does not recover. That is inherent to reading more than a byte and
giving the rest back, bash included.

The job's `/dev/null` is the FIX rather than a detail: a job reading the
script's stdin, as in a `sh < script` opening with `{ read a; read b; }
&`, would take the parser's lines and leave it resuming MID-LINE.
Neither candidate repair to this reader helps: a byte at a time while a
job is live still interleaves, the job's own `read` being bytewise too,
and seeking absolutely rather than relatively races the same way, the
position query being a second syscall. The descriptor is the problem,
not the read.

Deliberately NOT done: bash's further trick of deferring the rewind
until it is about to run something that reads stdin. That buys the rest
of the distance to bash and replaces an invariant that holds
unconditionally with one every future command path has to remember.

Nor may a descriptor be LOCKED across that read. The shell's table holds
an open file behind a bare `Arc` rather than an `Arc<Mutex<…>>`, because
a mutex held across a blocking one-byte read is a sibling stage's
`read -t 5` waiting on a lock without ever reaching `poll` — the deadline
missed by the very mechanism meant to keep it. `&File` is both `Read` and
`Write`, so the kernel serialises two stages sharing a descriptor exactly
as it does two processes. What remains is a RACE rather than a wait: a
sibling can take the byte between the poll and the read, and that one is
inherent to sharing a descriptor at all.

Deliberately NOT in that surface: `select(2)`/`pselect6(2)`, `ppoll(2)`
and the `epoll` family — the same question with a larger argument, a
descriptor-indexed bitmask or a kernel object with a lifetime of its own,
where poll's is eight bytes on the stack; `read(2)` itself, since every
read this shell does goes through `std`; `fcntl(2)` with `O_NONBLOCK`,
which would answer the same question by MUTATING a descriptor the shell
usually does not own — an inherited stdin handed back to a parent
nonblocking is a different failure for every program that shares it; and
a deadline built from `alarm(2)` or `setitimer(2)`, which arrives as
SIGALRM and so needs a handler for it.

Process substitution uses a PID-addressed pipe independent of the
external descriptor handoff. `<(cmd)` expands to a path an arbitrary
program opens. In ash that path can be `/dev/fd/64`, a descriptor the
child inherits. Clearing close-on-exec on a shared pipe for its entire
lifetime would expose it to other stages. The flag belongs to the
DESCRIPTOR and the descriptor table belongs to the PROCESS, while this
shell's subshells are threads, so clearing it hands the end to every
`execve` the shell makes next, the body's own included, where a forking
shell's body cannot see a descriptor its table predates. Two hangs come
of it: `seq 3 > >(tac)` would give `tac` a copy of the write end of its
own input, and `head -n 1 <(seq 100000)` would give `seq` a copy of the
read end of its own output. td-sh names the descriptor by PID instead —
`/proc/<pid>/fd/N`, which the command OPENS rather than inherits. That
needs no flag, leaks no descriptor into any child, reads the same in
both directions, and costs only the text of the word.
