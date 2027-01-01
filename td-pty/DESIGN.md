# td-pty

td-pty is td's PTY: the `/dev/ptmx` device, a child started on its slave,
the threads that carry the child's output, keyboard input and exit, and a
foreground relay over this process's own terminal. It depends on nothing
but `std`. td-term and td-mux run their shells through it, td-sandbox
its relay and workspace entry, and td-mail-backup asks for a secret without
echo through the relay. Tests of td-init, td-sh, td-ssh and
td-util open real terminals with it. None of them stages the UI
toolkit for a terminal device.

`td-term/DESIGN.md` is the behavioural contract for the terminal these
pieces serve: its bounds (§2: the keyboard-queue and PTY-output ceilings)
and its threads' lifecycle (§4: a reader or writer is never joined on a
teardown path). The raw surface is `unsafe/td-pty.md`'s.

## Interface

- `Pty` (`open` unlocks `/dev/ptmx` opened without acquiring it, `master`,
  `into_master`, `peer` for the slave by descriptor, `window`, and
  `resize`, which publishes a grid and reads it back before trusting it),
  `WindowSize` and `window_size`, `grid_size` and `grid_for_tile`,
  `ChildCommand` and `spawn` (a caller-composed command on the slave, the
  environment cleared and set to the caller's list of OS-string pairs, a
  program named without a slash found on that list's `PATH` by std's rule,
  leading a new session whose controlling terminal is the slave exactly
  when `leads_session` is set), the threads `spawn_reader`, `spawn_writer`
  and `spawn_waiter` (named `pty-output`, `pty-input` and `pty-child`,
  each reporting its own ending on the caller's channel as `Output` or
  `Waited` and running the caller's `notify` after each send), `Input`,
  the bounded queue the loop fills and the writer drains (`new`,
  `holding` for a ceiling other than `MAX_INPUT_BYTES`, `push`,
  `push_paste`, `cut_paste`, `close`), over `InputQueue`, which admits a
  sequence whole or drops it whole and marks the drop for the caller's
  bell, `write_input`, the
  `DEV_PTMX`, `READ_CHUNK`, `MAX_OUTPUT_BYTES`, `MAX_OUTPUT_CHUNKS` and
  `MAX_INPUT_BYTES` constants, and `selftest`. `Input::take_for_test` is
  test support, public because a consumer's tests are another crate and
  hidden from the crate's documentation. Which account, environment and
  command a terminal runs is its caller's policy, never this crate's.
- `context` formats display hints for td-sh, td-mux, td-ssh and td-sandbox.
  It reads the kernel hostname with an /etc/hostname fallback. It accepts
  only bounded plain names in a prompt template and builds each OSC 2 in
  fixed storage, replacing controls with spaces and stopping at 256 Unicode
  scalars before the terminator. A label never selects an account, a
  destination or a command. The static shell mounts `context.rs` and
  `title.rs` by path. td-ssh mounts just `title.rs` for the OSC formatter.

## Invariants

- `unsafe` is confined to the private `sys` module under `unsafe/td-pty.md`:
  three function-scoped allowances, one syscall instruction, one adoption
  site for the slave and one pre-exec hook; the crate root denies it and
  is the module's only caller. The queue, context and title modules
  have no raw boundary.
- The master is opened with `O_NOCTTY`; the slave is taken from it by
  descriptor, never by `/dev/pts` name; every published size is read back
  before it is trusted; a child's environment is exactly its caller's
  list, and it leads a session on the slave exactly when it asks.
- A keyboard sequence is admitted whole or dropped whole, and the
  writer never holds the queue's lock across a write.
- One paste of any size waits in the queue in its place among the keys,
  outside their 64 KiB, and reaches the child `READ_CHUNK` at a time as it
  reads; its size is its caller's bound. Another is refused while it waits.
  `cut_paste` drops what has not been copied out for writing, from a
  character's start, but for the closing bytes the caller named. The room
  goes when the queue is empty again.
- Production code has no `unwrap`, `expect`, panics or panicking indexing.
  Its allocations are recorded debt (`td-alloc/DESIGN.md`); migrating
  them to td-alloc adds a dependency, which amends this list, the
  confinement test and `unsafe/td-pty.md` together.
- The manifest and lock name no dependency; `tests/confinement.rs` pins
  that, the source inventory, the raw layer's fingerprint and every call
  site.

## Foreground terminal relay

`RelayTerminal`, used by td-mux, td-sandbox, td-vmm-viewer and td-mail-backup, owns a duplicate of
the caller's terminal,
the exact original Linux termios bytes and the calling thread's signal mask.
It enters raw byte mode with VMIN=0/VTIME=1, reads at most one timeout per
poll, and restores both on return/drop. The caller spawns children before
entering the guard, so they do not inherit its blocked termination signals;
subsequent reader threads live only as long as that frontend process.
HUP/INT/QUIT/TERM/TSTP are blocked and synchronously consumed, never handled
by a Rust signal handler. Suspension requests terminate the relay; SIGKILL
cannot restore attributes. Another program may change the same terminal:
`hold` says whether the guard's mode is still set and sets it again if not.
The safe API exposes enter/read/hold/window/signal and restore, not arbitrary ioctl requests or signal sets. `unsafe/td-pty.md`
records its requests and syscalls; the complete raw-source fingerprint,
call inventory, and a PTY restoration test pin the implementation.

The relay terminal guard cannot cross threads: its signal mask belongs to
the entering thread. Restoration attempts both termios and the signal mask,
even if the terminal has disappeared.
