# Audio

One part of `APPLICATIONS.md`, which holds the model, premises and
trust boundary and lists every part; read it first.

## The PulseAudio protocol

Start from what the application dials, not from what the ecosystem
currently ships. Firefox's audio layer is **cubeb**, whose Unix backends
include `pulse` (Rust and legacy C), `alsa`, `jack`, `oss`, `sndio` and
`sun`. **On a PipeWire desktop today, Firefox reaches it through
`pipewire-pulse` — a PulseAudio-protocol server.** "Firefox on PipeWire"
is Firefox speaking Pulse to a socket with PipeWire behind it.

That framing is deliberately about what the shipped binary *selects*
rather than about what cubeb's tree contains, because the second is a
moving target. Whether cubeb has an upstream PipeWire backend does not
matter to this decision: a PulseAudio socket serves Firefox either way,
since it is what the binaries in circulation select and what every
PipeWire system already presents. td serving the Pulse protocol is
correct under both readings; td serving PipeWire's native protocol is
correct only under one, and costs a second protocol either way. **What
the shipped build reports at runtime settles it** — one line of
`about:support`, not an argument.

A second fact narrows it to one door: **official Mozilla builds compile
only the Pulse backend** (ALSA support was removed and re-requests are
WONTFIX), and the seed td repackages is that official build. So no
amount of exposing `/dev/snd` into the jail can ever
give Firefox sound — it would be serving a backend the binary does not
contain. A Pulse-protocol server on a socket is not one option among
several; it is the only interface the target application speaks.

The costs are asymmetric in the same direction. A minimal Pulse server
is order 10⁴ lines. A PipeWire-native audio server is 40–70k, **and
would still need a `pipewire-pulse` equivalent on top to serve cubeb** —
PipeWire-first means implementing two protocols to get sound, Pulse-first
means one. PipeWire native remains genuinely required for the ScreenCast
and Camera portals, whose APIs hand the client a PipeWire remote
descriptor and node id; that is a separate, later design whose driver is
video, not audio.

Build `td-audio` around an internal `AudioSink`/mixer boundary a future
PipeWire service could reuse, and record that this is sequencing rather
than a vote against PipeWire.

## What the sandbox expects to find

Verified against upstream `common/flatpak-run-pulseaudio.c`: flatpak
discovers the host socket and presents it read-only at the fixed path
**`/run/flatpak/pulse/native`** — *not* at `$XDG_RUNTIME_DIR/pulse/native`
— and sets `PULSE_SERVER=unix:/run/flatpak/pulse/native` plus
`PULSE_CLIENTCONFIG=/run/flatpak/pulse/config`, whose generated content
includes **`enable-shm=no`**. td keeps those exact client-visible paths
and bytes, adds `autospawn=no`, and makes `native` a fixed alias into a
read-only bind of the service runtime. The directory bind is deliberate:
unlike a bind of today's socket inode, it exposes the replacement pathname
after td-svc restarts the daemon. The highest private ancestor is a read-only
mountpoint, making the generated configuration and both private directories
immutable: the application cannot rename an ancestor, recreate the fixed
path and replace the policy.
Before creating the jail, td-jail also completes a bounded connection to the
resolved socket. A dead daemon's leftover socket inode is therefore not
authority and cannot admit a permanently silent application.

`enable-shm=no` is a gift: upstream already forces sandboxed clients onto
plain socket data, so a server that declines both the SHM and memfd
feature bits in the handshake matches what every flatpak app on every
distro does today. That removes SCM_RIGHTS, pool and block identifiers,
release/revoke synchronisation, seal policy, and recovery from a client
dying with blocks in flight — collectively the largest and most
lifetime-hazardous part of the protocol — from v1 entirely.

If an app requests `sockets=pulseaudio` and the daemon is unavailable,
the launch fails *before* starting it rather than producing an
apparently healthy but permanently silent session.

## The wire protocol

Frames are a 20-byte descriptor of five big-endian `u32` — `length`,
`channel`, `offset_hi`, `offset_lo`, `flags`. `channel == 0xFFFFFFFF`
marks a control frame carrying a **tagstruct**; any other channel is
stream data for that playback stream, with `flags` as the seek mode. A
tagstruct is type-tagged values (`L` u32, `B` u8, **`1`/`0` boolean
true/false**, `t`/`N` string, `x`
arbitrary bytes, `R`/`r` u64/s64, `U` usec, `T` timeval, `a` sample
spec, `m` channel map, **`V` volume**, `v` cvolume, `P` proplist, `f`
format info). Two of those, gotten wrong, produce a decoder that fails
only against real clients: a boolean is its own pair of tag bytes and
is NOT a `B`, which is an arbitrary byte, so a schema expecting `B`
where libpulse writes `1` desynchronises the whole packet; and `V` (a
single volume) is distinct from `v` (a channel volume vector) and is
required by the sink-info schemas listed below. It is self-describing
**at the value level and not at the message level**, and that
distinction is the one the decoder turns on. Every value carries its
type tag, so a parser can walk a tagstruct and skip values without
knowing what they mean — but nothing in the encoding says how many
values a given command carries or what each one *is*. That comes from
the command number and the negotiated version. So the decoder still
needs version-conditioned schemas, exact packet-exhaustion checks, and
bounded strings and proplists; what it does not need is to guess at
framing. The tags make a malformed packet *detectable*, and the schemas
are what make a well-formed but unexpected one an error.

Advertise **version 35** and parse each command at
`min(client_version & PA_PROTOCOL_VERSION_MASK, 35)`. **The mask is not
decoration**: `min(client_version, 35)` on the raw word is wrong in the
dangerous direction, because the `AUTH` version field
carries protocol FEATURE bits in its high half — the SHM and memfd
negotiation flags this design clears two sentences later — so an *older*
client that sets one of them presents a raw word far above 35 and would
be parsed at 35, against schemas it does not speak. Mask first, cap
second, and negotiate the feature bits separately, which is the same
order libpulse itself uses. A lower version would shrink the schemas but
steer clients into downgrade paths nothing in the ecosystem exercises —
`pipewire-pulse` answers 35, so 35 is what modern libpulse is tested
against. Authenticate by `SO_PEERCRED` uid rather than by the cookie
(which is still parsed at its exact 256-byte length and then ignored),
and clear both the SHM and memfd feature bits in the reply.

