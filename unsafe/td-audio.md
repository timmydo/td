# `td-audio` — the ALSA playback and capture back end

One surface record of `UNSAFE.md`, which holds the rule and the
roster; read it first.

`td-audio` is the audio daemon `applications/audio.md` designs: the PCM back
end, the mixer above it, a tone fixture, and the PulseAudio-protocol server
that serves clients over a Unix socket. Nothing here creates an account
or a directory.

The protocol codec, meaning the framing, tagstruct and command table, lives
in `td-pulse-protocol`, which the daemon links through `td-pulse`.
The recipe compiles both to rlibs. Both crates forbid `unsafe` and name
no device or refused request. The only OS facilities are `td-pulse`’s
connected Unix stream, the stream's path, its io traits and errors and a
monotonic clock: the safe std transport its controllers share. Its own
tests, and the recipe's scans of every
staged file, pin this, so it adds nothing to this surface.

The recipe also links the `td-power` rlib for read-only DMI selection
of the idle playback policy. It forbids `unsafe`. The staged source
scan pins that prohibition. Closing and reopening playback uses
the existing file and PCM operations.

**Three syscalls.** `ioctl(2)`, carrying exactly the eleven PCM requests
`applications/audio.md#reaching-the-hardware` pins and the five control
requests of the card's mixer; `poll(2)`, which is how a writer waits for
the device to make room and how the daemon waits on its clients and its
device together; and `getsockopt(2)`, pinned to
`SOL_SOCKET`/`SO_PEERCRED` with a 12-byte `struct ucred`, which is how
`applications/audio.md#the-daemon-and-its-account` authorizes a peer.
Everything else rides `std`: the PCM node is an ordinary `std::fs::File`
opened nonblocking with `O_WRONLY` for playback or `O_RDONLY` for
capture. `/proc/asound/pcm`, each card's `id` and whether it has a `usbid`
are ordinary reads, and the socket is a
`std::os::unix::net::UnixListener`. There is no descriptor adoption and
no mapping — the plain shape td-kexec, td-netd, td-init, td-login,
td-svc, td-util, td-sh and td-jail have.

**`getsockopt(2)` is one syscall onto a wide space of operations, exactly as
`ioctl(2)` is,** so the surface is the (level, option) PAIR rather than the
number in `rax`: `SOL_SOCKET` (1) and `SO_PEERCRED` (17), both pinned by
value, with the 12-byte length pinned too and the length the kernel writes
back checked rather than assumed. `SO_PASSCRED` is 16 and `setsockopt(2)` is
syscall 54 — the neighbours a slip reaches — and the confinement tests refuse
both by name. A second option, or `setsockopt`, is an amendment here.

**One scoped `#[allow]`, on the raw entry point and nowhere else.** Not on
`mod sys;`: a module-level allowance exempts every line of the module, so
a second, arbitrary `unsafe` block appended to `sys.rs` would pass every
confinement test. The function-level allowance is sufficient on its own,
so the module-level one does not exist.

**The bound is a count of the keyword, not a match on its shape.** Shape
matching does not hold; each of these defeats it: a block comment
between the keyword and its brace, which is not whitespace and so
survives the squeeze; a `cfg_attr` wrapping the allowance, which is not
the literal an attribute counter looks for; and `//` inside an ordinary
string literal, which blinds a line-comment strip for the rest of that
line. Stripping
comments cannot be made exact either — Rust block comments nest, and a
string may contain a comment opener — so the tests count occurrences of
the keyword itself, per file, against a pinned number. Rust has one
spelling of it and no way to introduce a region without the text being
present.

**The pins carry no slack, and that is what makes them a bound.** A count
with room in it is a budget: delete a sentence that names the keyword,
add a region that uses it, and the total does not move. So the budget is
spent to nothing. Each pin equals exactly the tokens that must be there —
the crate-level denial in the root, the scoped allowance and its block in
`sys.rs`, three across the scanned set — and no comment in either file
may name the keyword; the prose says "the keyword" instead. The
staged-source scan in the recipe pins the same numbers over the bytes
that ship, and the conditional-attribute form is refused outright, since
it can spell any attribute the other assertions name.

