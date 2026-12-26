# `td-init` — the boot-glue multicall

One surface record of `UNSAFE.md`, which holds the rule and the
roster; read it first.

The `td-init` boot-glue multicall, whose one `syscall5` body in
`td-init/src/sys.rs` carries EXACTLY these twelve syscalls, one per
applet that safe `std` cannot reach: `reboot(2)` + `sync(2)`
(reboot/poweroff/halt), `mount(2)` + `umount2(2)` (mount/umount, and
switch_root's `MS_MOVE`), `chroot(2)` (switch_root), `setsid(2)` +
`ioctl(2)` (cttyhack and losetup), `sethostname(2)` (`hostname -F`, the
flag uutils lacks), `wait4(2)` (init, which as PID 1 must reap the
orphans a targeted `Child::wait` cannot see), `mknod(2)` (mknod),
`poll(2)`, secret-line's wait over its two lines (below), and
`swapon(2)`, zram-swap's (below). Both initramfs link `losetup` and
`mknod`: the deployment's binds the verified root, and the selector's
binds `current`'s `root.erofs` read-only to authenticate a staged
selector update (`td-install/ENCRYPTION.md` "Selector update"); that
loop stays bound until the selector's kexec, since no applet detaches
one. The selector's alone links `reboot`, whose `sync(2)` and
`reboot(2)` the installed selector runs once `update` completed a staged
selector update without a predicted protector; the deployment's links
none. Each mounts devtmpfs on `/dev` first thing, so `/dev/loop0`
normally comes from the kernel; this is the fallback for when the loop
driver registered none, and it cannot come from a cpio `nod` line
because the devtmpfs mount shadows whatever was there. What `mknod`'s
own wrapper buys is all about the ARGUMENT rather than the call: `dev`
is one integer with major and minor packed into disjoint bit ranges, and
a wrong packing is a well-formed node pointing at a DIFFERENT driver,
which `mknod(2)` creates and reports success for. So the crate has
exactly one `dev_t` packing (`td-init/src/devt.rs`), an encode that
REFUSES an unencodable pair rather than truncating it, and a readback
that stats the created node and unlinks it — reporting BOTH failures if
the unlink also fails — unless the kernel agrees about both numbers.
Same "nothing observable distinguishes the wrong outcome" argument that
made `losetup` re-read its read-only flag out of sysfs. `mknod.rs` is
the only permitted caller of `sys::mknod`, asserted like `mount`'s and
`attach_loop`'s, because `mode`'s top bits are the node type and so
choose the driver class. Only BLOCK nodes are served; `c`/`u`/`p` are
refused, since nothing on td's boot path creates one and the type is the
part of `mode` that picks the driver. A THIRTEENTH syscall is an
amendment here. `ioctl(2)` is the one with SIX permitted requests —
`TIOCSCTTY` for cttyhack and getty, `LOOP_SET_FD` for the `losetup`
applet, `TCGETS`/`TCSETS` for the line settings getty applies and
secret-line silences and restores, `BLKRRPART` for partition rereads,
and `TCFLSH` for secret-line's input flush — each pinned by value, so
widening that roster is as reviewable as adding a syscall to it. The
roster is ENFORCED IN CODE (td-sh's shape, not td-util's per-wrapper
one): a single `ioctl` entry point in `sys.rs` refuses anything outside
`IOCTL_REQUESTS` before issuing, so a seventh request is an edit to a
named array rather than a new call site somebody has to notice. The six
wrappers are pinned whole in turn, because with one entry point the
syscall-argument pin does not see a request number: `TIOCSCTTY` reads
its third register as the steal flag, `LOOP_SET_FD` as a descriptor, the
two termios calls as a pointer the kernel copies 36 bytes through, and
`TCFLSH` as the queue to discard, fixed to the input queue. That length
is the kernel's `struct termios` (four flag words, `c_line`, NCCS=19
slots) and NOT glibc's 60-byte one, pinned for td-compositor's
`WINSIZE_LEN` reason: the copy has no length negotiation, so a buffer
sized from the wrong header is an out-of-bounds kernel write from code
the compiler reads as safe.