Playback needs: `AUTH`, `SET_CLIENT_NAME`, `GET_SERVER_INFO`,
`GET_SINK_INFO`/`GET_SINK_INFO_LIST`,
`GET_SOURCE_INFO_LIST` (an **empty list** to a player, not an error, so
device pickers see "no microphone" rather than a broken server; a
controller or the compositor is shown
`applications/audio.md#reaching-the-hardware`'s microphone controls),
`SUBSCRIBE`, `CREATE_PLAYBACK_STREAM`, stream-channel writes,
server-initiated `REQUEST` byte grants,
`CORK`/`FLUSH`/`PREBUF`/`TRIGGER`/`DRAIN`, `GET_PLAYBACK_LATENCY`,
per-stream volume and mute, `UPDATE_PLAYBACK_STREAM_PROPLIST`,
`DELETE_PLAYBACK_STREAM`, and the `STARTED`/`UNDERFLOW`/`OVERFLOW`
events. `REQUEST` is what makes sound happen at all — without byte
grants the client writes one buffer and stops forever.

The negotiated target and prebuffer are equally load-bearing. The client's
working `tlength` is raised to at least the selected device ring plus one
transfer period (while a larger bounded request is preserved), so completing
a short client threshold cannot deliberately start an underfilled ring with
no software refill reserve behind it. `maxlength` is raised when needed to
contain that target. An omitted threshold uses Pulse's `tlength + one frame -
minreq` default, while an explicit threshold is capped there.
`PREBUF` and `FLUSH` arm it; `TRIGGER` and
`DRAIN` release it, including a drain issued while the stream is empty.
Copying the last private-queue frame into a still-playing device ring does
not rearm it and does not report `UNDERFLOW`. Each exhausted stream keeps the
absolute endpoint of the samples the device accepted. A contiguous-output
refill accepted before the shared playhead reaches that endpoint extends the
same audible run. A refill after peer-only output is a distinct run and cannot
erase the earlier gap, even if it enters the ring before the playhead reaches
that gap. If the playhead reaches an exhausted endpoint first, that stream
alone underflows and rearms its negotiated threshold even when another stream
keeps the device running. Each event carries that candidate's exact
stream-local byte endpoint. One service pass emits at most 32 positions; a
shared 1,024-record ceiling covers both live discontinuous runs and queued
event positions. A due candidate keeps its run reservation until the exact
event replaces it; a full record budget backpressures that stream's next
discontinuous run rather than dropping, coalescing, or growing another queue.
`STARTED` for an already accepted later run waits until every older batched
`UNDERFLOW` position has been emitted.
Corking preserves the endpoint, but crossing it while the stream remains
corked consumes the candidate without an event or rearm. Completing an active
`DRAIN` likewise suppresses the event while acknowledging the drain. Device
XRUN recovery resolves the accepted endpoints against the discarded device
epoch rather than inventing a second, device-global underflow rule.
Device shutdown releases every stream's gate before its bounded drain.
Because streams share one device ring, an accepted unreleased contribution
blocks another stream's finite-tail start until the ring is full, that stream
is explicitly released, or its owner removes it; removal releases unavoidable
frames already mixed into the shared ring rather than stranding every peer.
Deletion or disconnect still discards that stream's private, unmixed queue, as
Pulse stream teardown does; a client that needs its tail played must `DRAIN` or
keep the stream alive through a bounded downstream-drain interval.
On the [T14s Gen 4 type 21F9](../KERNEL-POWER.md), the daemon closes
the `ALC257 Analog` playback PCM after five seconds with no playback
streams, recording worker, pending mix or device audio and the device
stopped. Card controls, jack polling and output discovery stay available.
The next stream reopens the selected node through the usual identity,
format and ring checks before mixing, retaining the card handle and
cached ports and reapplying hardware mute. An open failure is reported
immediately. The daemon keeps the queued audio for one retry after
100 ms, then follows the normal device-loss path. This does not
open a capture device or change capture permissions.

An idle mixer leaves the device clock alone. On an ALSA device advertising
batch transfers, an explicit drain can end inside the last hardware period.
When no real audio is runnable, the mixer completes just that partial period
with silence so the device can consume the client's final frame. The padding
advances the shared output position and carries no client's frames. Once
real audio is runnable, the daemon fills every whole-period slot in the
prepared ALSA ring before `START`. `TRIGGER`, `DRAIN`, bounded device shutdown,
an explicit zero prebuffer, or crossing a non-zero prebuffer while the device
is stopped may release a complete finite tail before that boundary. Reaching a
negotiated target below one period must also release it, or a grant-respecting
client can receive neither output nor another grant. A queue that is merely
empty or below one device period between continuous client writes after START
is not such a release. An
unreleased sub-period remainder is not polled as writable: the client socket
wakes the loop when more audio or a release arrives, and that wake also
discovers and recovers a device underrun before transferring more samples. A
period is the maximum transfer size rather than implicit audio. When every
runnable stream holds less than one period, the mixer writes the largest
explicitly released tail. A continuous peer contributes across that whole
interval when it can do so without emptying; otherwise it retains at least one
frame rather than having its whole available run mistaken for silence. If no
stream is released, the mixer waits. One client's remainder therefore cannot
block a peer's `DRAIN`, while neither stream gains invented zero frames. The
same predicate applies after recovery and during shutdown. These are
continuity rules, not latency polish: starting on the first fragment, draining
a continuous
remainder, or padding its last fragment makes the device consume faster than cubeb
refills and turns valid samples into a phase-reset or silence-separated
waveform. The host oracle refuses a long quiet interval and evaluates the
overlapping fixed-window waveform independently of a bounded device-recovery
phase edge;
it does not claim that a software stack can prevent every playback XRUN.

**Latency is not polish.** The latency a client derives must be the stream
frames still queued before the mixer, plus any conversion or resampler
delay, plus `SNDRV_PCM_IOCTL_DELAY`'s complete kernel-and-device delay,
every count converted at the actually-negotiated rate. Absent, the audio
clock never advances and video stalls or free-runs; fabricated, the clock
is offset by exactly the hidden buffer, which is lip-sync error, jumpy
seeking, and cubeb sizing its callbacks against a phantom margin.
A constant 50 ms is not an implementation.

**The reply carries that latency in two parts, and the split is
Pulse's.**

- `read_index` counts the stream's bytes that have reached the mixer,
  heard or not.
- `sink_usec` is only that stream's unheard share of the mixer and the
  device.
- libpulse's `calc_time` takes `read_index - sink_usec`, transport time
  aside, as the position being heard. cubeb hands that position to
  Firefox as the audio clock.
- The client adds `write_index - read_index` itself for the whole
  latency.

So a `read_index` of played bytes, or a `sink_usec` that includes the
stream's queue, subtracts the latency twice, and the clock trails the
sound by all of it. td-audio's tests apply `calc_time`'s arithmetic to a
reply and require it to give what the device played, within the
microsecond each conversion truncates.

Two places where td-audio departs from Pulse:

- **Cork.** For a corked stream `calc_time` skips the subtraction and
  takes `read_index` alone. Real Pulse makes that true by rewinding the
  sink on cork. td-audio does not rewind, so for about one device delay
  after a cork, while the corked stream's tail plays out, `read_index`
  is ahead of what has been heard. cubeb's interpolated clock is not
  updated while corked, so Firefox does not see it.
- **Flush.** A flush discards the queue by counting it as read, so
  `read_index` jumps to `write_index`. Real Pulse instead rewinds
  `write_index`. cubeb never flushes.

Three refinements, all in the direction of "the sum is harder than it
looks". **Do not double-count**: bytes already accepted
that have been handed to the mixer are represented in the mixer queue,
so adding both the accept counter and the queue counts them twice, and
the resulting clock runs ahead of the sound by exactly the overlap.
Track one position per stream and derive the rest from it. **A Pulse
timing reply is not a scalar**: it carries timestamps plus read and write
indexes, and clients compute latency from those — so the server must
report a consistent *set*, not one number squeezed into a field. And
**per-stream `DRAIN` cannot map to ALSA `DRAIN`**, which drains and stops
the shared mixed PCM — draining one stream would silence every other
app. A stream is drained when its own output-frame position has been
consumed by the device, which is bookkeeping against the mixer rather
than an ioctl; the ALSA `DRAIN` in the roster exists for shutting the
device down, not for serving this command.

**Do not write the command table from memory.** Capture it: run the
pinned runtime's own libpulse and Firefox against a logging stub —
Web Audio, a local video, pause, seek, mute, tab close, and a
deliberately slow sink producing underruns — and commit the captures as
golden fixtures. This is the `.filez` rule again: the bytes in tree are
the oracle.

**Two plausible commands are never sent.**
`pa_context_get_sink_info_by_name` sends `GET_SINK_INFO` (21)
with the name and an invalid index rather than `LOOKUP_SINK`; and
`pa_stream_set_name` sends `UPDATE_PLAYBACK_STREAM_PROPLIST` (81) with a
`media.name` property rather than `SET_PLAYBACK_STREAM_NAME`. Both
survive in the protocol for clients older than anything td ships.
The admitted property is one bounded UTF-8 string with exactly one final NUL
and none inside it. A raw or interior-NUL value is refused before stream
identity is allocated; otherwise the stored name and its later tagged reply
would be different values.
Implementing the two names above would therefore add code no client
exercises while leaving the paths clients actually use unhandled — the
exact failure this capture rule exists to prevent. The server-to-client
numbers cannot be captured from a client at all, so each was established
by sending a candidate and observing which libpulse callback fired: a
firing callback names the command, a wrong packet shape fails the
connection instead, and `UNDERFLOW` is pinned twice over because
`pa_stream_get_underflow_index()` returned the exact `s64` offset the
candidate carried.

## Reaching the hardware

Direct ALSA PCM in **`SNDRV_PCM_ACCESS_RW_INTERLEAVED`** mode. The trap
to refuse is assuming ALSA-direct means the full mmap machinery — mapped
ring, status and control pages, `SYNC_PTR`, boundary arithmetic. None of
it is needed: RW mode drives the device with ordinary write ioctls and
`poll`, and the kernel paces the writer. At 48 kHz stereo `S16_LE` the
copy that mmap would avoid is under 200 KiB/s, so shared-control-page
correctness is not a dependency worth taking for v1.

The roster is nine to twelve requests — `PVERSION`, `HW_REFINE`,
`HW_PARAMS`, `SW_PARAMS`, `PREPARE`, `START`, `WRITEI_FRAMES`, `DELAY`,
`DROP`, `DRAIN`, with `STATUS` optional — each pinned by value.
`INFO` is **not** optional once discovery reads `/proc/asound/pcm`: it is
what confirms the node just opened is the playback device that file named,
and a daemon that skips it is trusting a path string on a real machine.
The struct discipline is td-compositor's `EVIOCGABS` argument arriving at
a bigger struct: `snd_pcm_hw_params` is **608 bytes** (verified against
the pinned `linux-7.3.11` `include/uapi/sound/asound.h`: 4 + 8×32-byte
masks + 21×12-byte intervals + 24 + an 8-byte `fifo_size` naturally
aligned at offset 536 + 16 + 48, no padding), and the kernel copies all
608 in *and* out with no length negotiation.

The pin has a property worth stating, and worth stating **narrowly**:
the ioctl request number encodes the argument size. `_IOWR('A', 0x11,
struct snd_pcm_hw_params)` is `0xC2604111`, in which `608 << 16` is
`0x02600000`. Composing the request constant *from* the pinned length
means the two cannot drift apart in the source: change the length, get a
different request number, and the kernel's dispatch refuses it with
`ENOTTY`.

What that does **not** do is validate the buffer. The kernel copies the
number of bytes the request encodes, through whatever pointer it is
given; it has no way to know how large the caller's allocation is. So
passing the correct request number with an undersized buffer is still an
out-of-bounds write, and the encoding prevents only the *other* failure —
being tricked into a copy of a length nobody intended. The buffer's size
is a separate obligation, discharged the way td discharges it elsewhere:
the argument is one type whose length is a tested constant, and no call
site composes a request or sizes a buffer by hand. Both halves are
needed.

`SNDRV_PCM_IOCTL_DELAY` already reports the complete number of frames from
the application-visible ring through the device output. The `fifo_size` in
`snd_pcm_hw_params` is the configured FIFO capacity, not its current
occupancy; adding it to `DELAY` double-counts hardware latency, makes the
client clock late, and can prevent a bounded drain from ever reaching zero.
Nor is `DELAY` taken as more than the frames accepted since the ring was last
emptied: a card may still add its FIFO after `PREPARE`, and a stopped, empty
ring holds nothing, whatever it reports.
The read-back ring is admitted only through one second at its exact negotiated
rate. Device shutdown gives that ring one absolute monotonic 1.28-second
deadline, sampling no faster than every 20 ms even when the PCM remains
level-writable, before reporting timeout and dropping it. Every admitted ring
therefore fits inside the drain deadline with explicit scheduler margin.

**Every constant in the two paragraphs above is an x86-64 fact, not
merely a Linux 7.3.11 fact, and premise 7 makes that worth flagging
here rather than discovering on the first port.** `snd_pcm_uframes_t` and
`snd_pcm_sframes_t` are pointer-width, so the 608-byte `snd_pcm_hw_params`
layout, the `0xC2604111` request number that encodes it, the
pointer-bearing `WRITEI_FRAMES` argument and `DELAY`'s size are all
different on a 32-bit target — and `_IOC`'s own bit layout differs on
some architectures again. So the rule for these is the one td already
applies to syscall numbers: **generate and test the layout per
architecture, never share a constant across two**, with the length
derived from the type on the target being built rather than written
down. A second architecture that inherited these numbers would issue
well-formed ioctls with the wrong size field, which is the
out-of-bounds-write case the paragraph above exists to prevent. Inside
the struct, the used
intervals are indexed from `FIRST_INTERVAL` and `RATE`/`PERIOD_SIZE`/
`BUFFER_SIZE` are adjacent same-typed fields, so an off-by-one is a
well-formed constraint on the *wrong* parameter — name them by an enum
with exactly the arms the daemon uses (td-sh's `Disposition` shape) and
let one tested function own the offset arithmetic. Then read back: after
`HW_PARAMS`, re-read the chosen rate, format and channel count out of the
returned struct and refuse to serve a stream the device did not take,
because nothing observable distinguishes a mask the kernel narrowed from
one it honoured until the pitch is wrong.

**The card's mixer.** Volume is multiplication in the mixer, so the
card's own output stage has one job: to pass the mix at unity. A codec
does not boot that way. HD-audio brings its `Master Playback Switch` up
off and its master gain at the bottom and leaves turning them on to
userspace, and a laptop's mute LED (the ThinkPad's `platform::mute`,
under the kernel's `audio-mute` trigger) shows that switch, lit; with
nothing turning it on, every frame the daemon writes reaches a muted
amplifier. So the daemon opens the active output's card control node,
and for the microphone mute and a recording (below) each card with a
microphone, `/dev/snd/controlC<card>`, which td-seatd assigns to `audio` beside the
playback nodes (`applications/audio.md#the-daemon-and-its-account`), for
five requests and no others: `ELEM_LIST`, `ELEM_INFO`, `ELEM_READ`,
`ELEM_WRITE` and `TLV_READ`, value-pinned in `unsafe/td-audio.md`. Its
output elements are the mixer-interface elements named `<stage> Playback
Switch` or `<stage> Playback Volume` for a fixed list of output stages
(`Master`, `PCM`, `Speaker`, `Bass Speaker`, `Headphone`,
`Headphone+LO`, `Front`, `Surround`, `Center`, `LFE`, `Side`, `Line
Out`); the `Mic`, `Line` and `Beep` playback elements, which route an
input back into the output, are left alone. The capture gains are a
recording's and the capture switches the microphone mute's. The first time an
output plays, each output gain whose TLV dB scale it reads (`DB_SCALE`,
`DB_MINMAX`, `DB_MINMAX_MUTE`, or a `DB_RANGE` of them) is set to the
highest value at or below 0 dB; a gain with another scale or none is
left as it is. From then on the card's output switches follow the active
output's mute, so the mute key and the LED agree while that card plays;
a card the daemon has switched away from keeps the switches it last had,
its LED with them, until it plays again. A card that will not open, an
element that will not describe or a write that will not take never stops
the audio: the element is passed over, a failed open or write is tried
again once a rescan period has passed, which covers a control node
td-seatd is still handing over, and the failing is said on stderr once
until it follows. The writes are synchronous on the audio thread, on the
first pass and after a switch, and the microphone mute's on each of its
tellings below, when a runtime-suspended codec may take tens of
milliseconds to wake. Unity is a decision, not an accident: the human's
level is the daemon's (its default 100%), and the card adds no
attenuation of its own, so a first sound plays as loud as that level
says. The node is the whole card's mixer, not only these elements: a
compromised daemon could set any element on it, an input's loopback into
the output included. It can also open capture nodes. The
kernel's own headphone auto-mute, which turns the speaker pin off while
a headphone is plugged in, is left to the kernel.

**Ports.** What the auto-mute chose is the human's to see. The playing
output's card keeps its `Headphone Jack` (a read-only boolean on the
card interface) beside its output elements, and the daemon reads it with
`ELEM_READ` on the first pass and once a rescan period after, on the
audio thread; a read that fails keeps the ports last read. An output
whose card has the jack, other than a display link, whose HDMI PCM may
share an Intel card with the analog codec without playing on its jack,
has ports, shown to a controller or the compositor in its sink info:
`analog-output-speaker` ("Speakers", when the card has a `Speaker
Playback Switch`, availability unknown, as Pulse leaves a port with no
jack) and `analog-output-headphones` ("Headphones", available as the
jack says), and the active port the headphones when plugged or when
there are no speakers, the speakers otherwise. That is where the sound
goes while the codec's `Auto-Mute Mode` is on, the kernel's default; a
human who turns it off hears both, which the ports do not say. A
change is a sink CHANGE event; no write switches a port, since the
kernel already moves the sound, and `SET_SINK_PORT` stays a command the
daemon does not have. A player's sink has no ports, and an output that
is not playing has none read. A jack named otherwise (`Front Headphone
Jack`, say) is not read. `td-audio status` prints `port Headphones`,
and `td-mixer` names the port beside the output's description.