**And the scanned set is derived, not written down.** A list somebody
typed, unchecked against the files the compiler reads or the recipe
stages, misses a file in `src/` reached by an include-by-path, which
needs no module declaration and can carry its own allowance. So the
crate's list is checked against the directory, subdirectories are
refused, include-by-path is refused, module declarations are read from
whole file text rather than line by line, and the recipe's scan is built
from the `WriteFile` steps the recipe emits rather than from the module
table those steps happen to be generated from. The counts and the shapes
bound what is scanned; these are what make "what is scanned" mean the
crate.

**One inline-assembly block, with five argument registers.** `getsockopt(2)`
takes five arguments; the ioctls and `poll` reach the same block through a
three-argument forwarder that supplies zeros. That is deliberately one
register mapping rather than two: `r10`, not `rcx`, is the fourth syscall
argument, and a second block would be a second place to get that wrong.

**The eleven requests, each pinned by value:** `PVERSION` (`0x80044100`),
`INFO` (`0x81204101`), `HW_REFINE` (`0xC2604110`), `HW_PARAMS`
(`0xC2604111`), `SW_PARAMS` (`0xC0884113`), `DELAY` (`0x80084121`),
`PREPARE` (`0x00004140`), `START` (`0x00004142`), `DROP` (`0x00004143`),
`DRAIN` (`0x00004144`), `WRITEI_FRAMES` (`0x40184150`). A twelfth PCM
request is an amendment here. `ioctl(2)` is one syscall onto an unbounded
space of operations, so the number in `rax` is not the surface — the
request in `rsi` is.

**The card's mixer, five control requests, each pinned by value.** A codec
boots with its output amplifiers muted and its master gain at the bottom,
and the kernel leaves them to userspace, so the active output's card,
and for the microphone mute and a recording each card with a microphone
(`applications/audio.md#reaching-the-hardware`, "The microphone mute" and
"Which microphone"),
has its control node, `/dev/snd/controlC<card>`, opened read-write and
`O_NONBLOCK` by `card.rs` alone
(`applications/audio.md#reaching-the-hardware`, "The card's mixer"), for
`ELEM_LIST` (`0xC0505510`), `ELEM_INFO` (`0xC1105511`), `ELEM_READ`
(`0xC4C85512`, a headphone or microphone jack's state,
`applications/audio.md#reaching-the-hardware` "Ports"), `ELEM_WRITE`
(`0xC4C85513`) and `TLV_READ` (`0xC008551A`). They are composed through
a second composer over the same shared one, naming the control type byte
`'U'` as the PCM composer names `'A'`. Adding, replacing, removing or
locking an element, writing a TLV, `SUBSCRIBE_EVENTS`, the card, hwdep,
PCM, rawmidi and UMP enumeration requests and the power requests are
refused by name; a sixth control request is an amendment here.
`ELEM_LIST` is the one that carries a pointer: its wrapper builds the
80-byte `snd_ctl_elem_list` itself, names the page's own capacity as
`space`, and refuses a `used` the kernel reports beyond it. `TLV_READ`'s
wrapper writes the head of `snd_ctl_tlv` itself, so the `length` the
kernel may write past it is the buffer's own room; a longer tree is the
kernel's `ENOMEM`. `ELEM_INFO` and `ELEM_WRITE` take `ElemInfo` (272
bytes) and `ElemValue` (1224 bytes) newtypes. A test mirrors each
structure from `<sound/asound.h>` with `#[repr(C)]` and has the compiler
measure every length and offset these use.

**No `mmap(2)`, and that is the design rather than an omission.**
`applications/audio.md#reaching-the-hardware` refuses the mapped-ring
machinery outright: `SNDRV_PCM_ACCESS_RW_INTERLEAVED` drives the device
through write ioctls and `poll`, and the kernel paces the writer. Taking
the mapped ring would add a status page, a control page, `SYNC_PTR` and
shared-memory boundary arithmetic to the surface in order to save a copy
that is under 200 KiB/s at 48 kHz stereo `S16_LE`. The confinement tests
refuse `SYNC_PTR` by name.

