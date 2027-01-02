# td-dmabuf-probe

The guest client of the dmabuf boot check, `native-boot-dmabuf`
(`applications/hardware-rendering.md`, "Testing"; `INTEGRATION.md`). It
proves `zwp_linux_dmabuf_v1` end to end against the real compositor, its
copy helper and a real exporter, which no host test can: no host
descriptor is a dma-buf. Its `unsafe` is recorded in
`unsafe/td-dmabuf-probe.md`.

## Where it runs

The recipe builds a static binary from this crate's source. Only the
check's disposable volume carries it, at `/var/lib/td-test/td-dmabuf-probe`,
which the system's initramfs gives to root, mode 0555; no image ships it.
The `dmabuf-evidence` unit runs it as root only when the kernel command
line carries both `td.autotest=1` and `td.vgem-dmabuf=1`, the words that
make the compositor name vgem's render node (`td-compositor/DESIGN.md`,
"A dmabuf is imported"). The unit tells it the human's uid and gid and the
compositor's Wayland and control sockets. The direct boot uses two vCPUs.

## Identity

The unit declares `cgroup=session`. Before opening the card the probe
moves itself into `td-user-1000/session`. The CPU load and the build
inherit that leaf, so they compete against `system` at the root.

vgem's card and render nodes stay `root:root` 0600: td-seatd never
selects or grants them. The probe finds them in `/sys/class/drm` by name
(the one card and the one render minor whose device, or that device's
driver, is named `vgem`), never by number, and checks both are character
devices, root's, 0600. It opens the card node as root, then drops to the
human's uid and gid with no supplementary group, real, effective and
saved alike, before it starts a thread or connects. The compositor's
sockets admit the human alone, and that admission is unchanged: the
probe speaks to it as the human, holding one descriptor root opened.
After the drop it checks that opening either vgem node is refused.

What keeps root the one opener is that the card descriptor never leaves
the probe: it is opened close-on-exec, as std opens every file, and so
are the PRIME exports and the memfd. The probe runs `td-ctl` and
`td-util` as the human and they inherit none of these descriptors.
The kernel makes a process that drops from root non-dumpable, so the
human cannot reach the probe's descriptors through `/proc` or ptrace.
Only dmabufs go to the compositor, never the card.

Dumb buffers need the card node: DRM refuses `MODE_CREATE_DUMB` on a
render node. The render node is only named, by the compositor; the probe
reads its `dev_t` with `stat`.

## What it proves

Each proof is one line on standard output, written at once with a newline
before it and after it (`say.rs`): other programs write to the same console,
and a mark behind a line one of them has not ended would not be found. Its
first word is a marker the check requires in this order:
`TD-DMABUF-NODES`, `-DEVICE`, `-IMPORT`, `-COMPOSITED`, `-FENCE`,
`-RELEASE`, `-HOSTILE-MEMFD`, `-HOSTILE-STRIDE`, `-HOSTILE-FOREIGN`,
`-HOSTILE-OVERSIZED`, `-HOSTILE-BOUNDS`, `-HOSTILE-FORMAT`,
`-HOSTILE-IMMED`, `-HOSTILE-BUDGET`, `-HOSTILE-UNSIGNALLED`,
`-HOSTILE-REWRITE`, `-HOSTILE-FLOOD`, `-WITNESS`, `-LOAD`, then
`TD-DMABUF-OK`. Any failure prints `TD-DMABUF-FAIL` and why instead.
`TD-DMABUF-END` is always last. The check stops the guest on it.

Buffers are 64 by 64 XRGB8888 vgem dumb buffers, exported through PRIME
and filled with one colour each through a mapping of the exporter's
whole size. What the compositor shows is read from its `dmabuf` control
report (`td-ctl dmabuf`, asked as the human), which only this test boot
answers: per window, the client's held commits and run of expired
fences, whether the window's surface shows a dmabuf, and the landed
copy's middle pixel. The probe reads state; it never looks at the screen.