**The microphone mute.** A laptop's mic-mute key and LED (the
ThinkPad's `platform::micmute`, under `audio-micmute`) are the capture
side's twin: the LED shows the codec's `Capture Switch`, which boots
off. The daemon keeps a mute
flag in the mixer, unmuted at every start and not kept (the state file's
exact shape is a previous deployment's too, and a line it does not know
would cost it every level). Starting unmuted turns every capture switch
on where the kernel left it off, and a restart forgets a mute the human
set. A restart also ends any recording. The daemon writes the mute to
every capture switch, `Capture Switch` and `<input> Capture Switch` on
the mixer interface, of each card with a microphone ("Which microphone"
below), whether or not it plays, once per card: at start, on each
change, and when a microphone appears or goes, through the same control
requests, opening the card for
its capture switches alone, with no gain described. A card that will not
take it, a control node left root's say, is tried again after a rescan
period that doubles with each failure up to 64 seconds, or at once when
the mute asked for changes or a microphone appears, and is said once,
named, until every card follows.

The switches light the LED; they are not what silences. While muted the
daemon starts no recording, and a mute ends the one under way and closes
its device, unread and unanswered. So a card with no capture switch, as
the T14s's digital microphones are, is as silent as one with, and the LED,
which follows the codec's switch whichever card records, is true for both.
A controller or the compositor is shown the microphone as one source,
`td-audio-input` ("Microphone"), index 0, suspended, with no
ports. They set its mute with `SET_SOURCE_MUTE` and its independent
software gain with `SET_SOURCE_VOLUME` by index, name or `@DEFAULT_SOURCE@`.
The same selector and channel checks apply as for output levels. The
loudest channel sets the mono level. A change to either control is a
`SOURCE` CHANGE event, which a controller and the compositor hear from
any connection. A player is
shown no source and hears of none, as above. The compositor's mic-mute
key, `td-mixer`'s Microphone row and `td-audio mic` set mute, and `td-audio
watch` prints its changes.

**Desktop voice prompts.** Only the compositor's output role can
open one clip on the separate `/run/td-voice/record` socket. At daemon
start td-seatd creates the directory with owner audio, group tdc1000
and mode 0750, outside the playback mount. The daemon checks kernel
peer credentials on the 0666 socket. Each pass drains up to the native
accept limit when idle. A single worker holds the capture device.
Byte 3 starts a voice prompt, byte 4 starts a local memo and byte 1
requests the final tail.
Closing cancels. A mute interrupts capture even if cleared again in
the same pass. The worker discards an unfinished prompt at 62 seconds or a
memo at 302 seconds, allowing two seconds for the stop request.

**Which microphone.** A recording chooses its microphone when it starts
and keeps it to its end. `/proc/asound/pcm` gives each card one, its first
capture PCM, read at start and again with the outputs ("Hotplug" below).
The test loopback is none, nor is anything whose PCM or card id says HDMI:
it records a display link's sound. A card is a USB one if it has a `usbid`
beside its id, internal if it only records and is not on USB (a laptop's
digital microphones), and otherwise a codec. The order is:

1. a codec with something in a microphone jack, a card-interface boolean
   whose name ends in `Mic Jack` and does not start with `Internal`, read
   when the recording starts;
2. a USB microphone, whether or not its card also plays;
3. the internal microphones;
4. a codec with nothing in its jack, which is what a laptop whose codec
   holds its built-in microphone, or a desktop, has.

Within a step the card that plays comes first, then the lowest number.
The jack leads because a headset is plugged in to be used now, while a
webcam or a dock leaves its USB microphone there for good. The first that
opens records; one that does not is said on stderr and passed over, as is
the one chosen. Unplugging the one recording ends the recording.

The device is opened when a recording starts and closed when it ends, so
a microphone draws power, and holds off its controller's runtime suspend,
only while something records. A suspend stops the PCM, which ends the
recording as a lost device does; the next one opens it afresh.

Verify identity and take the first shape the device offers, by rate 48,
96, 44.1, 32 and then 16 kHz, within a rate S16_LE, S32_LE and then
S24_3LE, within a format stereo and then mono. AMD's digital microphones
offer only S32_LE stereo at 48 kHz. Configure it as playback is, with a ring
as long but in four periods, the one count they take, prepare
and start explicitly. Before that, on any card but a USB one, set each
capture gain, `Capture Volume` and `<input> Capture Volume`, whose dB
scale is read to the highest value at or below 0 dB. A codec boots it at
the bottom (-17.25 dB on the T14s's) and leaves it to userspace, exactly
as its output gain, and the input level's 150% could not make up for
it. A USB microphone starts at the level its maker chose, which is kept.
Boosts ahead of the converter are left alone.

Read nonblocking on the worker, whole frames at a time. The high 16 bits
of a sample's place are the clip's, so a wider sample loses only its low
end. Each 16 kHz mono sample is the average over the channels and over
the time it spans, an input frame counting for the part inside: at 48 kHz,
of three frames.
Each clip takes the input level when its worker starts. The default
on daemon start is 100% (unity). The worker applies the cube of the
level relative to unity to the average, saturating at signed 16-bit
limits. The maximum is 150% to boost quiet microphones. Zero produces
silence and leaves the mute switch and recording indicator alone.
Every 200 ms write byte 255 followed by the next 6400 bytes of mono
PCM. The final reply starts with the total byte count as a big-endian
u32 (first byte zero) and contains only the unsent tail, shorter than
one block. A clip contains at least 3200 bytes of little-endian PCM,
at most 1920000 for a prompt or 9664000 for a memo. The daemon retains
only the unsent tail across blocks. EOF without a complete reply means
failure. The compositor owns the indicator, destination and cancellation
(td-compositor/DESIGN.md, “Desktop questions” and “Sound Recorder”).

**Sound Recorder.** The launcher starts `td-mixer --recorder` as the
human. Record (R) requests one local memo. The compositor shows the
input meter and a rolling two-second waveform. Escape discards a
mic test. Enter hands the clip to the recorder for saving as a new
mono 16 kHz, 16-bit PCM WAVE file in `~/Recordings`. Create the
directory with mode 0700 and the numbered files with mode 0600.
Open the latest on startup, browse with Left and Right, and play
or stop with Space. Show the selected memo's duration to tenths
of a second, peak in dBFS or silence, and a waveform covering the
entire file. Both waveforms use the square root of peak magnitude
relative to full scale so faint input remains visible and different
takes stay comparable.

Playback repeats each sample in both channels across three 48 kHz
frames and drains through td-pulse. Test speakers (T) runs
`td-audio play 1000` independently of capture. Both use the current
output and volume.

**Device discovery reads `/proc/asound/pcm`, not `/proc/asound/cards`.**
The difference is exactly what discovery needs: `cards` lists *cards* —
one line per adapter, with no playback device or subdevice numbers —
while the PCM node this daemon must open is
`/dev/snd/pcmC<card>D<device>p`, whose `<device>` appears only in `pcm`.
A card with no playback PCM at all (an HDMI-capture-only adapter, a card
whose only stream is capture) is indistinguishable from a usable one in
`cards`, so a daemon that guessed `D0p` would open the wrong node or
fail on a real machine while passing every test on a single-device
fixture. Both remain ordinary file reads — no new syscall — and `pcm`'s
format is stable and line-oriented. The fallback if a line cannot be
parsed is to refuse with a diagnostic naming the device, never to guess
a number.

Implicit selection orders card then device but excludes the exact
`Loopback PCM` test oracle. The image kernel links `snd-aloop` before HDA and
the loopback can therefore claim card zero; choosing it by default would make
successful playback inaudible. Tests that need the capture oracle name its
card and device explicitly, while a loopback-only machine has no implicit
audible sink. Display links, the PCMs HD-audio names `HDMI <n>` for every
HDMI and DisplayPort output, order after every other playback PCM listed
when the daemon starts, both for the implicit choice and as fallbacks:
nothing says a monitor with speakers is on the far end of one, and on a
Ryzen laptop the graphics function's HDMI card probes before the analog
codec's, so card-then-device alone would choose an HDMI port with
nothing plugged in over the speakers. An output that appears later is
appended in arrival order and takes nothing over (below), whatever its
kind. A machine whose only outputs are display links plays on the
first, and the human's chosen output (below) leads whatever its kind.

**Every non-loopback playback PCM is an output.** Each is keyed by its
card's `/proc/asound/card<N>/id` and the device (`PCH:0`), cut to the
`[A-Za-z0-9_-]` the kernel allows in an id (a card whose id is missing
or unreadable is `card<N>`). Its sink name is that id lowercased with
`_` as `-` and the device appended (`pch-0`); a name an earlier output
already took, which that folding can make of ids the kernel keeps apart,
gains `.<card>`, which no derived name otherwise holds. Its description
is the PCM line's name. The key is what follows an adapter across the
renumbering of a restart or a replug. The list is read at start and
again while the daemon runs ("Hotplug" below). The implicit choice, or
the named `--card`/`--device`, is first and the rest follow by card and
device, display links last; a named loopback is an output, an
unnamed one is not. Only the active output is open. At start the daemon
opens the first that will (a named one must; another that will not is
reported and passed over), and every output plays in the one shape and
ring geometry the first was given, so the target each session negotiated
holds whichever plays. A switch opens the new PCM first and refuses,
with the old one still playing, a device that will not open (`ACCESS`
for a refused node, `NOTSUPPORTED` otherwise) or will not take that
shape and ring (`NOTSUPPORTED`). Only then is the old ring stopped, its
unplayed tail lost, and the mixer's output axis rebased onto the new
ring without touching any device, exactly as recovery rebases it after
`PREPARE`; the new device starts once primed. Streams, their queues and
every connection carry on; a stream whose queue ran out with the old
ring was cut off, not starved, so it is sent no `UNDERFLOW` and keeps
its prebuffer released. Losing the active output, whether a poll or an
ioctl (`ENODEV`) finds it gone, switches to the first other output that
opens, in preference order ("Hotplug" below); losing it with none left
ends the daemon. So does losing every output in turn without
one taking a frame, which would otherwise switch between them forever
with the supervisor never told. Every switch, asked for or forced, is
logged naming both outputs. After a switch from a playing device the new
one starts on a full ring or, once what the streams had left
has stopped growing for one 100 ms idle wake, on that: a client between
writes keeps it growing, and a finished tail starts that much late
rather than never. An underrun since, or the start, ends that allowance;
a second switch before the new device starts keeps it. A stream whose
queue ran out with the old ring and that never writes again stays
running, and owed no `UNDERFLOW`, until it is corked, drained or
deleted: dropping it would send a second `STARTED` when it did write.

**Hotplug.** The daemon reads `/proc/asound/pcm` again about once a
second, between passes and before any request is read, so no request
resolved in a pass sees the set change under it, and a
`SET_DEFAULT_SINK` reaches the router by sink index, not place;
meanwhile `td-seatd watch` has given a new card's playback node to audio
(`applications/audio.md#the-daemon-and-its-account`). Each output newly
listed, keyed and named as at start (a name another output holds gains
`.<card>`; one that still collides is not offered, nor any past 64), is
offered under the next sink index, never one used before in the daemon's
life, at the level and mute its key left with, and announced as a sink
new event; it follows the outputs already offered, so discovery order is
order of arrival. Each output no longer listed is dropped, its level and
mute remembered by key (the latest 64 keys), and announced as a sink
remove event. A card plugged back in under another number is a new
output under its old key; when the playing output is gone and its card
is back so in the same table, the new output takes its name and level. A
new output never takes over. An output is listed from the table, before
its node is necessarily audio's: a choice naming it in that window,
until `td-seatd watch`'s next tick, is refused as `ACCESS`, and the
human chooses again. The human's choices, each `SET_DEFAULT_SINK`
including one naming the output that plays, form a preference list of
keys, most recent first (the latest 64). A fallback tries those present
in that order, then the rest in discovery order. Going down the list,
the first chosen output present that is newly listed, or awaiting a
retry, is switched to as if asked, logging that a chosen output came
back, unless one chosen more recently plays; a chosen output listed but
neither, such as one whose device failed, is passed over. A return
refused as `ACCESS`, a node not yet handed to audio, is tried again at
each rescan while the output stays listed; any other refusal waits for
it to be plugged in again. The playing output no longer listed is lost:
the daemon switches to the next in preference order that opens,
announcing the switch, then drops it; none opening ends the daemon,
including when the only other is one whose node is not yet audio's, and
the supervisor's restart finds it then. Such a move does not count
toward the limit on fallbacks without a frame, and an output the table
drops resets that count, since the table, not a failing device, says the
output went; without that, a headset unplugged and replugged while
nothing plays would run the limit down. A table with no ordinary
playback PCM left lists none, so every output is gone, and a named
`--card`/`--device` no longer listed leads no longer. A table that
cannot be read or parsed, or a card whose id cannot be read, keeps the
outputs as they were, said once until it reads again. The preference
list and every level are kept across restarts (below).

