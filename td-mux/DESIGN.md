# td-mux

td-mux keeps a named terminal running on a builder when the operator
disconnects. One human owns the session. The `td-mux-core` library handles
task names, grid sizes, keyboard controls and display updates in safe
`no_std` Rust. The `td-mux` executable uses std for local Unix sockets,
files, processes and the existing [td-pty](../td-pty/DESIGN.md) adapter.
Neither adds a network listener, starts a provider CLI or talks to the
forge scheduler.

## Working on a task

Prepare a [td-sandbox](../td-sandbox/DESIGN.md) workspace first. In this
example `tools` already has its own private account and home, a writable
disposable clone, the selected development tools and only the network
access and submission permissions the task needs. Check its grants with
`td-sandbox inspect tools`. Keep worker state, trusted checkouts, build
caches, forge state and the operator home outside its grants.

Use a regular operator login on the builder, separate from a check worker
or forced forge command. From a machine that can already reach the builder
over SSH, request a PTY.

```text
ssh -t builder td-mux new issue-42 tools
```

Or run `td-mux new issue-42 tools` locally. This attaches to an interactive
`/bin/td-sandbox shell tools`. A missing profile, launcher or permission
fails the task. td-mux never creates the profile or changes a grant.

In td-term the title names the machine, task and sandbox, followed by
`[ssh]` for a remote viewer and the inner program's title. For example,
`builder [mux issue-42] [sandbox tools] [ssh] · cargo · ~/src/td`.
Attaching from a different terminal changes the viewer's SSH label.
The task keeps the sandbox where it started, even if a later `open`
names a different one. Treat these labels as hints. The shell or a
program running in it can supply arbitrary text.

Inside the workspace select the clone and verify the starting revision.
For example, after entering a disposable clone with a populated
`origin/main` ref, run the following commands.

```text
git rev-parse --verify origin/main
git switch -c work/issue-42 origin/main
```

Record the starting revision, repository, branch, task name, builder and
instructions in your own notes or a [private forge task](../td-forge/OPERATOR.md#track-an-interactive-task). Start the installed client yourself,
using its interactive login, and give it the instructions. Use the same
terminal to discuss review feedback and push the branch with the assigned
submission key. No API or subscription token goes to td-mux or the
forge as part of task setup. Inputs and displayed output remain sensitive,
including anything the client echoes during login.

Press **Ctrl-]**, release, then **d** to detach. For example, from a
different device using the same builder account, run the following.

```text
ssh builder td-mux list
ssh -t builder td-mux attach issue-42
```

The listing shows names and attachment state. A peer that missed the
status request appears as `unavailable`. Only one terminal can be
attached at once. `attach` refuses while another one is, a dead one
included: `td-mux detach issue-42` from another login releases it, or
`td-mux open` below takes its place. After the prefix, **u** and **n** page through primary
scrollback, **r** redraws, and a second **Ctrl-]** sends one literal prefix.
Other keyboard input returns to the live view and goes to the child.
These controls also apply to pasted bytes.

Exit the shell to finish. `td-mux stop issue-42` forcibly ends the shell
or sandbox relay and closes the PTY. The sandbox owns its process tree.
The terminal covers a dropped connection, including SSH connection loss.
It requires the builder, shell, PTY owner and workspace to stay alive.
A reboot, a session manager configured to kill the user's processes on
logout, or loss of an ephemeral workspace can end the task. Keep work
in Git and submit it independently of the terminal.

### One command from another machine

`td-mux open TASK SANDBOX`, or `td-mux open TASK --here`, brings this
terminal into the session whatever its state. It attaches, takes the
session from another terminal that has it, and starts it as `new` does
with the same argument if there is none. The argument matters only then:
an existing session is entered as it was started. As the command of an
ssh login it needs no typing. On the laptop, in `~/.ssh/config`:

```text
Host box
    HostName box.example.org
    User alex
    RequestTTY yes
    RemoteCommand td-mux open work --here
    IgnoreUnknown Reconnect
    Reconnect yes
```