**The control node is named once.** Its path literal appears in
production code in `card.rs` alone, which the tests hold, and the refused
control requests are refused as DECLARED constants; that is a narrower
claim than "refuse the names crate-wide" and it is the accurate one,
because a request number the code composed inline would not be caught by
a name-based scan. What closes that gap is a different test: every call
site is pinned WHOLE, and each composer is used only where a request
constant is declared, so an operation outside the roster has nowhere to
be written.

**Desktop voice.** Capture uses an ordinary nonblocking file read on
the verified capture PCM and the existing configure, prepare and
start requests. The compositor-only socket uses the same peer check
as the native socket. Neither `READI_FRAMES` nor `READN_FRAMES` is
admitted. See applications/audio.md, “Desktop voice prompts”.

**The request numbers are composed from the pinned struct lengths.** The
size field of an `_IOC` request encodes how many bytes the kernel copies, so
`0xC2604111` and the 608-byte `snd_pcm_hw_params` are the same fact written
twice. `sys.rs` writes it once: `ioc(dir, nr, LEN)` derives the request from
the length, and changing the length changes the request, which the kernel's
dispatch answers with `ENOTTY` rather than with a copy of a size nobody
intended. A test pins the resulting values against a compile of the UAPI
header, so a WRONG length cannot hold still either.

That prevents one of the two failures, not both. The kernel copies the
encoded number of bytes through whatever pointer it is handed and cannot
know how large the caller's allocation is, so a correct request with an
undersized buffer is still an out-of-bounds write. The second half is
discharged by type: `PcmInfo`, `HwParams` and `SwParams` are newtypes over
fixed-size arrays, one per request, and no call site sizes a buffer or
composes a request by hand. `WRITEI_FRAMES` is the one request whose payload
length is not fixed by its type — it names a frame count the kernel reads
through a caller pointer — and its wrapper refuses a count the slice cannot
back before any pointer is passed.

**Every constant here is an x86-64 fact.** `snd_pcm_uframes_t` and
`snd_pcm_sframes_t` are pointer-width, so the 608-byte layout, the request
that encodes it, `DELAY`'s argument and `snd_xferi` all differ on a 32-bit
target, and `_IOC`'s own bit layout differs on some architectures again. A
`compile_error!` refuses any other target rather than letting a second
architecture inherit these numbers and issue well-formed ioctls with the
wrong size field — which is exactly the out-of-bounds case above.

**The socket is not the gate; the peer's uid is.**
`applications/audio.md#the-daemon-and-its-account` puts the socket at
`/run/td-audio/native` with mode 0666 in a 0755 directory, deliberately,
so that a jailed application can reach it — and authorizes on
`SO_PEERCRED` instead, "in code that can say why it refused". The
credentials are set by the kernel at `connect(2)` and cannot be forged
by the peer, which is why `applications/audio.md#the-wire-protocol`
authenticates this way rather than by the cookie; the cookie is still
parsed at its exact 256-byte length and then ignored.

Confinement tests inventory every source file, pin all three syscall numbers
by value, pin the socket level and option by value, pin all sixteen request
compositions, pin the single inline-assembly block whole and every call site
whole, hold the raw entry point private and unnamed outside its definition
and calls, pin the per-file count of the keyword itself, count unsafe regions
in every syntactic form, check the scanned list against the files on disk and
the recipe's scan against the steps it stages, refuse the inner attribute form
of the allowance, refuse a conditionally written attribute, a block comment, an
include-by-path, a subdirectory, and a module declared outside the crate root,
and refuse the mmap family, the capture transfers, the control requests
outside the five, and the control-node path literal outside `card.rs`. A
fourth syscall, a twelfth PCM or sixth control request, a second socket
option, a second scoped allowance, or any descriptor adoption is an
amendment here and in `applications/audio.md` in the same landing.