**Kept across restarts.** What the human sets on the outputs, the
preference list and each output's level and mute by key, is kept in
`/var/lib/td-audio/state` (`--state` names another file). The file is
versioned (`td-audio-state 1`, a line per choice, most recent first,
then a line per level: a tab-separated key, protocol volume and 0 or 1),
since the current and the previous deployment share `/var`; it holds at
most 64 of each, the levels of outputs present first, and each key once.
At start the daemon reads it once: unless `--card`/`--device` names one,
the output chosen most recently of those present is opened first, the
rest following in discovery order, each output present takes its key's
level, and the others' levels wait for their return. A file that is not
exactly this version's shape (a later version, a key that is no
output's, a volume above unity, a key twice, more than the caps, more
than 16 KiB, not a plain file: it is opened without following a symlink
or waiting on a FIFO) is ignored, said once, and the defaults apply.
Only a choice, a level or a mute that changes counts as a change. About
two seconds after the last change, so a slider dragged is one write, or
ten seconds after the first change still unwritten, however often others
follow, the audio thread hands a whole snapshot to a helper thread
through a one-slot channel (offering the same snapshot again next pass
while the helper still writes), and the helper writes it to `state.new`,
syncs it, renames it over `state` and syncs the directory, so a crash
leaves the old file or the new one. td-svc stops the daemon with
`SIGTERM`, which ends it at once as a crash does, so a stop, a restart
or a power-off loses at most that window; only the daemon's own end,
every output gone, hands over what is unwritten and waits for the write.
A failed write is said once until one succeeds, a missing directory is
said at start, and the daemon plays on either way. `native-boot-system`
proves a level kept: its install boot's four volume-down keys leave the
virtio output at 80%, and its audit boot, four boots later on the same
volume, requires its own four keys to read 75% down to 60%.