The fifth request is `BLKRRPART` (0x125f, Linux `_IO(0x12,95)`).
`sys::reread_partitions` borrows one live File and fixes the third argument
to zero; no pointer, request or flag is supplied by its caller. Only
`partitions.rs`, through `td-init reread-partitions DEVICE`, may call it.
The applet accepts exactly one absolute path, refuses symlinks and non-block
nodes before opening, opens read-only with x86-64 `O_NOFOLLOW|O_NONBLOCK`,
and compares block type, device/inode and rdev across the open. The held
File owns the descriptor through the one request. Linux requires
CAP_SYS_ADMIN and rejects partition operands and a disk with open partitions.
Errors propagate; there is no forced unmount, retry, table write or fallback.

This is a privileged mechanism, not device admission or erase consent. The
caller owns the namespace, stable device topology and exclusion of other
users. The final-component checks cannot protect against hostile ancestor
replacement, hot removal or device-number reuse. Successful return reports
only the kernel's scan result, not agreement with a planned table; the caller
must read back the expected partitions before using them. The native
installation oracle checks its configured Btrfs UUID on the newly visible
partition, mounts it, requires EBUSY on a second scan while mounted, then
unmounts before a final successful scan. No host disk is used in these tests.
Confinement pins the fifth request's value, zero argument, borrowed-file
wrapper, sole caller and unchanged single instruction/allowance; harmless
non-block kernel tests require ENOTTY. The td-install formatter writes
through its whole-disk descriptor for both destination kinds;
publication from inside the formatter goes through its own loop surface
(`unsafe/td-install.md`), not this applet, which serves the separate
mounted route.

The sixth request is `TCFLSH` (0x540b), for the console `secret-line`
applet (`td-install/encryption/selector-release.md`), which reads the
selector's recovery-key entry. Its argument is fixed by the wrapper to
`TCIFLUSH` (0): it discards the line's pending INPUT, typed and not yet
read, partial line included, and waits on nothing, so a line stopped by
flow control cannot hold it. `sys::termios_flush_input` borrows the
descriptor and takes no other argument; only `term.rs`'s `Kernel` calls
it, and `term::flush` is its one caller there, which `silence` uses
after its echo-off readback and secret-line after the restore of a line
it did not read; the confinement tests pin the value, the argument, the
roster entry, the wrapper and that caller. `TCSETSF` (0x5404) flushes
input and then waits for pending output to drain, so a stopped line
would hold the applet: the confinement tests refuse its name,
`TCSETSW`'s and `TIOCGDEV`'s in `sys.rs`. Every restore, and getty,
stays on plain `TCSETS`.

`swapon(2)` is the twelfth syscall, zram-swap's alone, which the
desktop's td-svc table runs once at boot to make `/dev/zram0`, half of
`MemTotal` compressed with zstd, the machine's swap. Its one wrapper,
`sys::swapon`, takes only the path; the flags are the constant
`SWAP_FLAG_PREFER | 100`, so no caller can ask for discard or another
priority. `main.rs`'s `the_swap_is_pinned_whole` holds the flag word by
value, the wrapper's signature and body, and its one call:
`zramswap.rs` alone may call it, once, on `DEVICE_C`, which is
`c"/dev/zram0"`, at the priority constant the applet reads back. The
applet refuses a device whose `backing_dev` reads anything but `none`,
reads back the compressor and size it set, and writes the swap header
only through a descriptor whose block device number matches sysfs's
`zram0`; it then reads `/proc/swaps` back for the device, as a
partition, at priority 100. The kernel is built without
`CONFIG_ZRAM_WRITEBACK` and `CONFIG_HIBERNATION`, which the kernel recipe
holds off, so this swap
never reaches storage (td-secret/DESIGN.md, the memory rule). `swapoff(2)`
is not on the surface: nothing turns the swap off before power-off.