- The default feedback's `main_device` is vgem's render node.
- `create` answers `created` with a server id, and the buffer's colour
  reaches the window through the copy helper.
- A commit whose buffer carries an unsignalled vgem write fence is held
  (one held commit, the previous colour still shown, no frame callback),
  and applies once the fence signals.
- The leases: the buffer it replaced is released, the shown one is not.
- Refused with `failed`, the client living on and still showing its
  buffer, with a control-socket answer after: a memfd, a stride narrower
  than a row, a pipe, `/dev/null`, and a width one past the compositor's
  largest surface side.
- Ended with its protocol error, each on its own connection: a buffer
  smaller than its declared rows (`out_of_bounds`), NV12 and an invalid
  modifier (`invalid_format`), and a memfd and the too-wide plane through
  `create_immed` (`invalid_wl_buffer`).
- The GPU buffer budget, on one connection: sixteen 32 MiB vgem buffers,
  never written so they cost the guest nothing, each committed to a
  role-less surface, of which the compositor holds some and gives the rest
  straight back; then a 256 MiB one on the window, which comes back and
  leaves the window with no picture. The client lives, a small buffer it
  commits next is shown, and a client that starts while the hoard stands
  has its buffer shown.
- A fence that never signals: each of two commits expires between 2.5 and
  7 s after it (the bound is 3 s), the window keeps its colour, the run
  counts, the buffer is given back; the third ends the client, no sooner
  than 2.5 s after its commit.
- Rendering again after commit: a role-less surface's committed buffer
  gains an unsignalled write fence, then a new subsurface shows it, which
  asks a copy no commit fenced. The helper's sync waits, the 1 s copy
  bound kills it, and the client ends after three, no sooner than 2.5 s.
- Flooding: forty commits behind one held fence never hold more than two,
  none of their frame callbacks is answered while held, and all forty are
  answered once it signals. Then the object bound: a connection holds six
  objects once bound, 16,377 params objects and a round trip's callback make
  16,384, which is admitted, and one more params object leaves the next
  round trip's callback the 16,385th, which ends the client.
- A well-behaved client, started before the first hostile client,
  commits frame after frame through every hostile variant; its longest
  wait for a frame callback and the control socket's slowest answer
  stay within 2 s. Trusted drawing itself is not observed: the
  compositor's responsiveness is inferred from that client's frames and
  the control socket's answers.
- After those timing checks the probe verifies its session membership,
  weight 100 on `td-user-1000` and 1000 on both `system` and
  `system/wayland`. With a runnable loop per guest CPU, it builds a
  small initramfs from the guest's `/bin/td-init` with
  `td-util gen_init_cpio`. After reading the header it alternates the first
  window's two buffers four times. Each frame needs its callback and
  the changed pixel, then another 128 KiB of archive, more than a pipe
  holds. The build must finish with whole blocks and a successful exit.
  `TD-DMABUF-LOAD` records progress without a latency threshold.

The check also requires the compositor's own log lines: naming vgem's
render node (the same `226:N` the probe read); saying that the hoarding
client's surface has no GPU buffer memory, with what that client and all
clients hold, at most half the budget and the budget; and ending the fence
and copy clients. The three come in that order, with three distinct client
IDs. The two services' output can reach the console in either order. Each
line must fall after the preceding case's probe line and before the
following case's line, on either side of its own case's line.

## Code

`wire.rs` is the Wayland wire format, `conn.rs` one connection (pings
answered, configures acknowledged and releases counted while it waits),
`report.rs` the control report's grammar, `say.rs` the marks, `sysfs.rs`
vgem's discovery and `sys.rs` the unsafe surface. `load.rs` joins and
checks the session, starts the CPU workers and reads the build output
between frames. Requests and events live in fixed buffers.

## Testing

Host tests cover the wire codec, the report's grammar and refusals,
vgem's discovery over a fixture sysfs, the confinement contract,
interleaving frames with build output, truncated archives and stopping
the workers after a failed frame. The boot check exercises the cgroups,
vgem, the compositor and the image's packer together.