The `native-boot-audio` integration step boots the stock desktop on KVM
with two td-vmm virtio playback devices. On ttyS0 the primary account
requires outputs 0 and 1 to be `soundcard-0` (active) and `soundcard-1-0`.
It starts `td-audio play 4000` and selects output 1 a second later. The
player must send and drain all 192,000 frames with one start and zero
underflows and overflows. Each device records a separate 48 kHz stereo
S16 WAV. The 440 Hz tone must occupy 300–1600 ms on the first output and
2300–3800 ms on the second, with a combined span of 3650–4000 ms. Those
bounds allow queued frames on the old device to be discarded at the
switch. Both WAV files must contain valid lengths at the final report.

The `native-boot-audio-hotplug` integration step starts the same desktop
with only the fixed card visible. Attaching the second card through the
PCIe slot must add output 1 without changing the active device. The primary
account selects it and sets its volume to 80%. Removing it must leave the
fixed card active and able to play all 72,000 frames of a 1500 ms tone.
On reinsertion the daemon must give the returning card a fresh index (2),
restore it as the user's choice at 80%, and play all 96,000 frames of a
2000 ms tone. Both players must drain with one start and zero overflows
and underflows. The fixed and returning captures must contain 1350–1500
and 1850–2000 ms respectively of the 440 Hz tone. The returning peak must
be within 3% of the fixed peak times the cubic volume gain (0.512).

