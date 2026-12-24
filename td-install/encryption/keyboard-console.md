# Keyboard console

One part of `td-install/ENCRYPTION.md`, which holds the scope, the
authentication and recovery policy and the index of parts; read it
first. A quoted section name in these parts names the part or section
that index lists.

This section gives the selector's recovery flow a screen and keyboard
beside the serial line. What the installer does with it is "Activation".

The built-in command line (DESIGN.md "Full-system volume consumers")
names `console=tty0` before `console=ttyS0,115200`. Linux writes its
messages to every console the command line names and makes the last one
`/dev/console`, so kernel messages reach both the foreground virtual
terminal (VT) and the serial line, while `/dev/console`, and with it the
initial standard streams of both initramfs' init, stays `ttyS0`. The
PID-1 initramfs entry probes output before starting mount helpers or the
shell: a working console remains their stdout and stderr, while a failed
console moves both to the cpio's `/dev/kmsg`. Input stays inherited.
`MEDIA.md` "Live boot diagnostics" owns this setup and its logging policy;
a child tool's diagnostic write must not inherit an already rejected
serial sink. The prefix appears once per kernel entry, so the
selector-to-deployment `kexec` carries `console=tty0 `, 13 bytes with
its separator, twice, inside the command-line budget DESIGN.md states.

The kernel carries the firmware framebuffer: `CONFIG_SYSFB_SIMPLEFB`
presents a UEFI GOP framebuffer whose pixel format simple-framebuffer can
describe as a `simple-framebuffer` device, and `CONFIG_DRM_SIMPLEDRM`
drives it with DRM's fbdev emulation, so fbcon draws the VT on any such
display before, or without, a native driver. Both are pinned and held by
the resolved configuration's lock as the other console and display symbols
are (the linux-x86-64 recipe); Linux 7.3.11's `DRM_EFIDRM` and
`DRM_VESADRM` require `SYSFB_SIMPLEFB` off, so neither is built, and
the legacy `FB_EFI` and `FB_VESA`, which would take a mode
simple-framebuffer cannot describe, stay off; the lock and its tests refuse
any of the four set. A native
driver takes the display over. In Linux 7.3.11 `sysfb_init` is a device
initcall in `drivers/firmware`, linked after the GPU drivers, and
virtio-gpu (as virtio-vga) and i915 remove a conflicting firmware
framebuffer and disable sysfb when they probe its device; so on a
machine they drive, simpledrm never binds, fbcon draws on the native
driver's framebuffer and that card is `card0`. A native driver whose
probe is deferred past that point removes simpledrm's device when it
binds, and fbcon moves to it, but its card may then not be `card0`:
DRM takes the lowest free minor, and simpledrm's is freed only once
nothing holds it open. On a
GOP display td has no driver for, simpledrm's card is `card0`
(td-compositor/DESIGN.md says what the compositor does with it). A GOP
mode simple-framebuffer cannot describe gets no framebuffer and no
fbcon.

