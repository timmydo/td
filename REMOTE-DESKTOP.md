# Native remote desktop

The viewer attaches to the primary account's running graphical session.
A terminal open before the connection is the same terminal during it.
Connecting, using the desktop and disconnecting must preserve an existing
physical lock. An unlocked monitor stays visible for shared use. A physical
lock or unlock during the connection changes only local presentation and
local input admission. The viewer uses application focus while physical
input stays with the local console. Attaching wakes a sleeping local
display, which stays on while the viewer is attached: the session's
frames are paced by the local glass (td-compositor/DESIGN.md, "Display
sleep").

## Connection and authority

Run `td-desktop [user@]host` on a td or foreign Wayland desktop. The
viewer uses td-ui and is an ordinary binary in the host's `./install-apps`
set. Its td-remote SSH child starts a fixed helper on the td machine. SSH
owns host identity verification, account selection and key authentication.
An existing primary-account login key suffices. An SSH restriction that
prevents executing the helper also prevents attaching through that key.

The helper connects to a compositor-owned Unix socket in the installed
session. The compositor checks the kernel peer credentials for the primary
human. Confined workload UIDs and the administrator UID receive no desktop
connection. A local process running with the human's full credentials has
the same ordinary desktop authority as their SSH helper. The socket belongs
to one compositor generation. A viewer needs a new connection after a
restart. The compositor admits one viewer at a time. The live installer has
no remote desktop endpoint. Only an installed boot can publish it.

The remote protocol carries ordinary desktop operations only. Privileged
remote actions continue through the fixed commands of the separately
keyed td-admin SSH account. The viewer cannot enter secure attention,
acknowledge consent, enter a hardware PIN, unlock the console, or supply a
presentation receipt. The existing headless automation channel keeps its
test-only input and capture restrictions.

## Display and input

Render the current workspace from ordinary client surfaces into separate
viewer storage. Physical scanout continues through the lock and trusted
presentation path. A locked monitor retains its lock screen through
viewer attach, input, clipboard changes and disconnect. A physical unlock
continues to require the machine's local authentication. A local secure
attention interaction owns its screen, keyboard and pointer throughout.

Give the remote input source its own held keys, modifiers, pointer buttons
and focus lifetime. Physical input on a locked console can operate only
the lock interface. Remote key and pointer events may reach ordinary
applications on the visible workspace. They must never be dispatched as
physical device reports. Trusted prompts and the trusted notebook's
credential window require exclusion from both remote pixels and input.
Resolve protected surfaces by trusted compositor or launch authority.
Root gives the notebook the protected Wayland socket. The server withholds
the remote seat while a client on that socket can own a surface.

Click the top-left menu button in the remote desktop or press F8 with the
viewer focused to open the application launcher, including on an empty workspace.
Type to filter, then press Enter or click a row to launch a terminal,
text editor, photo viewer or disk usage window. These use the same fixed
launch requests as the physical launcher. With the launcher open, 1–9 select
a workspace and Left or Right focuses a neighboring window. Escape closes
the launcher. The launcher appears only in the viewer. The workspace and
application focus are shared with an unlocked console.

With the viewer focused, F7 opens a compact td-agent prompt on a
supporting host. Enter sends the prompt to the remote desktop model.
The model can list windows, read text that native apps expose and
request an image of the visible workspace or one window. Tab pauses
the prompt to work in other apps. F7 resumes and Ctrl+C copies the
answer to the remote clipboard.

Escape closes the card. The conversation stays in td-agent on the
destination. On a version 8 host, open the card again and enter
`/history` to see up to five recent desktop conversations. Enter
`/resume ID` with the listed ID or `/resume` for the latest. The
destination restores up to three successful exchanges. Only your next
question starts a model request. These commands also work in the
viewer's Super+A prompt with a version 8 connection.

Enter also permits desktop actions. Each intermediate step shares
progress. Each new picture requires a tool request. The host defaults
to 48 model requests or 20 minutes, whichever comes first, without
confirmation. The destination's `desktop_rounds`, `desktop_timeout`
and spending limits apply.
Try “Open News and summarize the visible headlines.”
The physical lock stays in place. Try “Focus Mail”, “Page down in
Firefox” or “Point to search in News”. A final pointer move or left click
pauses the prompt. If the target changes, ask again. The model may
choose the wrong control. It can type in Firefox, search an open mailbox
or News feed, navigate lists, follow article links, draft and send email.
Clicks, sends and form submissions can have lasting effects.

“Open Firefox on the left with Mail above News on the right” starts
missing installed apps and arranges the windows automatically. The
host reuses visible windows and moves the three to an empty workspace
if they share the current one with other windows. Backspace or a mouse
press cancels pending work. Tab cancels and pauses. Apps already started can still
open. See td-agent/DESIGN.md for the supported layouts.

For Codex CLI in a visible remote td-term, ask for the next prompt
in your own words and press Enter.
Ctrl+T opens the completed answer for editing. Tab cycles the outlined
terminals. Check the window and draft, then use Ctrl+C to copy the
draft on the host, focus the selected tile and pause. Release Ctrl
and check Codex before pasting with Ctrl+Shift+V. Ctrl+T in review cancels the
draft. This workflow needs no clipboard transfer to the viewer machine.

F7 uses ordinary viewer key events and the answer
appears in viewer frames and in the host's td-agent history. The local machine supplies no model
credentials. A physical lock stays in place. The person can use the
viewer to act on the answer. The host enforces action limits.
See td-agent/DESIGN.md, "Desktop questions", for scope and retention.
On older hosts F7 can reach the focused application. Check for the
prompt before typing.

On an installed td viewer, focus the viewer and press Super+A. Check
that the card says remote desktop. The viewer microphone starts and
the viewer's td-agent sends audio to its configured provider for live
captions before Enter. Type to discard the recording and use text.
Direct audio is the default. Ctrl+M switches to speech to text. In speech-to-text
mode, the viewer transcribes the full clip at Enter and forwards only
the resulting text. For another recording use Super+A on the viewer.
In direct audio mode, Enter sends the clip and any displayed caption
to a version 6 or newer host within its size limits. The host saves the caption in the desktop
conversation and passes the audio to its model. Escape discards the
prompt. Already sent caption audio cannot be recalled. The host's
td-agent handles the request and can ask for the host screen.
F7 also works from a foreign Wayland viewer for typed prompts.

With a version 7 host, Ctrl+H inside Super+A toggles hands-free
submission and spoken replies. The viewer polls for the submitted
turn's final text and reads it using the viewer's configured speech
provider. No playback audio, viewer credentials or clipboard are
exchanged. Escape closes the viewer prompt and requests cancellation.
A failed turn or an older host stops hands-free conversation.

By default `td-desktop HOST` matches the ordinary desktop to the viewer's
content area. After a resize settles for 150 ms the next frame requests its
pixel dimensions. Applications receive new layout configures. An unlocked
physical monitor centers the same desktop at native pixel density, scaling
it down only if necessary to fit. Lock and attention screens use the full
physical output. Detaching restores the native layout.

`td-desktop --fit HOST` preserves the native desktop size and scales its
picture to fit the window. Both modes start the same SSH helper,
`/bin/td-desktop --serve`. Its hello identifies the desktop protocol.
The `td-desktop-protocol` codec uses `core` alone. Its encoders lend the
validated fields, including the original text or pixel slice, to the
transport in wire order. The transport owns framing, allocation and I/O.
Version 9 accepts up to 60 seconds (1920000 PCM bytes) and up to 2048
printable ASCII bytes of prompt text. Request 14 carries a 2048-byte
zero-padded caption followed by PCM. Retain request 12 for shorter
caption fields. For an older host, the viewer reports a prompt beyond
the host's limits in the window title and sends nothing. If only the
caption is too long, it can send the audio alone.
Version 8 lets the viewer forward history commands as text in request
11. The destination handles them locally. Version 7 adds request 13
followed by one byte, 0 to poll for a forwarded desktop answer and 1
to cancel. Applied means pending.
Text carries one successful answer up to 512 bytes. Unavailable ends
polling. Only the control stream carries these messages.
Version 5 uses request 10 with mode byte 1 preceding 3200 to 384000
bytes of 16 kHz mono signed 16-bit little-endian PCM, always whole
samples. Request 11 carries 1 to 256 printable ASCII bytes including
a non-space. Version 6 adds request 12 with 512 zero-padded printable
ASCII caption bytes followed by the same bounded PCM. No reply requests
audio. The local Super+A handoff needs version 5 or newer. With a
version 5 host the viewer omits captions from direct audio. Upgrade
the viewer first. It also accepts versions 2 through 4 for ordinary use.
Version 3 supports sized frames. With a version 2 helper the viewer fits
the native image automatically, using the same SSH connection. Update the
viewer first when upgrading from a version 2 installation. Window matching
becomes available once the host advertises version 3 through `--serve`.
The viewer accounts for the Wayland fractional-scale and viewporter pair,
or its preferred integer buffer scale on a version 6 compositor. Older hosts
without those facilities use one buffer pixel per surface unit. The viewer
limits raster density to its SHM budget. The server fits oversized requests
within the existing two-times-scanout per-axis surface bound. Pointer
coordinates map back through the displayed frame. Input aimed
at a superseded output geometry is discarded. Losing viewer focus, ending
the link or entering a protected interaction releases held input and cancels
grabs. A replacement connection starts with all keys and buttons up.

## Clipboard and flow control

The first clipboard format is UTF-8 text. F9 copies the remote selection into the viewer machine’s clipboard.
F10 sends the viewer machine’s clipboard to the remote selection. Paste
in the destination application to insert the transferred text. Ordinary copy
and paste inside a remote application continue to use its own Wayland
selection. Request clipboard data only for the chosen transfer and bind it
to the connection, selection revision and eligible source. Recheck these
before delivery so a focus change or protected prompt during a delayed
transfer cannot disclose its selection.

Bound output dimensions, frame bytes and clipboard bytes before allocation.
Limit frames in flight and coalesce stale pictures. Preserve input ordering
and give releases and disconnect a bounded path even on a slow display
link. The compositor waits for the SSH helper between requests without
a frame-rate deadline. Partial requests and socket writes have deadlines.
Connection loss invalidates transfer state. The viewer reports SSH
and host-key errors through the existing td-remote error path.

## Acceptance criteria

The integration tier runs `native-remote-desktop` on td-vmm. It provisions
an enrolled system with disposable SSH keys. A second guest runs the viewer,
OpenSSH and its own headless compositor over a private Ethernet link.
The host independently captures the enrolled guest's scanout through td-vmm. A second editor on the viewer machine supplies
and receives multiline text through its Wayland clipboard. The test checks
the saved files on both machines, disconnects with the pointer button held,
and checks the selection after reconnecting.

To exercise the foreign-distro build, run `./install-apps` on the Wayland
host and pass the installed x86-64 Linux viewer to the test. The viewer runs
inside the peer guest. Dynamically linked builds use the pinned GNU loader,
glibc and GCC runtime. Supply the monitor followed by the absolute viewer path.

```sh
td-recipe-eval native-remote-desktop /absolute/path/to/td-vmm "$HOME/.local/bin/td-desktop"
```

- Boot an enrolled guest to its lock screen. Open the viewer over real SSH
  without local interaction. Type a fresh marker into an ordinary terminal
  behind the lock. Observe the marker in the viewer and inspect an independent
  capture of physical scanout for the lock surface. Render the same guest
  after disconnect and verify the physical lock still holds.
- Inject a key through the guest's physical device while the viewer has
  terminal focus. Verify it never reaches that terminal. Invoke local
  secure attention and exercise a PIN step. Verify the viewer cannot see
  that step, send input to it or satisfy its presentation checks.
- Exercise clicks, drags, modifiers, focus loss during a held key, viewer
  disconnect during a drag, and a reconnect. Verify remote controls have
  no lingering effect on local input.
- Transfer distinct multiline text in both directions. Exercise an oversized
  selection, a replaced source, an interrupted transfer and a protected
  window. Verify the receiving side only publishes the intended text.
- Exercise enrollment changes, a second viewer, a confined workload, a
  refused SSH key and the td-admin login. Verify account separation through
  actual processes and sockets. Exercise a host-installed native viewer
  against the installed guest helper.