**OSS emulation is refused, and the reason matters.** It survives in
`linux-7.3.11` (`CONFIG_SND_PCM_OSS`, `sound/core/oss/pcm_oss.c`,
including `SNDCTL_DSP_GETODELAY`) and would be genuinely smaller — plain
`write(2)` plus six int-argument ioctls. But it buys that size by
enabling a deprecated in-kernel emulation layer, including
`SND_PCM_OSS_PLUGINS`, as attack surface; by taking the one path here
with a real deprecation horizon across td's kernel bumps; and by getting
worse timing and format control in exchange. **Choosing a deprecated
compatibility shim to make an unsafe roster smaller is precisely the bad
trade the maintainer's premise forbids.** Nine pinned requests in a
pattern td has built four times is not a cost worth that.

## The daemon and its account

`td-audio` is a dependency-free crate and **the `unsafe/td-audio.md` surface**:
`ioctl(2)` with the pinned PCM roster, `poll(2)`, and `getsockopt(2)`
restricted to `SOL_SOCKET`/`SO_PEERCRED` with a pinned 12-byte
`[i32; 3]`. The multicall provides the server, deterministic ALSA
and WAV tone paths, WAV verification, device enumeration and a live-socket
probe, plus the control personalities `status`, `outputs`, `output`,
`volume`, `mute`, `mic`, `apps`, `app`, `watch` and `play`. Those are ordinary
Pulse clients of the daemon's own socket, so policy tooling costs no
second protocol, and they are controllers only when run as a controller
uid. They print one `key value` fact per line, with daemon text stripped
of what a terminal acts on, and exit 0 on success, 1 when the daemon
refuses or cannot be reached, and 2 on a usage error. Levels are whole
percents of `PA_VOLUME_NORM`, clamped to 0–100, and a `+5%` or `-5%`
step starts from the level just read. `app NAME` addresses the
application its streams name, or `client-N` for a client that named
itself nothing or a name of that form; on a player's streams that is the
human's level for it, so it needs one of them to be playing, and a
stream that ended meanwhile is passed over. `output NAME` switches the
output that plays (`applications/audio.md#reaching-the-hardware`) by
sink name, or by number for a name that starts with `-`, and prints the
one the daemon then names its default; a refused switch leaves the old
one playing. `play MILLISECONDS` is the one that needs no controller,
only an account that may play, which the compositor's may not: it plays
the fixture tone as an application's stream at unity, sending whole
frames and only what the daemon asks for, drains it, and prints its
sink-input index, the frames it sent and how often it started,
underflowed and overflowed; a stream the daemon kills ends it with exit 1.
It is how a test hears the whole path, switches included, from a
client's side. Each command but `watch`'s wait for events has one
five-second deadline, which a daemon that drips bytes cannot stretch;
`play`'s adds twice the tone's length. The protocol codec they share
with the daemon, the pstream framing, the tagstruct reader and writer
and the captured command table, lives in the safe `no_std`
`td-pulse-protocol` crate. The daemon and compositor recipes build its
rlib before the `td-pulse` socket adapter, which re-exports the protocol.
The syscall surface stays in td-audio. The protocol also holds the blocking control
client the personalities, the compositor and the mixer panel are built
on, and the one playback stream a connection of it may play. The
[video player](../td-video/DESIGN.md) uses its playback timing reply
and outstanding byte grants to follow the audible stream position
and refill the queue. It triggers the last buffer before draining
so a short clip can start below the prebuffer threshold. The protocol’s `apps`
module is what a controller shows and groups of a stream listing, the
same for the CLI and the panel: `shown`, the characters a name may show
to a controller, which the daemon also filters its replies with; the
application a stream belongs to, its `application.name` as a token or
`client-N`; and an application's level, its loudest stream's, muted only
when every stream is. The client owns no socket: the caller hands it a
transport, and the one each controller hands it is td-pulse's `socket`
module, a connected Unix stream with a deadline over whole requests.
That module is the crate's only file that names an OS facility, and only
the stream, its path, its io traits and errors and a monotonic clock;
the rest stays bytes in and bytes out. Only td's own controls send the
source volume request. Its fixture uses the captured sink volume payload
and the source command number from libpulse 17.0's
[`native-common.h`](https://github.com/pulseaudio/pulseaudio/blob/v17.0/src/pulsecore/native-common.h).
[`pa_context_set_source_volume_by_index`](https://github.com/pulseaudio/pulseaudio/blob/v17.0/src/pulse/introspect.c#L1430-L1451)
writes the same index, null name and channel volumes. A socket test
checks this request and the resulting source listing across connections.
Playback requests are pinned
to packets captured from libpulse for the same question, a stream's
create, drain and delete to paplay's, 16.1's where libpulse 17.0 sends
the same bytes and 17.0's own otherwise; the handshake differs from the
captured one only in asking for no shared memory and sending a zero
cookie. It parses a reply at version 35 only and refuses, without
panicking, an older server, a frame over the control bound, audio data
once it outgrows any control frame, an event before it subscribed, a
stream's grant before it plays one or for a channel it does not play, an
answer to a tag not in flight, a wait that consumes two control frames'
worth of bytes without its answer, and any entry that breaks its schema.
After any failure but a refusal the connection is broken, since its
framing or tags are no longer known.

The sound panel keeps its snapshots, row identities, key actions,
volume gestures and
pending action queue in `td-mixer-model`, a `no_std` library over the
same protocol client. The
worker supplies the socket and deadlines. The panel, `td-mixer`, runs with
no rights the CLI lacks: a td-ui window listing the playing output's
level first, then microphone gain and mute when the daemon shows them
(`applications/audio.md#reaching-the-hardware`), then every output, the
playing one marked, then each application's level, named and grouped by
`apps` as the CLI lists them. It is keyboard first: Up/Down or Tab move,
Left/Right step the focused level on the 5% grid the volume keys use,
unmuting playback after the level change. Return chooses an output.
On the microphone row, `m` and Return toggle mute. Stepping or dragging
the gain over 0–150% always preserves mute. A held key repeats only a step.
A press focuses a row or chooses an output, and
on the slider drags the level of the row it began on, the drag ending if
that row goes. The window never waits on the daemon. A control thread
applies the panel's actions in order over one kept connection, a batch
and the read after it under one two-second deadline, and once on a fresh
connection when a kept one a restarted daemon broke fails; each refused
action is said by name. A watch thread subscribes, lifting the deadline
only once the daemon has answered, asks for a read on subscribing and on
each event, and reconnects with the compositor's one-to-thirty-second
backoff; while the daemon was last unavailable, the control thread also
reads again every two seconds unasked, and a refused read, an account
that is no controller, is said as the reason. An action shows at once;
each snapshot, which carries changes made elsewhere too, replaces what
the panel shows, with the actions it has not yet answered shown over it,
so an older answer never undoes a newer action. Of the actions waiting,
a newer level, mute or choice of output replaces the older one for the
same thing in its place. A paired unmute that would precede its level
moves to the end of the queue. A drag or a held key sends where it ended
and a muted step queues the new level before its unmute. While a choice of
output is unanswered, the playing output's level and mute do not move:
the level shown is still the output's being left. Its scripted tests pin
the reads and their bounds, the order of a batch, every refusal said
with the read after it, the one reconnect, the retry while unavailable,
and a level changed elsewhere reaching the panel; its headless render
tests pin the rows, the keys, the pointer, the focus and scroll across
snapshots, and the actions in flight.

**It runs as a dedicated `audio` uid, not as uid 1000 — CONFIRMED by the
maintainer.** This is the one place the maintainer's "if it
requires a nobody user, so be it" instinct pays, and it is a deliberate
departure from the ecosystem default. The
daemon parses an adversarial binary protocol from jailed clients all day
— the highest-exposure parser in the session after the compositor — and
unlike `td-busd` it needs nothing a separate uid withholds: its socket
lives at `/run/td-audio/native` (created and assigned by `td-seatd`
beside its existing `/run/user/1000` duty) rather than inside the 0700
runtime directory, and v1 needs no `/proc` lineage. Keeping `/dev/snd`
owned by `audio` rather than by the seat user also *enforces* mediation:
no uid-1000 process, jailed or not, can open the PCM behind the daemon's
back, which is what makes the daemon's policy the actual policy. A
compromise yields audio — playback disruption and microphone access while the daemon
runs — and not the user's files, sockets or session.

**Three consequences of that separate uid are the cost side of the
decision, not arguments against it.**

*The dedicated account, devices and service.*
`system-x86-64.rs` declares locked `audio` uid/gid 994 beside the
existing system identities, and the seat unit passes that exact identity
to `td-seatd`. The assigner creates `/run/td-audio` as mode 0755 owned by
`audio`, reads the result back, and keeps the uid/gid distinct from the
graphical account. The account has a non-login `/bin/false` shell.
Its home is the same volatile `/run/td-audio` directory; image
generation does not create, chown, or probe a persistent `/var`-backed
audio home. The one thing it keeps is what the human sets on the outputs
(`applications/audio.md#reaching-the-hardware`, "Kept across restarts"):
before each start `td-seatd exec-audio`, still root, makes
`/var/lib/td-audio` mode 0700 for the account, or puts its owner and
mode back, beneath root's 0755 `/var/lib`, refusing a name that is not a
directory, a symlink included; on any failure it says so and starts the
daemon, which then plays and keeps nothing. That makes
`/var/lib/td-audio` the audio account's one persistent, writable place:
a compromised daemon could fill `/var` through it or keep data there
across reboots; its own file is bounded at 16 KiB when read, but nothing
quotas the directory. It recognizes only
`/dev/snd/pcmC<card>D<device>p` and `pcmC<card>D<device>c` for PCM,
caps each direction at 64 entries, and assigns both directions mode
0600 to `audio` on boot, restart and hotplug. It likewise assigns each
card's control node `/dev/snd/controlC<card>`, capped at ALSA's 32
cards, for the card's mixer
(`applications/audio.md#reaching-the-hardware`). Timer,
sequencer and unknown nodes retain their existing ownership. The locked
account remains refused by `td-login exec-as`. A separate exact
`exec-service-as` path admits only the service-only passwd marker and is
the daemon unit's credential transition, rather than `su`, a
passwordless account, or a general `User=` directive in td-svc. The unit
requires seat setup. On every start, `td-seatd exec-audio` repeats the
bounded playback scan and assignment before literally executing the
service credential transition and `td-audio serve`; this covers sound
nodes that enumerate after the seat oneshot without giving the daemon
root. A playback node that appears while the daemon runs, such as a USB
DAC plugged in later, is given the same assignment within about one 250
ms poll by the `[seat-watch]` root daemon (`td-compositor/DESIGN.md`,
"Playback nodes"), and the daemon's next rescan, about a second later,
offers it (`applications/audio.md#reaching-the-hardware`, "Hotplug").
Its readiness probe connects to that running instance's socket under the
same service identity. With no non-loopback playback PCM, device
selection fails and the service remains in supervised restart rather
than exposing a silent fake sink; because Firefox's audio grant is
mandatory, its launch then fails closed until usable hardware appears.
Supporting a physical machine still requires the explicit device and
firmware matrix below.

*The socket's permissions have to be stated, because the obvious two
choices are each wrong.* If `/run/td-audio` is private to `audio` (0700),
then uid-1000 `td-jail` cannot even `stat` the socket it is supposed to
bind-mount into the sandbox, so the launch fails before the app runs. If
it is world-traversable, every local process reaches the daemon, which
for a single-user machine is *nearly* fine and is exactly the kind of
"nearly" this document refuses elsewhere. The specification: the
**directory is traversable (0755, owned by `audio`) and the socket is
0666**, with authorization done by the daemon on `SO_PEERCRED` — accept
the human UID and the audio UID as controllers, the immutable assigned
Firefox UID as a player and the compositor's UID, which the unit names,
in the output role, refuse everything else — rather than by mode
bits. That puts the decision in code that can say why it refused, which
is the same reason `td-busd` authenticates rather than relying on a 0700
directory. And `td-seatd` **creates the directory only**; it cannot
create a listening socket and exit, because a listening socket dies with
the process that holds it unless it is passed on, and nothing here passes
descriptors between units. The daemon binds its own socket.

*A dedicated uid cannot ask the portal for microphone consent.* The
portal authenticates its caller (`applications/bus.md`), and the caller
would be `td-audio` — not the app whose capture request prompted it — so
the prompt would say "td-audio wants your microphone", which is both
useless to the user and unauthenticatable by the broker, since the audio
uid has no access to the uid-1000 bus in the first place. Capture
therefore needs an **authenticated relay**: the Pulse peer's identity is
established at connect time from `SO_PEERCRED` and the jail registry
(the same lineage answer `applications/bus.md` gives), `td-audio`
records it against the stream, and the consent request is carried to the
portal *on behalf of that app id* through a channel the portal trusts.
Designing that channel is the real content of the microphone work, and
it is why `applications/audio.md#the-daemon-and-its-account` stubs
capture rather than deferring it as a small remainder — the stub is
honest and the missing piece is an identity path, not an ALSA one.

(The competing view is that a session service should be uid 1000 like
`dbus-broker` and PipeWire are. That argument is sound for `td-busd`,
where the runtime directory and `AUTH EXTERNAL` both require it; it does
not transfer here, because nothing about `td-audio` needs the user's
identity.)

Mixing: a single-stream v1 is defensible but a daily driver wants
"browser plus notification", so mix from the start — per-stream queue and
clock, conversion to one internal rate and format, saturating summation,
fair wakeup and backpressure, per-stream volume, and inclusion in the
latency and drain accounting. Fix the device at 48 kHz stereo `S16_LE`
and mix internally at `f32`. The pinned Firefox Web Audio path requests
48 kHz stereo `FLOAT32_LE` even after reading that sink description, so
the protocol boundary accepts exactly same-rate/stereo `S16_LE`
and `FLOAT32_LE`, converts the latter sample-by-sample with saturation in
one reusable wire-frame-bounded scratch per connection, accounts grants
and indexes in the client's negotiated frame size, and refuses partial
frames or any other rate/channel/format. Output volume
and device selection are session policy, not portal permissions; the
portal becomes relevant only for capture.

The shared mixer admits at most 128 streams and reserves no more than 64 MiB
across all queue limits. One connection has a separate 32-stream and 16 MiB
reservation ceiling, so idle maximum-length streams cannot take every peer's
queue budget without writing a byte.
The event loop admits at most 32 complete protocol frames from one client and
256 across all clients per pass, rotating the first client between passes.
The 32-client table admits at most four connections from one kernel peer pid.
When globally full, one listener pass may evict the oldest context with no
stream, subscription, incomplete or ready input, pending global work, or
pending output; further connections in that pass are refused. This admits a
newcomer behind idle contexts without letting one listener wake churn the
table or discard a live control observer. An incomplete frame has its own
five-second monotonic deadline. Complete excess frames remain bounded in the
decoder and force an immediate next pass.

Each session refuses output before its framed buffer would exceed 1 MiB;
global sink-input replies and subscription fan-out use that same door. The
daemon retains at most 16 attacker-triggered diagnostics and writes them only
after the device loop stops. Per-connection channels, process-global
sink-input ids, mixer stream ids, and client ids stop before reserved wire
values rather than wrapping onto stale identities. Timing and pending
`UNDERFLOW` delivery share at most 1024 records per stream, so a stream that
resumes across a peer's output gap does not claim its earlier device-buffered
run has played or grow a second queue behind a stalled client.
Admission gives each peer a role from its kernel uid. The daemon's own
uid and the seat user are controllers, one ordinary same-user Pulse
authorization domain: a controller may enumerate any connection's sink
input and apply the supported volume or mute controls. An application
account, today only the browser's ledger uid, is a player, and a browser
account that ever named a controller uid is still a player. The
compositor's account, for the volume keys and the bar, is admitted only
because the unit's `td-audio serve` argv names it with `--output-uid`,
in the narrower output role: it sees and sets the output's real level
and mute and hears the output's events, while every other connection's
streams are to it as to a player, and the lists and stream creation are
commands it does not have, so it plays nothing under a name of its own. Another
connection's sink input is absent to a player: inspecting it, setting its
volume or muting it answers `NOENTITY`, as for an index nobody holds, and
no server-wide subscription event reaches a player, a disconnect's removal
included; its own streams' events arrive through its own session. The
daemon never exposes another stream's samples and Pulse exposes no capture
source. A player can still tell that other connections and audio exist,
among other ways from the shared sink's running state and its own stream's
device latency, from gaps in the process-global sink-input and client
numbering, and from the daemon-wide stream, queue-reservation and client
limits it meets; none of these names a stream, its client or its content.
Roles do not reserve capacity: players can fill the client table and the
stream and queue budgets against a later controller, or against the
compositor, whose volume keys then show no audio. td-agent's unconfined
workspace runs as the human (WORKLOADS.md) and is therefore a
controller. A controller lists every connection's streams and every
connection, with `GET_SINK_INPUT_INFO_LIST`, `GET_CLIENT_INFO_LIST` and
`GET_CLIENT_INFO`, captured from the pinned runtime's libpulse 17.0 and
parsed back by its own `pactl`. A player's are the commands this server
does not have. A player's application is named from its uid's policy
row, not from the `application.name` it sends. Text a controller is
shown is stripped of control characters, bidirectional overrides and
isolates, zero-width characters and line separators, and cut to 96 bytes
on a character boundary, so a full table of 128 streams at the
protocol's longest names lists in one control frame, the most td-pulse's
decoder accepts; an assembled reply that would not fit one answers
`TOOLARGE`. A controller's volume or mute on a controller's stream lands
in that stream. On a player's stream it sets the human's level for the
player's application instead: a gain and mute the daemon keeps,
multiplied after the application's own volume, applied to every stream
of the application as it is created and across reconnects, so nothing
the application does undoes it. A controller sees that level for the
application's streams, not the application's own volume or mute, which
stays the application's to report, and every controller hears a change
to it. The player sees its own volume and hears nothing, because nothing
changed in its view. The level is reached through one of the
application's streams, so a controller cannot set or read it while the
application plays nothing. It lives only as long as the daemon: a
restart, a lost device's included, starts every application at unity
again, until persistence lands. A controller also sets the output's
level and mute with `SET_SINK_VOLUME` and `SET_SINK_MUTE`, captured in
both selector forms from the pinned runtime's libpulse 17.0, sees them
in sink info, and every controller and the compositor, the writer
included, hears one sink change event for a write that changed something
and none for one that did not, even when the writer is dropped in the
same pass. A setter naming the sink both ways or neither, or carrying a
level vector that is empty, wider than stereo or holds an invalid
volume, is `INVALID` and changes nothing. The level multiplies the
summed mix before saturation, so a stream's effective gain is its own
times the output's; mute is a flag beside the level, and a change
reaches the device from the next mixed period. A player's sink write is
refused with `NOTIMPLEMENTED` before its arguments are read, its sink
info always reports unity and unmuted, and no sink event reaches it, so
its view of the output is the one the captured fixtures describe. A
protocol volume is an amplitude by the cube of its fraction of unity,
libpulse's own `pa_sw_volume_to_linear` and the inverse of what
Firefox's backend applies before sending, and playback never amplifies above
unity. A sink named by its decimal index, in plain digits with no sign
or space, resolves as the index: `pactl` sends `pactl get-sink-volume 0`
as the name `"0"`. A controller or the compositor is shown every output
(`applications/audio.md#reaching-the-hardware`) as its own sink, indexed
from zero in that order at start and each output added later under the
next index (`applications/audio.md#reaching-the-hardware`, "Hotplug"):
the active one in the mixer's state, the others `SUSPENDED`, each with
its own level and mute, and the active one as the server's default sink;
`@DEFAULT_SINK@` and `td-audio` name the active one. A controller is
told every stream plays on the active output, in stream info and in the
reply to its own create; its create may name that output, and naming
another is `NOTSUPPORTED`, since this server places every stream on the
one that plays. Each output keeps its level across switches, and the mix
plays at the active one's. A player is shown one sink, index 0 named
`td-audio` at unity, whichever output plays, and hears nothing of a
switch. A controller switches with `SET_DEFAULT_SINK`, captured from the
pinned `pactl` naming the output by name and by number; a NULL name is
`INVALID` (upstream reads it as "the automatic default"; td has no
automatic choice to return to after a switch, so it refuses rather than
guess), one no output has is `NOENTITY`, and the active one, or one
another controller switched to in the same pass, is answered without
reopening it, recorded as the human's choice all the same. The router
finds the output by sink index, and one no longer there would be
`NOENTITY`; as rescans run before requests are read, that is a guard.
The compositor and a player are answered `NOTIMPLEMENTED`. A switch,
asked for or forced by a loss, is a server change event, a sink change
event for each of the two outputs and a sink-input change event for
every stream, to whoever hears them. The compositor hears only the sink
events, and reads the default sink again on each. Commands pipelined
after a switch are answered after it, so a server info asked behind it
names the new default. A final readable AF_UNIX queue is consumed before
a simultaneous hangup; losing the last output queues
`PLAYBACK_STREAM_KILLED` for one nonblocking attempt and then closes, so
a backpressured client may observe EOF instead of that best-effort
event.

**No microphone for Pulse players**: empty source list, `CREATE_RECORD_STREAM`
refused with a real Pulse error, `/dev/snd` never bound into a jail, and
the limitation reported explicitly when Firefox asks. This is a
deliberate divergence from upstream, where granting the Pulse socket
implicitly grants capture. When application capture lands, `td-audio` mediates it
itself: map `SO_PEERCRED` to the registered jail lineage and app id, ask
`td-portal` for consent, delay the Pulse reply until consent or timeout,
record a session or persistent decision, show a compositor-owned
recording indicator, and support revocation by corking the stream.

The td-vmm tests use virtio-snd playback cards and the kernel's
`CONFIG_SND_VIRTIO` driver. Hardware validation separately needs
desktop and laptop HDA codecs, USB audio and, on newer laptops,
SOF/SoundWire with firmware. The guest tests exercise the virtual
transport and cannot establish hardware support.

Testing, headlessly, at four levels: golden tagstruct and pstream
vectors plus a malformed-packet corpus; an in-memory `AudioSink`
replacing ALSA, asserting exact decoded PCM, drain timing, underflow and
mixing; `CONFIG_SND_ALOOP` in the guest, playing to the loopback
playback side and reading the capture side, which exercises the real
ALSA UAPI without speakers (the daemon requires an explicit card/device
selection for this exact test PCM rather than making it the ordinary default);
and td-vmm's `--sound PATH` capture. The guest plays a deterministic
tone through virtio-snd. The host checks the WAV for rate, duration, non-silence, bounded internal quiet,
the median overlapping-window zero-crossing frequency, and high fixed-window
correlation with a sine in the narrow expected physical-output band. The
fourth level is the Firefox Web Audio proof, judged at the 80% output
the compositor's volume keys leave, within 8% of the unity tone scaled
by 0.8³; the loopback level remains lower-level ALSA coverage.
`CONFIG_SND_DUMMY` proves only that writes
were accepted and is an error-path tool, not the oracle.

---