The VT uses the kernel's built-in keymap, `defkeymap.map`, which is US,
whatever layout the installed system uses: nothing in the selector loads
a keymap. The kernel reads key positions, not legends (PS/2 scan codes
and USB HID usages both name positions), and the keymap turns the top
row's keys, unshifted, into `1` to `0` from left to right. So a keyboard
whose top row carries those digits in that order, shifted or not (AZERTY
shifts them), enters the recovery key's digits whatever its printed
layout. The selector does not change Num Lock. The kernel starts the VT
with it as the boot parameters report it, which on td's firmware entry,
the EFI stub's zeroed parameters, is off; with it off the keypad's digit
keys send cursor-key escape sequences, which td-protector's codec
refuses by byte, prompting again, and pressing Num Lock makes them
digits. The reseal answer is read under the same keymap, so on a
keyboard whose letters sit elsewhere (AZERTY's A and Q) `reseal` is
typed at its US key positions, which td-boot's mirrored line before the
question says; a mistyped answer declines, the safe answer, which leaves
the header unchanged.

Which terminal `/dev/console` is cannot be learned from its descriptor:
`fstat` on any open of `/dev/console` reports the console device, 5:1,
never the terminal behind it, and `/dev/tty1` is 4:1. Both td-boot and
secret-line therefore read `/sys/class/tty/console/active`, up to 4096
bytes, one sysfs page, whose last space-separated entry names the
terminal `/dev/console` is (Linux 7.3.11's `show_cons_active` lists the
enabled consoles with `/dev/console`'s last). An entry `tty1`, or
`tty0`, which names the foreground VT and so tty1 here, means the VT is
`/dev/console`; any other name means it is not. Both initramfs mount
sysfs before td-boot runs, and no ioctl is needed for this.

td-boot writes each console line to standard error and, in both
initramfs, the same bytes to `/dev/tty1`, opened once, write-only,
`O_NOCTTY` and `O_NONBLOCK`: in the selector's `on-volume boot` and
`live-boot`, and in the deployment initramfs's `on-volume mount-root`,
`on-volume mount-var`, `admit`, `root-loop`, `live-root` and
`live-seed`, the verbs those inits run. No other run mirrors, so the
running system's VT, which the compositor's display covers, gets
nothing from td-boot. The deployment initramfs's `os-release`
(DESIGN.md, "Installed startup menu") does not mirror either: it runs
once `/sys` is unmounted, and all it can lose is a label. A line
is mirrored whole, after its standard-error write. There is no mirror
when `/dev/console` is the VT, or when `active` cannot be read or
parsed, so no line is written twice to one terminal. Nothing waits on
the mirror: a mirrored write that would block or is short (a VT stopped
by Scroll Lock or `^S`) is abandoned for that line, and the next line is
tried afresh, so a stopped VT misses lines only while it is stopped; any
other failed write that is not a hard error skips its line the same way. A
mirror that cannot be opened, or whose write fails with a hard error
(`EIO`, `ENXIO` or `EBADF`), is said once on standard error and dropped
for the rest of the run.

A diagnostic succeeds when its complete record reaches standard error
(including its flush) or the screen. A serial `EIO` therefore cannot
abort a boot whose screen received `TD-BOOT-VOLUME`. If both paths fail,
these early-boot verbs try one nonblocking write of the complete record
to `/dev/kmsg`; the descriptor is closed immediately, so it cannot pin
`/dev` across a later unmount. A short or failed write is not delivery.
When every path fails, the original standard-error error still propagates.
The first successful fallback reports the standard-error failure and its
selected device, best effort, once per process. A later flush does not
revisit a failed standard-error sink after successful fallback delivery.
Ordinary runtime commands retain their standard-error failure behavior;
only the named early-boot verbs enable the fallbacks.

td-boot's own standard-error writes are blocking, so a serial line held
by flow control (XOFF from a console server) holds td-boot at its next
line, and so holds the VT's prompt too, which td-boot has not yet
reached: that step is not bounded. Nothing td-boot prints carries a
secret, mirrored or not: the recovery key reaches it only through
secret-line's pipe, and protector secrets and the volume key only
through descriptors. Before its first recovery prompt td-boot prints one
line naming the entry: the 48 digits on the keyboard's top row,
unshifted, spaces or hyphens between groups optional, keypad digits only
with Num Lock on. Before the reseal question it says that the answer is
typed at its US key positions. The prompts themselves are `td recovery
key: ` and the reseal question's.

The kernel keeps writing its own messages to both consoles at the default
console loglevel, so a late one (a USB hot-plug, a driver probe) can
print over a prompt on either line. Nothing re-prints the prompt: the
entry being typed is unaffected, since the line discipline holds it and
echo is off, and no message the kernel prints carries what was typed.

td-init's secret-line keeps its one operand and takes no device operand.
It opens two fixed lines, each read-write, `O_NOCTTY` and `O_NONBLOCK`:
`/dev/console`, which the command line makes the serial console, and
`/dev/tty1`, the first VT. That is the foreground VT, since nothing in
either initramfs switches VTs; `/dev/tty0` would name whichever VT is
foreground when opened, so the applet names tty1 to fix the identity.
Its node is devtmpfs's: both initramfs mount devtmpfs on `/dev` first,
which shadows
the cpio's own `/dev`, and the VT driver registers `tty1` whenever
`CONFIG_VT` is set, with or without a display or keyboard, so the
selector cpio needs none, and a check requires the node in the booted
selector. When `active` says `/dev/console` is the VT (a firmware load
option naming `console=tty0` last does that), the two names are one
terminal and the applet opens `/dev/console` alone as its one line; so
it does when `active` cannot be read or parsed. Termios is saved once
per terminal, before anything changes it, so a restore never writes back
settings the applet itself silenced.

No step waits on one line's output while the other could be read, so a
line stopped by flow control (a VT stopped by Scroll Lock or `^S`, a
serial line held by XOFF from a console server) cannot stop entry on the
other, and no path halts on a transient stop. With one line or two, the
applet sets a line with a plain `TCSETS` with its readback and a
non-draining input flush, `TCFLSH` with `TCIFLUSH`. For each line,
serial first, echo-off is applied with `TCSETS` and read back, then
that flush, which discards what was typed before it, under either
setting; what arrives after it is not echoed and is read. Only once
every line it kept is silent and flushed does the applet write the
prompt to each, so a key typed on a line before that line's flush is
discarded. A line that cannot be opened, or whose settings cannot be
read, is skipped untouched; one whose settings cannot be set or read
back as computed is skipped with its settings restored and its input
flushed; a note naming either goes to the line that remains. A VT that
opens but has no display or keyboard is kept; it never completes an
entry. With no line left the applet fails with status 1, which td-boot
treats as any other failure of the applet: it refuses boot and halts.

Prompt and note bytes are queued per line and written through the
non-blocking descriptors. A write that would block (`EAGAIN`) or is
interrupted (`EINTR`) leaves the line's queue as it was, and a short
write leaves the rest from its offset; either way the line stays
readable and its queue is finished when `poll(2)` reports `POLLOUT` for
it. A line is dropped only on a hard error: a write failing with `EIO`
(which a hung-up terminal also returns), `ENXIO` or `EBADF`, or `poll`
reporting `POLLERR` or `POLLNVAL` for it without `POLLHUP` (a hung-up
terminal reports `POLLERR` beside its `POLLHUP`, and is read, as below).
Any other write error, or a write that takes nothing, abandons that
line's queue and keeps the line readable, so it neither drops the line
nor spins on `POLLOUT`. A dropped line is restored and flushed as below,
at once and best effort, since a line gone with `EIO` may refuse its
restore, which the note then names; a note is queued on the line that
remains, before its prompt if none of the prompt was written, else on a
line of its own with the prompt again, and with no line left the applet
fails as above. Only the restores of the lines kept, and their flushes,
decide whether the entry stands. A stopped line therefore only delays
its own prompt, which appears when the line resumes, while what is typed
on it is still read.

The applet waits in that one `poll(2)` loop, with no timeout, asking
`POLLIN` of every line and `POLLOUT` of every line with queued bytes. A
canonical line is readable only once a whole record is queued or it hung
up (Linux 7.3.11's n_tty reports input only up to its canonical head), so
the wait ends at the first line that completes a record, by newline or
`^D`; a `POLLHUP` is read, so a hang-up is end of input rather than a
dropped line. When both lines are readable at once, the serial line is
read. Queued prompt bytes still unwritten when a record arrives are
discarded with the wait. That line's one record is read and judged per
line: the 256-byte bound, a longer record or one holding a newline
refused whole (status 4), and end of input at `^D` or
a hang-up (status 3; 1 where the hung-up line then refuses its restore,
as a `vhangup`ed terminal answers `EIO`, while a pseudo-terminal whose
master closed may still take it). Then every line is restored with
`TCSETS` and read back exactly, and every line, the one read included,
is then flushed with `TCIFLUSH`, which discards what was typed there
with echo off, partial or whole, and on the line read anything after its
record (a second record from a pasted key's CR LF, or keys typed after
the entry), so no unechoed digits stay queued for a later reader on any
line. A restore and a flush are each attempted whatever the other did,
here and wherever a line is dropped or skipped, and either failing fails
the run. Each line then gets one attempt at its newline, non-blocking:
echo is back on and the newline is cosmetic, so a line that is stopped
or takes it short is not waited on, since waiting there would hold an
entry already made on the other line. Only once every restore and flush
succeeded is the line written to the pipe. The reseal question runs the
same way, on both lines.

On one line, a lone stopped line waits in `poll(2)` until it resumes or
a record arrives, and keys typed meanwhile are read; the trailing
newline is attempted once. The guarantees hold: echo off before the
prompt, input before the flush discarded, the same record rules and
statuses, and the restore on every path. No path, on one line or two,
halts on a transient XOFF.

End of input on either line ends the entry and halts the boot, and
halting keeps a line that answers end of input at once from spinning
the prompt. It cannot cut short a person typing on the other line,
because an idle line never reads end of input: the kernel starts its
serial lines with modem control off (`CLOCAL`), so a serial line with
nothing attached delivers no byte and no hang-up and its read blocks,
and a VT with no keyboard blocks the same way. End of input therefore
comes only from a `^D` someone typed or a line that hung up.

`poll(2)` is td-init's eleventh syscall and `TCFLSH` the sixth of its
ioctl requests (`unsafe/td-init.md`). The keyboard console changes what a boot
shows, never what it does: an unencrypted volume's boot makes no TPM
contact.