`poll(2)` is the eleventh syscall, secret-line's alone: in one loop the
applet waits for the first of its lines to complete a canonical record and
finishes each line's queued prompt bytes as the line accepts them. Its one
wrapper, `sys::poll`, is pinned whole: one or two descriptors, each a
`PollFd` built only by `PollFd::new` from a `BorrowedFd` of a line the
caller holds, events `POLLIN`, or `POLLIN` with `POLLOUT` for a line with
queued bytes, composed there and nowhere else, a timeout of -1, and the
kernel's 8-byte `struct pollfd` (an `int` descriptor and two `short`s,
`#[repr(C)]`) pinned by a size check as the termios length is, since the
kernel writes `revents` back through that pointer. More than two
descriptors, or none, never reach the kernel. `term::wait` is its one
caller, resuming an interrupted wait, so `secretline.rs` names nothing
in `sys`. A `POLLHUP` reads as input whatever comes with it (a
hung-up terminal reports `POLLERR` beside it), so a hang-up is end of
input; `POLLERR` or `POLLNVAL` without it drops the line.

The selector initramfs links it, and nothing else does: the installed
selector's recovery flow, and its protected release (the TPM
PIN, another way's entry, the reseal's answer and new PIN, and a
security key's PIN), run it once per entry as td-boot's child and read
its line from the pipe (`td-install/ENCRYPTION.md` "Selector release"
and "Protected release"); the live selector, the same stock initramfs,
never runs it, and the image's shape check refuses it in the deployment
initramfs or the root. Its one operand is the prompt, 1 to 128 printable
ASCII bytes, and it takes no device operand. It refuses a stdout that is
not a pipe (a named FIFO is one; a socket, terminal or file is not),
then chooses its lines: `/dev/console`, which the selector's built-in
command line makes the serial console, and `/dev/tty1`, the first
virtual terminal, unless `/sys/class/tty/console/active`, read with std
through td-init's `console.rs` (which td-boot includes too), says
`/dev/console` is the VT or cannot be read or parsed, when
`/dev/console` alone is the one line. Each is opened read-write,
`O_NOCTTY` and `O_NONBLOCK`. Every line's settings are saved before any
changes, so two names for one terminal could never save silenced
settings. Then, serial first, `term::silence` patches the kernel's own
bytes: it clears `ECHO`, `ECHONL`, `ISIG` (as glibc's `getpass` does, so
`^C`, `^\` and `^Z` are input rather than signals that could kill or
stop it with echo off), `IEXTEN` (so `^V` cannot quote a newline into a
record) and `EXTPROC` (as getty clears it, so n_tty itself assembles the
record), sets `ICANON` so the line discipline keeps its erase and kill
keys, sets `ICRNL` and clears `IGNCR` and `INLCR` so a serial CR ends
the record, and disables `VEOL` and `VEOL2`. It applies that with
`TCSETS`, reads back the whole buffer, then flushes input with `TCFLSH`,
discarding what was typed before; a line that cannot be opened or saved
is skipped untouched, one that cannot be set or read back is restored,
flushed and skipped, each with a note to the line that remains, and with
none left the applet fails. Only then is the prompt queued on each line
and written non-blocking: a write that would block, is interrupted or is
short leaves the rest for `POLLOUT`, a write failing with `EIO`, `ENXIO`
or `EBADF` drops the line (restored, flushed, noted), and any other
write error or a write taking nothing abandons that line's queue. One
read takes one whole canonical record from the first line `poll` reports
readable, the serial line on a tie, into a heap buffer of 4096 bytes,
n_tty's `N_TTY_BUF_SIZE`: n_tty holds at most 4095 bytes of an
unterminated line and still admits its newline, so no record is longer
and none is ever drained. A record of at most 256 bytes and its newline,
with no other newline, is the line; a longer one, or one with a newline
inside, is refused whole with its own exit status, consuming nothing
after it; one without a newline ended at `^D` or a hang-up, and like an
empty read it ends input with a third status. On every path after echo
went off `term::restore` writes each line's saved bytes back with
`TCSETS` and requires an exact readback, every line, the one read
included, is then flushed with `TCFLSH`, so no unechoed digits stay
queued there, a restore that fails never skipping its flush, and each
line gets one non-blocking attempt at a newline, never waited on; only
after every restore and flush is the line written to the pipe, in one
write, and the buffer is zeroed on every path. A hang-up is end of
input's status 3 unless the hung-up line then refuses its restore, as a
`vhangup`ed terminal answers `EIO`, which makes it 1 (a pseudo-terminal
whose master closed can still take the restore); td-boot halts on
either. `term.rs` remains the only caller of the termios, flush and poll
wrappers, through its `Termios` trait and `wait`, whose kernel
implementations are the one place they are named; the applet's tests
drive the two-line order through scripted lines and the canonical
reading, both lines, a stopped line and its resumption through real
pseudo-terminals, opened through td-pty's PTY requests
(`unsafe/td-pty.md`) as a test-only dependency because this roster has
none. The confinement tests pin that `secretline.rs` names nothing in
`sys`, opens its two fixed names with exactly those flags, saves before
it silences, restores before it flushes, and writes its line only to the
duplicated pipe. Residuals: zeroing is best effort in safe Rust, the
kernel's tty and pipe buffers keep their own copies, and with no signal
handler on this surface a signal sent from elsewhere that kills the
applet while echo is off leaves its lines silent until something sets
them again, in the selector at most until `kexec` or reset.

The selector-only `boot-menu` applet reuses these termios requests through
`term.rs`; it adds no syscall or request. It saves both fixed console names
before changing either. `term::menu` starts with the secret-line patch,
clears `ICANON` and software flow control (`IXON`, `IXANY`, `IXOFF`), and
sets `VMIN=1`, `VTIME=0`. It preserves baud and all unnamed bytes, applies
and reads back the full kernel buffer, then flushes old input. Failure
attempts restore and flush. All exits restore and flush every changed line.
Its safe std nonblocking I/O loop sleeps 20 milliseconds between turns;
`poll` remains secret-line's alone. A stopped output retains at most the
current partial frame and one latest complete frame. The applet accepts
only a fixed default index and one or two bounded printable ASCII labels,
never a terminal path or escape sequence. Its stdout reports only automatic
selection or one index. The crate scan includes `bootmenu.rs`; confinement
restricts every termios/flush call to `term.rs`.

`init` mutes the text console through the same two termios requests. A
job without a terminal of its own prints on `/dev/tty1` where the serial
console refuses writes, as it does on a machine without a serial port,
and the supervisor holds that open until power-off. The kernel gives the
text console every key the compositor reads, and echoes them to whoever
holds it open, so a PIN typed in the desktop would show there once the
compositor exits. Before each such job, `term::mute` clears `ECHO` and
`ECHONL` in the kernel's own bytes, applies them with `TCSETS` and reads
them back; it saves and restores nothing, since the kernel resets a
virtual terminal at its last close. `/dev/console` is muted only where
`console.rs` says it is the VT, so a session on the serial console keeps
its echo. A failure is logged and the job still starts.

`TCGETS`/`TCSETS` serve the `getty` applet, the tty setup half of the
login chain. What that applet needs beyond a session is a line a person
can type on, and `term.rs` is the only module that knows what a
`termios` byte means: it never CONSTRUCTS one, patches named bits into
the kernel's own bytes, and compares the whole 36-byte readback against
exactly what it computed, so a byte the patch never named moving is a
failure too. The bits are the ones whose absence makes a line unusable
rather than a full `sane`: canonical input, echo, signal generation and
visible erase; `OPOST`/`ONLCR` (without which every line staircases);
`ICRNL` with `IGNCR` clear (without which Enter never terminates a
line); 8N1 with `CREAD`; `CLOCAL` for `-L`; and the control bytes a
canonical line needs, `VMIN`/`VTIME` among them because a leftover raw
configuration carries `VMIN = 0`, under which `login` reads end-of-file
at once. The failure this exists for is a shell that took raw mode and
died before its restore ran: the next session on that terminal echoes
nothing and submits no line, and nothing in the boot reports it.

The line SPEED is the one field a refusal would be wrong about, and it gets
a three-way answer rather than a check. A serial line programs its divisor
from `CBAUD`; a virtual console has no speed and ignores the field. Refusing
the second case would make the applet unusable on `tty1`, which a graphical
image wants, and accepting it silently would hide a serial console left at
the wrong speed — a console that prints garbage. So the readback tells "took
it" from "left it exactly as found" and reports the latter on stderr, while
a THIRD speed, neither asked for nor kept, is an error naming the field.

`TIOCSCTTY` is where getty deliberately DIVERGES from busybox getty,
which re-acquires the terminal with `TIOCSCTTY(1)`, a steal; td-init
passes the same pinned `NO_STEAL` 0 cttyhack does, so a terminal a LIVE
session still holds is EPERM. Where the two applets then differ is what
that means: cttyhack degrades and execs anyway, because a shell without
job control beats no shell, and getty REFUSES — the caller asked for a
login session on this terminal, and one with no controlling terminal is
a session where Ctrl-C reaches nothing and `login`'s child cannot be
signalled. Refusing is also what the shipped `/etc/tty-session` is
written around: its `getty … && td-svc reboot` short-circuits, so the
supervisor restarts the greeter rather than powering the machine off as
though the operator had logged out.

`losetup` is an applet here so that attaching the verified root loop
does not rest on a third-party program existing at an absolute path and
parsing `-r <device> <file>` as expected, with nothing tying the two
together, where dropping that program would stop every boot with no
build-time complaint — the same argument that keeps `kill(2)` in td-svc.
`LOOP_SET_FD` rather than `LOOP_CONFIGURE` deliberately: its argument is
the backing descriptor, an integer, where `LOOP_CONFIGURE` would need a
`struct loop_config` laid out by hand, and a field at the wrong offset
is a kernel operation invisible at the call site. Read-only is not
passed as a flag but follows from the descriptor td-boot verified and
handed over, which is why it cannot be forgotten the way `-r` can;
`losetup.rs` then reads it back out of
`/sys/dev/block/<major>:<minor>/ro` — by the number off the OPENED
device, not by the path string, so the answer cannot be about a
different device than the one the ioctl went to — and refuses unless the
kernel agrees, because nothing observable distinguishes a read-only loop
from a writable one at attach time and a writable loop over the verified
root is a root whose contents no longer match the hash that admitted it.

The `mount`/`umount` applets need the real flag word, so the restriction
on `mount(2)` lives in `td-init/src/mount.rs`, the only module that
composes one. Because the flags are a runtime parameter rather than a
frozen constant, FOUR assertions are the confinement: `sys.rs` declares
exactly thirteen `MS_*`/`MNT_*` constants and no more; each is
value-pinned; the option table's BITS must each be one of them (so a
bare `0x4000` cannot reach the kernel); and no module but `mount.rs` —
plus `switch_root`'s two `MS_MOVE` moves — may name one or call the two
wrappers. So both initramfses and `/etc/inittab` mount without busybox,
and `td-boot` attaches the verified root loop without it through the
`LOOP_SET_FD` request above: nothing td-boot runs is a third-party
program but D6's td-luks, with which the deployment initramfs opens an
encrypted volume (`td-install/DESIGN.md` D6). Neither initramfs nor the
real root packs the multicall. Nothing td runs is a third-party program
bar the Rust userland it builds from source.

Deliberately NOT in that surface:
`pivot_root(2)` (it fails on the initramfs rootfs, so switch_root moves
the mount as util-linux and busybox do), `fork`/`execve` (`Command` plus
the safe `CommandExt::exec` cover both), `dup2` (`Stdio::from(File)` wires
the console), and any signal handler — which is why td's init supports no
`ctrlaltdel`, `shutdown` or `restart` inittab action. A THIRTEENTH syscall,
a new `MS_*` bit, or a second scoped `#[allow]` is an amendment here;
`td-init/src/main.rs`'s confinement tests assert all three against the
crate's own source, since the compiler alone cannot.