`ssh box` then ends up in the session, and leaves when it is detached or
ends. The name `box` carries no `git` or other command
([td-ssh](../td-ssh/DESIGN.md#6-session-client-and-keygen)): keep
another name for the same machine for those.

The terminal that loses the session gets its own screen back with a line
that says so, and its command ends with status 0. That is an end, not a
lost connection, which ssh reports as 255: whatever connects again by
itself after a loss has nothing to do here. So terminals cannot take a
session from each other for ever. One that is displaced while its line
works is out until a person opens the session there again, and one whose
line was lost takes it back at most once for that loss.

With `Reconnect yes`, td-ssh runs the command again by itself after the
line died, as when the laptop changes networks, and the session goes on.
After a sleep or five minutes it first waits for a key, so a laptop that
wakes in a bag takes nothing from the desk. `IgnoreUnknown` lets stock
`ssh` read the same block. td-ssh's design says what it notices and when.

`open` refuses inside the session it names, which would draw itself. A
session's programs see its name as `TD_MUX`.

`td-mux open TASK` alone does the same for a session that is there and starts
none, for a caller that knows a name and no more. It ends with status 2 if it
fails, even after it entered.

### A link to a session

`td-mux connect HOST TASK` brings this terminal into a session on another
machine without a `Host` block for each one, and `td-mux connect HOST` logs in
there. A whole link serves as the one argument too:

```text
td-mux connect box work
td-mux connect td-mux://box/work
```

A link may come from any web page, so it names a machine and a session and
nothing else. It is exactly `td-mux://HOST/TASK` or `td-mux://HOST`. `TASK` is
a task name as below and `HOST` is held to the same characters: ASCII letters,
digits, dots, dashes and underscores, the first a letter or digit, and at most
64 of them, since a person who is asked about it must see it whole on one line.
A machine with a longer name takes a second, shorter one on its `Host` line.
Anything else is refused as it stands: no escape is decoded, no space taken
off and no other case of the scheme read. So there is no user, port, option or
command in a link, and neither name can be an option of a program's.
`td_mux_core::link` is the one parser, and `link_table.rs` beside it the forms
that each program using it admits and refuses in its tests.

`HOST` must be written out on a `Host` line of the person's own
`~/.ssh/config`, in any case, as ssh compares it. A pattern does not name a
machine, and an `Include` is not followed
([td-remote](../td-remote/DESIGN.md#names-in-the-ssh-configuration)). For one
that is not there no ssh starts, and `connect` prints the lines to add. It gets
no address from the link, so a page cannot lead anyone to a machine of its own.

ssh, from the `PATH`, is then given exactly this, or `-- HOST` for a login:

```text
ssh -t -o "RemoteCommand=td-mux open TASK" -- HOST
```

- The option stands before the `RemoteCommand` a `Host` block may have, beside
  which ssh would refuse a command after the host. The person's `Reconnect yes`
  serves it. A login without a session is the one `ssh HOST` gives, with
  whatever their configuration says.
- Nothing about keys or host keys is set: ssh asks and refuses as it does by
  hand.
- `HOST` is one argument of a program started without a shell. `TASK` is a
  word of the line that sshd gives the far login shell, there being no other
  form for a command in ssh. **It is safe there because of its characters**:
  none is special to a shell in any position, the first keeps it from being an
  option, a pattern or a home, and it stands after two fixed words, where no
  shell looks for a keyword or an alias. A character is added to the task
  grammar only if all of that stays true.

The session is taken from another terminal that has it, as `open` always does.
`connect` ends with ssh's status, or 1 if it started none. From the status it
also says what a far shell cannot: 127 is a machine without td-mux on the
`PATH` that sshd gives a command, and 1 a td-mux from before `open TASK`, which
wants td updated there. `--hold`, for a window that would close with it, waits
for Enter after a failure so that its last words can be read. A login that ends
with the status of its last command counts as one; an end by Ctrl-C, 130, does
not.

On td's desktop a program hands such a link to the portal's `OpenURI`. The
compositor asks the person, on a card with both names and the word that any
other terminal in the session leaves it, and a yes starts `connect --hold` with
the link in a terminal of theirs ([td-compositor](../td-compositor/DESIGN.md),
"Opening a session from a link").

### Already isolated Linux hosts

`td-mux new issue-42 --here` explicitly starts `/bin/sh -i` in the current
directory with the caller's full authority. Use this only inside an
operator-prepared isolated environment, with a trusted account and private
home. A directory or Git worktree alone provides **no isolation**.
Same-account programs can use any of that account's sessions and files.
Arrange containment and cleanup separately, including any processes that
could ignore a terminal hangup. Run all controls inside that same environment.
Provide Linux devpts, procfs, a local Unix-socket capable filesystem and
the td-term terminfo entry for full-screen programs. The launch environment
contains only HOME, PATH (`/bin:/usr/bin:$HOME/.local/bin`, without the
last entry for a home that is `/`, not absolute or holds a `:`), TERM
(`td-term`), TERMINFO (`/etc/terminfo`), COLORTERM, LANG and TD_MUX.
When started inside a sandbox, `--here` also keeps the validated
`TD_SANDBOX` label. Configure other tools interactively.

## Ownership and transport

A task name starts with an ASCII letter or digit and contains at most 32
ASCII letters, digits, dots, dashes or underscores. Up to 256 sessions
can run under a home, and starting one more says so. The canonical
absolute UTF-8 home must belong to
the caller. Require the home and all its ancestors to belong to the
caller or root with no group or other write permission, even with the
sticky bit set. The socket path `$HOME/.td-mux/TASK` must fit Linux's
107-byte pathname limit. [td-fs](../td-fs/src/private_socket.rs) requires
the private directory to be mode 0700 and sockets mode 0600, and checks
ownership and ancestor permissions. Same-UID writers and root are trusted.
A directory lock serializes admission and stale socket removal. Only a
refused connection to a checked socket permits reclamation. Normal shutdown
unlinks the matching device and inode. The runtime writes no transcript
or command log.

Each task has one separate process group with its own PTY owner. A private
socket pair carries the initial attachment. The owner launches only the
selected shell or sandbox relay in its own controlling-terminal session.
A new attachment uses the named socket. The six-byte opening request
contains version 1, the operation and two big-endian u16 dimensions for
attach and take (both zero for controls). A take ends the attachment there
is, as a detach does, within a second even if its viewer reads nothing. The
owner is the td-mux that started the session, so one from an earlier
version can still run. A td-term viewer requests titles with lowercase
`a` (attach) or `t` (take), setting the high bit for an SSH viewer.
An owner that hangs up on either is asked again with ordinary uppercase
`A` or `T`. If it also hangs up on a take, `open` sends a detach and an
attach. The one-byte reply precedes any display
updates. A launch refusal instead returns `!` and a 96-byte space-padded
ASCII diagnostic. A keyboard or display control event has an opcode and big-endian
u16 byte count, capped at 4096. Incomplete events stay private to one
attachment. The td-pty input queue, here of 2 MiB so that the largest paste
of a td window waits in it whole, accepts a complete payload or
leaves it pending. Three seconds of continuous keyboard backpressure
release that attachment. Terminal replies share that queue and can ring
the bell on refusal. A full output channel backpressures the child.

The owner continuously drains output into the bounded
[td-vt terminal model](../td-vt/src/vt.rs), including when detached.
The server and redraw encoder depend on this model directly. Neither
requires the graphical toolkit, font data or renderer.
Grid sizes default to 24 by 80 for missing dimensions and are the viewer's
up to 1,024 rows, 2,048 columns and the model's 1,048,576 cells; the
storage is by the grid in use. Resize applies only to the inner PTY. Reattachment draws
the current screen from cells, then only changed rows, at most one pending
frame per task. The model answers terminal queries. The redraw contains
only generated cursor, mode and style operations, the bell and printable
characters. Clipboard writes, hyperlink targets and raw escape streams
stay out of it. For a viewer that requested titles, the owner also emits
a bounded OSC 2 on a full redraw or a change, including a title change
without a cell change. It combines the launch labels and viewer's SSH
flag with the model's filtered title, eliding a repeated session prefix.
The browser console and ordinary uppercase attachments receive no OSC.
The model's single-scalar cells
can differ from a viewer's treatment of wide or combining characters.
A row that goes on at the next is drawn so that the viewer's terminal
wraps it there and copies the rows as one line. Not so on a grid of 2,048
columns, whose viewer may be wider, nor at a character that a viewer may
not give one cell.
The viewer drains the display independently of keyboard reads and resize
polling. It uses the alternate screen and restores terminal attributes and
normal display modes on ordinary exit. At shutdown allow up to 750 ms to
finish pending rows and send a final redraw, then up to 200 ms to deliver
the one-byte status. On the display stream NUL marks success, SOH failure
and STX a session taken by another terminal. A missing status is an error
unless the viewer itself detached.

## Console transport

`td-mux console` is a non-PTY SSH forced command for the
[forge browser console](../td-forge/DEVBOXES.md#browser-console).
It ignores the original SSH command. Standard input starts with
version byte 1 and one byte of task name length. Zero requests the
ordinary tab-separated listing followed by NUL. Otherwise read that
many task bytes and the four grid bytes of an attachment. Require
the ordinary task and grid grammar and send only an attach handshake
to the named socket. Return the owner's single reply byte. Only
after success relay the owner's display and accept keyboard, resize,
redraw and paging packets. Keyboard payloads use the same Ctrl-]
controls as a local terminal. EOF releases the viewer. The command
cannot create, stop or displace a session, but typing in an attached
shell can do anything that shell can do. Give the key only to a
party trusted with the account.

## Local qualification

Run the actual shell and disconnect fixtures with
`TD_TEST_TRUSTED_ROOT=private cargo test --manifest-path td-mux/Cargo.toml`.
To exercise direct SSH as well, set `TD_MUX_SSH_BIN` to the absolute
directory containing td-ssh, td-sshd and td-ssh-keygen and append
`-- --include-ignored`. That fixture uses loopback, a private disposable
home and temporary keys. It kills the SSH client and reconnects to the
original shell, enters a session by a link, and has td-ssh reconnect by
itself over a relay that stops passing bytes on: twice in a row, with two
terminals, with another host key at the address, twenty times, and after
five minutes. The last two take minutes: leave them out with
`--skip twenty_lost --skip after_five`. No provider CLI or deployed
worker is needed.
