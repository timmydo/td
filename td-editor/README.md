# td-editor

Text and directory tabs have a vertical scrollbar; unwrapped text and
directory listings also have a horizontal scrollbar. Drag a thumb or click
a track to page without moving the caret or selecting a file.

A Wayland-native, dependency-free Rust text editor under construction, with a simple
tabbed interface, Windows-like and Emacs key profiles, paragraph filling,
and on-demand whole-document spell checking. It is intended to run both on
td and other Linux Wayland desktops and to support deterministic tests and
explicit local remote control.

Start with [DESIGN.md](DESIGN.md). It records the architecture, reuse map,
file-safety requirements, compatibility boundaries, td-mail integration findings,
acceptance tests, and independently landable increments. Version 1 uses
Unicode-scalar editing and single-cell Unifont rendering, preserves UTF-8
BOM and uniform LF/CRLF files, defaults to Windows-like bindings, and uses
an explicitly selected local English word list. Spelling runs only on
request; an edit invalidates marks without starting another scan. The spelling
library and native F7/Format controls are implemented.

## Implemented core

Directories also open through File > Open or a command-line path, for example
`td-editor .`. Their `[dir]` tabs are read-only listings:

- Click or Enter opens a file and leaves the directory tab open.
- Opening a directory reuses the tab; Shift-click or Shift+Enter opens
  another directory tab instead.
- `q` closes the current directory tab without closing your file tabs.
- `^` goes to the parent; `g` refreshes; arrow/Emacs movement keys navigate.
- File > Copy Full File Path copies the directory's own absolute path.
- `R` or Directory > Rename / Move accepts a destination filename, with
  Tab completion. Regular files can move across directories on one filesystem;
  existing names are protected and open tabs follow without losing edits.
- `+` or Directory > New Directory creates a private directory with one
  literal new basename. Existing names are refused; Escape cancels.
- `C` or Directory > Copy File copies on-disk bytes to a destination filename,
  preserving ordinary permissions with umask applied. It strips special
  permission bits, never overwrites, and does not save unsaved edits.
- `d` marks for deletion, `u` unmarks, and `x` reviews the marked entries.
  PageUp/PageDown shows full paths; type `DELETE` and Return to confirm.
  Deletion is permanent (no trash or Undo), never recursive, and refuses
  open files/directories. Escape cancels before submission.

Already-open files select their existing tab and preserve edits. Listings
include dotfiles and escape unusual filename bytes; symlink activation is
refused. See DESIGN.md
for sorting, resource limits, navigation failure and tab-reuse guarantees.

### Text editing

The safe, dependency-free library implements UTF-8/BOM/LF/CRLF conversion,
scalar edits and selection, tabs, bounded undo/redo with saved-state tracking,
literal search/replace, paragraph filling and Auto Fill. Logical Windows and
Emacs keys share those commands. The controller also handles visual navigation
and pointer selection. The default experimental window connects file Open/Save
and Save As through one worker, with literal keyboard path prompts and both
key profiles. Native mouse input selects/drags text, switches tabs, uses their
close marks and scrolls with wheels/touchpads. A small bitmap arrow supplies
the cursor. Click File/Edit/Format/Help or press F10 for menus; arrow keys
navigate, Return activates and Escape/Ctrl+G cancels. F1 or Help > Keys
shows the window's keys over it, the menus' shortcuts in the active
profile's spelling with what each does, and the keys no menu carries;
F1, q, Escape or a click closes the list, and the editor hears no key
while it is open. F12 moves the window to
td-ui's next colour theme. Edit switches key
profiles; Format exposes Soft Wrap, Auto Fill and Fill Paragraph.
Format > Fill Column sets the active tab's fill width (20–240 cells,
default 72) without reflowing existing text. Return applies the number,
Ctrl+U clears entry, and Escape/Ctrl+G cancels.
Edit also exposes Find/Find Next/Find Previous. Windows Ctrl+F opens Find,
F3 searches next and Shift+F3 previous; Emacs C-s/C-r open directional
search. Type a literal case-sensitive query, Return to search, Ctrl+U to
clear or Escape/Ctrl+G to cancel. Search reports the end before the next
explicit search wraps. Entry is submitted, not incremental while typing.
Windows Ctrl+H or Edit > Replace opens Find/With fields. Tab switches fields;
Return finds the next match, Alt+R replaces only the selected exact match,
and Alt+A replaces all matches in one undo step. Empty With deletes matches.
Escape/Ctrl+G closes the dialog without rolling back completed edits; Undo
is available after closing. Each field is limited to 4096 UTF-8 bytes and
does not support clipboard entry yet. The Edit menu now needs 360 scaled
pixels of height; Windows Ctrl+H works below that minimum, while Emacs
requires enlarging the window for menu access.
Edit > Go To Line or F6 accepts a one-based logical line in either profile;
soft wrapping does not affect line numbers. Return moves, Escape/Ctrl+G
cancels, and Ctrl+U clears. Invalid or nonexistent lines leave the prompt
open for correction. Replay also accepts `go-to-line TAB REVISION LINE`
(tab-separated arguments).
Native query/edit/file/dialog and decoded key/pointer/wheel control are explicit.
Ordinary foreground invocation is implemented for experimental local
`$EDITOR` use. GPU rendering and crash recovery remain unimplemented; keep
backups of important files. td-mail does not run td-editor as `$EDITOR`: it
composes in td-editor's document view embedded in its own window, and the
`mail` package ships no editor.

The optional `test-file-barrier` feature is a separate test editor, never a
normal runtime option. The native gate builds it in an isolated directory
to test cancellation during file jobs; its scheduling socket is not part
of the editor control protocol. Normal binaries ignore the fixture variable.
See DESIGN.md's isolated file-worker test-build contract.
It also verifies admitted remote Save/Save As after an unread reply is
discarded: later edits and tab switches cannot retarget the write, competing
file operations refuse while busy, and Save As retains the original tab's
association. Historical job rows, disk bytes and active-tab pixels agree.
A Save As destination created while the worker is held must remain intact;
the failed operation leaves the draft dirty and its original association
usable for a subsequent plain Save.
The feature also has a separate nonblocking queued-save checkpoint: native
Save and Save As tests edit and Undo before snapshot handoff, proving that
identical bytes do not revive an obsolete revision or authorize a write.

Disconnecting the held test barrier fails the save before I/O; it neither
releases the write nor prevents later editing and explicit discard.

Line numbers are on by default. Use **Format > Line Numbers** to toggle
them, or the `display-line-numbers-mode` named command in either key profile.
This window-wide preference lasts until exit. Numbers count logical lines;
soft-wrapped continuations are blank. The gutter never becomes copied text.

**File > Copy Full File Path** copies the active file's absolute path without
changing its text or selection. It follows successful Save As and also works
for an opened filename not yet saved. Untitled tabs have no path; non-UTF-8
paths refuse explicitly because the clipboard offers UTF-8 text only.
The File menu requires 320 by 216 font pixels (multiplied by display scale).
At smaller sizes, enlarge the window for this action; existing File keyboard
shortcuts remain available, but Copy Full File Path has no shortcut yet.

Build and verify from the repository root:

```text
cargo build --release --manifest-path builder/Cargo.toml
cargo test --frozen --manifest-path td-editor/Cargo.toml
cargo clippy --frozen --manifest-path td-editor/Cargo.toml --all-targets -- -D warnings
cargo build --release --frozen --manifest-path td-editor/Cargo.toml
td-editor/target/release/td-editor --help
```

The toolkit reexports the no_std document core from `td-widgets`.
`td-widgets/src/editor_model.rs` owns state and
transaction admission; `editor_text.rs` owns the lossless file codec;
`editor_fill.rs` plans bounded reflow; `editor_keys.rs` translates logical
chords; `editor.rs` owns input/view state; and this crate's `replay.rs`
feeds that same controller with framed commands.
The native `clipboard-state` query reports device/focus, supported-offer
type, retained source byte count and transfer-presence flags without
reading text or advancing transfers. It is inspection, not a clipboard
manager or Copy/Paste shortcut; see [CONTROL.md](CONTROL.md).

The safe `control` library supplies one-frame decoding, controller state/text
queries and revision-checked edits through the shared controller. See
[CONTROL.md](CONTROL.md) for exact fields and bounds. The experimental
`--window --control-socket PATH` option connects state/text inspection and
coarse native modal/job/spelling flags. Remote `new` creates an ordinary
empty tab and returns its stable ID without touching existing documents or
opening a file. The control endpoint also supports Select Tab/Range, Insert,
Delete, Undo, Redo, Fill Paragraph, literal Find and Replace All.
Insert/Delete/Fill/Find check the expected directed selection as well as the
tab revision; native modals refuse remote edits. Auto Fill, fill-column and
key-profile setters and Go To Line also use revision-checked native control
dispatch without changing text or history. `spelling-results` exposes status,
whole-scan counts and bounded range pages pinned to both text revision and
scan ID. Checking starts with ordinary F7 or remote `check-spelling`;
pending scans expose no partial marks. Remote `open` queues the ordinary file
worker and records the selected/created tab ID and revision in shared bounded
job history, including duplicate-file and missing-file behavior. Paths use
literal OS bytes. Remote Close Tab, Quit and close-dialog
Cancel/Discard/Save/path are connected, as are conflict Cancel/Reload/Save As
answers.
These answers pin the live dialog ID, tab and revision and work independently
of physical focus/prompt visibility, without bypassing the close coordinator.
Remote `save` and `save-as` also return job IDs. They recheck the requested
revision before handing a snapshot to the worker; edits after handoff remain
unsaved and cannot change the bytes being written. Save requires an associated
file; Save As takes an explicit literal OS-byte path and cannot overwrite an
existing destination. Job errors may require inspecting disk and the native
warning before retrying. Close-dialog Save asks for a path for untitled tabs;
an explicit path answer queues the same Save As job. Cancel keeps tabs open
but does not roll back an accepted save. Dirty conflict Reload still needs
two explicit answers bound to the live dialog and revision. Reload job
history distinguishes replacement, failure and cancellation; Cancel drops
the replacement permit, not the read syscall. Conflict Save As takes an
explicit new destination and leaves the external file untouched. Ordinary
Open/Save As/Dictionary/Rename prompts also accept a literal Path or Cancel
answer bound to their live ID and revision, including while unfocused. Dictionary
jobs report installation or failure without changing document text/history.
Decoded `key` drives editing and menu/Find/Replace/numeric/command prompts
through the native handler. It requires real keyboard readiness and pins the
current input-context generation as well as the active tab/revision. File,
close and conflict dialogs require explicit token-bound answers, never keys.
A key reply acknowledges delivery, not command success or file completion.
Native adapter errors stop the window. Caret-only blinks do not invalidate
input, but other context changes do; query fresh state after each delivery.
Prefer semantic commands when available.
Copy/Cut still require a physical press; Paste uses an existing compositor
offer. See CONTROL.md for exact fields, refusal and lost-reply semantics.
Decoded pointer press/move/release shares native hit testing and menu/close
routing. It requires real pointer presence and exact input generation, and
keeps remote drags separate from physical input without moving the cursor.
Close confirmation still requires explicit dialog answers. `wheel` supplies
bounded signed visual-row/cell-column deltas with the same input token and
real pointer readiness; menus/modals refuse it. Every admitted frame cancels
prior drag/repeat/Paste context, including zero/clamped frames. It does not
change text/history or share physical wheel fractions. `prompt-state` reads
full Find/Replace/numeric/command/path entries, target validity and feedback,
including clipped or unfocused prompts. It returns the current input token
and existing file-dialog IDs without typing, answering or changing state.
These values can contain private document text and paths. `prompt-answer`
echoes the input token, kind and validated tab/revision to replace the active
non-file entry or use a typed ordinary prompt action, even without focus.
Every accepted answer consumes the token; file/close/conflict answers keep
their separate live-dialog policy. See CONTROL.md for exact actions/bounds.
`check-spelling` returns a job ID; native state retains
up to 64 completion/error/cancellation outcomes, separate from scan-pinned
result pages. Native state also exposes separate redraw/submitted/callback
generations; `wait-frame`
waits for a matching main-surface callback without blocking editing.
The private Linux Unix listener is published only when explicitly
requested, by td-ui's `control_socket`: it checks directory
ownership/permissions, refuses symlinks and existing endpoints, and pins
parent/socket inodes for checked cleanup, with no request worker or editor
access itself; the "Driving" section of td-ui/DESIGN.md specifies the
absolute-path limits and trust boundary. td-ui's `control_worker` adds a
bounded request thread with eight connection slots, typed nonblocking UI
queues, whole-request deadlines and joined shutdown, parsing the editor's
requests on its own thread. The native adapter polls at most two jobs per
outer event-loop turn without performing socket I/O on the UI thread.
Opting in caps the receive wait at 10 ms even while idle; the default
window does not incur this polling cost.

For an explicitly controllable local window:

```sh
editor_control_dir=$(mktemp -d /tmp/td-editor-control.XXXXXX)
td-editor/target/release/td-editor --window --control-socket "$editor_control_dir/socket" -- notes.txt
```

The parent must already be caller-owned mode 0700, with caller/root-owned
trusted ancestors. Unknown owners in a rootless container remain refused;
there is no environment override. No endpoint is enabled without the option.
Its mode-0600 socket permits reading and editing open tabs, including
unsaved text.
Sharing it across a jail boundary is a separate grant. Socket existence is
not readiness; ask for state. Its controller `generation` is not frame proof:
use the separate `window-generation` with `wait-frame` and check the returned
rendered tab/revision. A callback is not physical scanout or buffer release.
Mutation replies confirm controller admission, not persistence or presentation.
A lost reply means an unknown outcome: inspect state/text before retrying.
Normal shutdown removes only the owned endpoint, not its parent directory.
After abnormal termination, inspect any stale endpoint before removing it.

`td-ui/tests/editor_core.rs` covers byte round trips, stale/invalid
commands, limits, save completion after intervening edits, global history
eviction, reflow mapping, key-profile conflicts and generated edits against
a scalar-vector reference. This crate's `tests/replay.rs` covers the replay
wire and launches the real replay executable without a display.

The toolkit's `td-widgets/src/editor_clipboard.rs` supplies tested, display-independent
copy snapshots and selection-bound Cut/Paste admission through the
controller. With no selection, Copy and Cut take the current logical line
and its terminating newline. Paste collects at most 1 MiB of raw bytes;
oversized, malformed or stale transfers cannot partially edit a document. The
experimental native window connects these operations to core Wayland
data-device v3 when supplied.

`spelling.rs` supplies strict English word-list parsing and chunked,
revision-bound whole-document scans. `files::read_dictionary` reads only a
caller-selected regular file with bounded input and post-parse race checks;
it never probes system word lists, writes files or creates a saved baseline.
Use `--window --dictionary PATH [FILE...]` or Format > Dictionary to load a
word list. F7 or Format > Check Spelling checks the whole active document;
Escape/Ctrl+G cancels. Underlines and counts appear together on completion.
Edits clear that tab's results without rechecking, and dictionary replacement
clears all results. A failed replacement retains the old dictionary/results.
Format > Next/Previous Misspelling selects marked words without wrapping.
At most 10,000 ranges are stored across the window; omitted unknown words
still count and status reports capped marks. No word list is bundled or
downloaded, and no text leaves the machine. A separate results-list panel
remains unimplemented; scan-pinned remote result pages are available.

Emacs `M-x` or Help > Command opens exact named editor actions. Type a prefix
and Tab to complete; Return runs an exact name, Ctrl+U clears, and
Escape/Ctrl+G cancels. The fixed list is `auto-fill-mode`,
`display-line-numbers-mode`, `fill-paragraph`,
`goto-line`, `ispell-buffer`, `next-misspelling`, `previous-misspelling`, and
`set-fill-column`. These use the same handlers as the menus; they are not
shell commands, executable names or Lisp. Command entry works through the
Help menu in either key profile.

`transfer.rs` adds the tested descriptor transport prerequisite: bounded
nonblocking pipe/socket writes and private-socket reads, explicit clocks,
five-second deadlines and EOF-only Paste admission. Cancellation restores
outgoing descriptor flags. Windows Ctrl+C/X/V, Emacs M-w/C-w/C-y and the
Edit menu use these transfers. Copy/Cut require a focused physical input
event; Paste accepts UTF-8 text only. Escape cancels pending paste. There is
no PRIMARY selection or drag-and-drop editing, and FIFO-specific clipboard
producers are not supported by the current socketpair receiver. Live
third-party toolkit interoperability is not yet claimed.

`src/files.rs` now supplies the synchronous file-transaction adapter: bounded
regular-file Open and baselines, external-change detection, metadata-checked
atomic Save, and no-clobber Save As. It preserves BOM/line endings through
the model's encoded snapshots. Errors distinguish publication attempts from
confirmed publication and report temporary cleanup failures. Inline tests
exercise real files, failures at each save stage, concurrent changes and
exact saved-state acknowledgements. File-worker dispatch, tab associations and
window prompts are now connected by `session.rs`. It permits one file job at
a time; additional requests are visibly refused, not queued. Saves acknowledge
only the snapshot written, so typing during a save leaves newer edits dirty.
See DESIGN's file-safety section for metadata restrictions and race limits.

Directory `R` or Directory > Rename / Move asks for a destination
filename. Use an absolute path or a path relative to the current
directory tab; Tab completes paths. Include the new filename, not just a
directory with a trailing slash. Existing destinations are never
overwritten. Regular files can move between directories on the same
filesystem; there is no cross-filesystem copy-and-delete fallback.
Within one directory, files, links and directories retain their
contents; open tabs follow the new path, including descendants of a
renamed directory, without losing unsaved edits or undo history. Escape
cancels the prompt; submission cannot be cancelled. Refresh stale
listings with `g`. Remote `path-rename` answers use literal OS-byte
paths and report a `rename` job; inspect notices for any
post-publication durability or listing-refresh warning.

New Directory (`+`) also works in an empty listing. Enter a single basename,
not a path; no existing name is replaced and missing ancestors are not
created. The requested mode is 0700 (umask honored). Creation uses the same
worker and remote prompt authority as rename, with `path-mkdir` scope and
a `mkdir` job. A confirmation warning does not undo creation: inspect disk
state before retrying. Successful listing refresh selects the new entry in
the originating tab without stealing focus from another tab.

Copy File (`C`) copies one regular file to a destination filename, at
most 16 MiB, including binary bytes. Links/directories and existing
destinations refuse. It preserves rwx bits with umask applied, strips
set-ID/sticky bits, and does not copy ownership, timestamps or xattrs.
New-file owner/group rules apply. The destination must fit the same
attribute-free profile as new saves; parent attributes and inherited
ACLs/labels refuse rather than being silently lost or overriding umask.
Remote `path-copy` answers supply raw paths and report a `copy` job.
Copy uses the same relative/absolute paths and Tab completion as Move,
and can cross filesystems. These are single-entry conveniences for
finding and opening editor files, not recursive or batch file
management. Inspect any publication or refresh warning before retrying.

Deletion marks belong to each directory view. Sorting keeps them; refresh,
navigation and completed filesystem rescans clear them. At most 64 entries
can be marked. The worker checks the captured entries and stops on the first
failure; earlier removals remain permanent and are counted in the notice.
Non-empty directories and special devices are refused. A failed or lost
reply is not proof that nothing was removed: inspect disk state before
retrying. No batch is automatically retried.

The file adapter also exposes a prepared Reload: dropping it keeps the old
baseline, while accepting it adopts validated replacement bytes under a new
association ID. The window accepts it only for the still-current document
revision and after explicit confirmation to discard dirty text.

An optional kernel attribute test needs a dedicated UTF-8 fixture with an
extended attribute (for example one created with `setfattr -n user.test -v x`).
No attribute tool is a build or runtime dependency:

```text
TD_EDITOR_TEST_XATTR_FILE=/absolute/path/to/dedicated-fixture cargo test --frozen --manifest-path td-editor/Cargo.toml attribute_fixture_is_refused_without_touching_it -- --ignored
```

Likewise, `TD_EDITOR_TEST_FIFO` can name a dedicated FIFO for the ignored
`fifo_fixture_is_refused_without_waiting_for_a_writer` test. It must return
without a writer both for an initial FIFO and a regular file replaced by
one between inspection and open. The ordinary suite also checks devices,
directories, symlinks and sockets. Neither fixture is needed by default.

`td-widgets/src/editor_layout.rs` adds an allocation-free visual-row and
scalar-cell map: soft wrapping, tab widths, caret affinity, pixel hit
testing, vertical/page motion calculation, and independent viewport
scrolling. `td-ui/tests/editor_layout.rs` compares generated rows with an
exhaustive scalar-vector reference, checks every interior cell pixel, and
round-trips every caret boundary through hit testing. Use `Viewport::layout`
to borrow validated model text with matching wrap geometry. The controller
caches metrics and retains per-tab scrolling, caret affinity and desired
vertical column. `td-ui/tests/editor.rs` exercises keyboard, drag, resize,
focus and clock sequences; `tests/replay.rs` here checks identical pixels
from typed events and replay. No display is needed for those interaction
tests.

`td-widgets/src/editor_render.rs` supplies the safe software reference backend
over td-ui's raster. A borrowed `Scene` streams clipped rectangle/glyph
operations; td-ui's `Raster` writes them into a caller-owned, stride-checked
XRGB8888 buffer. The renderer uses the existing compositor Unifont data and
decoder through td-ui, with no copied font or new external dependency. It
draws tabs, bounded display labels, menu/status chrome, selection, and a
caret, at integer scales 1–4. Pixel-oracle tests cover clipping, damage,
padding, fallback glyphs, scrolling and extreme geometry. Menus remain
drawing only. Tab presses select tabs; close marks emit typed requests for
the clicked tab without discarding it.

The default appearance uses warm off-white paper and charcoal text, with
muted chrome and blue-grey selection. A synthetic medium bitmap weight adds
a faint right edge while preserving the original glyph pixels and 8x16
cell spacing. Both previews use it; no system fonts or theme services are
needed. A live window moves to td-ui's next fixed theme on F12 and keeps
it; there is no weight setting.

Inspect a deterministic 800x600 rendering without a display:

```text
td-editor/target/release/td-editor --preview > /tmp/td-editor-preview.ppm
td-editor/target/release/td-editor --font-license
```

The first command writes a binary P6 PPM fixture, not an interactive window;
use a PPM-capable image viewer. The second prints the embedded font provenance
and complete notices. This backend performs CPU rasterization and does not
use a GPU. Building from source
currently needs the full td checkout for the shared modules and license data;
the resulting executable does not need an installed td system.

For a caller that passes filenames as literal arguments and waits for its
child, set `$EDITOR` to the executable's absolute path. No wrapper or mode
flag is needed. The process stays in the foreground until its window closes;
it does not consume inherited stdin. Exit 0 includes explicit discard, not
only saving. td-mail no longer launches an editor; this contract is for
callers outside this tree. See DESIGN.md for its details.

Try the actual window from a terminal in your Linux x86-64 Wayland session:

```text
td-editor/target/release/td-editor /absolute/path/to/test-draft.txt
td-editor/target/release/td-editor --keys=emacs /absolute/path/to/test-draft.txt
```

Use a disposable copy while this is experimental. With no path, it starts an
Untitled tab; a missing path starts a dirty new-file tab without creating the
file until Save. Windows: Ctrl+O opens, Ctrl+S saves, Ctrl+Shift+S saves as.
Emacs: C-x C-f opens, C-x C-s saves, C-x C-w saves as. Paths are literal:
Return submits, Escape/Ctrl+G cancels, Backspace deletes, Ctrl+U clears. The
arrows, Home and End move in the path, Shift selects, and Ctrl+V (Emacs: C-y)
pastes at the caret. Save
As requires a new pathname. Use `--` before dash-prefixed command-line paths.
The older leading `--window` flag remains an optional alias.

In a path entry, Tab completes the literal filename and lists matches.
Tab/Shift+Tab or Down/Up cycles them; Enter submits the selected path.
Directory matches end in `/`; once a directory is the sole match, Tab
again lists its contents. Editing the path or moving in it clears the old
completion; press Tab again to scan the changed entry.
The list shows up to twelve names per page, depending on window height,
and follows the selected match. PageDown/PageUp moves by a page; the range
and total count show how many more choices are available.
Completion runs off the UI thread and does not open or modify files.
It includes dotfiles, does no shell or `~` expansion, and uses the startup
working directory for relative paths. Non-UTF-8 names are omitted with a
count; scans exceeding 4096 entries or 1 MiB of names refuse explicitly.
All matching UTF-8 paths within those bounds are retained, with no separate
128-match cutoff.
Open, Save As and Dictionary use the same keys in both profiles.

Active prompts reserve space above the tabs. The tabs and document move
down while the minibuffer is open, so Find, Replace and Open no longer
cover the beginning of the visible buffer. Escape removes this space.

Directory tabs show an ls-style long listing: permissions, link count,
numeric owner/group IDs, size in bytes, modification time in UTC, and name.
The Directory menu sorts by name, size or modification time and can reverse
the order; directories stay first. `s` cycles the sort and `S` reverses it.
Sorting keeps the selected entry; `g` refreshes metadata with the same sort.
Use arrow keys to choose an entry, then `w` or Directory > Copy Entry Full
Path to copy its absolute path. File > Copy Full File Path still copies the
directory tab's own path. Click/Enter opens here; Shift opens a new tab.

Switch tabs with Ctrl+Tab. An existing file opened again selects its current
tab without reloading it. External disk changes refuse Save and offer Ctrl+R
Reload, Ctrl+S Save As to a new name, or Escape/Ctrl+G Cancel. These dialog
keys are the same in both profiles. Dirty Reload asks for a separate Ctrl+D
discard confirmation. Successful Reload clears that tab's undo history and
starts at the document's beginning. Reload refuses a deleted destination and
retains the document; use Save As to preserve it under a new name.
Cancelling a pending Reload retains both
the old text and its conflict baseline; the read may still finish.
Resize small windows to at least 272x168 logical pixels to answer
close/conflict questions.

Close asks about each dirty tab: Ctrl+S saves, Ctrl+D approves discarding that
tab's edits, and Escape/Ctrl+G cancels closing. Untitled tabs enter Save As.
Window close keeps all tabs until every choice is resolved; cancelling after
some discard choices retains those edits. A failed save stops closing and
keeps every tab open, including already-saved tabs. Completed saves are not
undone by cancellation or discard.

Starting close during unrelated pending I/O is refused. A save started by a
close dialog keeps the dialog modal; Escape/Ctrl+G cancels closing but the
save still finishes. You can then keep editing without an unexpected later
exit. Fatal errors or process termination can lose unsaved edits; a pending
write may have reached disk. There is no recovery. Conflict Reload uses
the explicit discard-before-replacement policy described above.

The original no-file-access scratch fixture is still available:

```text
td-editor/target/release/td-editor --window-preview
td-editor/target/release/td-editor --window-preview --keys=emacs
```

It starts with two editable scratch tabs and follows window-manager resizing.
Type, navigate, select with Shift, undo, and switch tabs with Ctrl+Tab.
Windows-like bindings are the default; the second command selects Emacs.
Mouse selection, tab clicks, scrolling and menus work; Ctrl-click on
an `http://` or `https://` link opens it with `$BROWSER`, else
`xdg-open`, and holding Ctrl over one underlines it. Open/Save remain
disabled in the scratch preview, as is dictionary loading. F7 reports no
dictionary there. Clipboard
commands require an available data-device v3 and keyboard focus.
Routine feedback and unavailable-command notices appear in the bottom status
bar, never over document text. Long messages end with an ellipsis;
Escape/Ctrl+G restores the usual status, but editing needs no dismissal.
Interactive prompts and confirmation dialogs remain modal. Closing a
dirty tab refuses; undo to clean or close the window to discard all scratch
text. Dirty window close asks for Ctrl+D to discard everything, or
Escape/Ctrl+G to cancel. Killing the process still loses text: do not keep
anything important in this preview. It is not a usable `$EDITOR`.
No td compositor, GPU node,
libwayland, toolkit or installed font is needed. The normal WAYLAND_DISPLAY,
XDG_RUNTIME_DIR and inherited WAYLAND_SOCKET conventions are supported.
The latter is borrowed and duplicated; give this process exclusive use of it.
Temporary SHM files are private, immediately unlinked, and bounded to three
buffers; busy buffers are never overwritten before compositor release.

The native td-compositor editor tests need no existing display or hardware.
`ready` builds their compositor tool and runs both key profiles plus native
pointer selection and menu tests when the editor is selected. To run just
this tier from the repository root:

```text
target/release/td-builder gate-crates native-compositor --manifest-path td-editor/Cargo.toml
```

Or build the explicit tool and run the cases through Cargo directly:

```text
cargo build --frozen --manifest-path td-compositor/Cargo.toml --target-dir td-compositor/target
TD_TEST_TRUSTED_ROOT=1 \
TD_TEST_COMPOSITOR="$PWD/td-compositor/target/debug/td-compositor" \
  cargo test --frozen --manifest-path td-editor/Cargo.toml \
  --test control_process native_compositor:: -- --include-ignored
```

This starts and reaps a private compositor/editor pair for each case.
Real routed Shift/Control input, exact remote text/revision assertions,
frame callbacks, correlated public captures and saved bytes are checked.
The pointer case drags a word, verifies release through a later unheld move,
replaces and undoes it, and opens/cancels Edit > Find through real input.
The capture must contain the expected Unifont text at the document origin
after every edit, excluding the one-pixel blinking caret column when it
falls within the sampled prefix. Caret visibility and open menu/prompt
pixels are not asserted by this case; menu transitions use semantic state.
Bare Cargo leaves these process cases ignored; the shared harness's decoder
tests run in td-test-compositor's own suite. A native control-worker case
also runs the shared edit, spelling, save and dirty-close scenario against
td-compositor: stale requests refuse, Undo/Redo and spelling pages agree, saved BOM/CRLF bytes are exact, old close
dialog IDs cannot discard a newer dialog, and the final single saved tab
has correlated `warm` pixels. The default strict protocol-peer case remains
independent and runs without keyboard focus.
Another shared scenario opens Find, Replace and Command with native clicks
and answers their prompts through editor control. It checks command
completion, a fill column of 80 through exact paragraph wrapping and saved
bytes, complete final tab state and correlated `word` pixels. The strict
peer variant retains its no-keyboard-focus checks for every prompt answer.
A native display-loss case closes the owned compositor while the editor
has dirty, pixel-verified text. The compositor exits normally; the editor
must exit with failure, report Wayland loss, remove its control endpoint
and leave the original file unchanged, without any editor Quit or Save.
A native conflict case checks failed Save after an external file change,
fresh dialog IDs after Cancel, stale and premature answer refusal, and
the separate confirmation before discarding unsaved text. Cancel at either
question preserves dirty text, and the cancelled discard cannot be replayed
against a fresh conflict. Reload must produce exact clean state/text and
correlated `outside` pixels while preserving the external file bytes.
A native Open/Save As case uses paths with spaces, leading dashes and
non-UTF-8 bytes. Missing Open creates no file, Save As changes only the new
destination, and duplicate Open selects the existing dirty tab unchanged.
It checks complete two-tab state and tab-2-correlated `xnew` pixels before
plain Save writes the new association, leaving the old missing path absent.
The vertical-wheel case checks forward and reverse detents against
exact viewport rows and captured numbered-line pixels, with unchanged text,
revision, selection, caret and disk bytes. The clipboard case uses two
editors in one private compositor: native Cut, another source edit, then
native Paste must transfer the original UTF-8 snapshot with exact saved
bytes. Distinct client identities and captured ASCII prefixes are checked.
After the source exits, another native Paste must report no offer and
preserve the selected text, revision and saved bytes. Native Right then
collapses selection, with another callback/publication/pixel check.
Unicode glyph pixels remain outside this case.
The Emacs variant selects through C-Space and document motion, cuts with
C-w and pastes with C-y. After the same owner-exit refusal, C-g collapses
the mark and dismisses feedback without editing; captured pixels and saved
bytes are checked in both profiles. Windows Right retains the feedback.
This does not implement a kill ring.
Separate Copy cases use Windows Ctrl+C and Emacs M-w, check unchanged
selection/revision/text/disk before replacing the source, and prove the
original snapshot still pastes in the other editor. No Cut replaces the
Copy offer in these cases; both retain owner-exit and pixel checks.
Core and mail pane tests cover Copy and Cut with no selection: both take the
current logical line, and Cut remains undoable in one step.
The four native clipboard variants also hold one Paste at the compositor
before source delivery, confirm `incoming=1`, and cancel via Escape or
Emacs C-g. Only then is the descriptor released: fresh source send-failure
feedback fences its encounter
with the closed receiver. Cancellation preserves both documents and disk
bytes, and a fresh Paste still succeeds. The opt-in hold has a deadline;
tests do not rely on a large payload being slow. Cancellation and producer
failure each have a fail-closed four-second evidence budget, shorter than
the editor's five-second transfer deadlines.
A second held Paste loses focus through the compositor's named-window
command. The destination must retire its offer and pending transfer without
editing; the invalidated hold cannot be released, even after focus returns.
Fresh Paste after refocus still works. Empty EOF can race Wayland leave here,
so this checks settled state rather than claiming which cancel path won.
Finally, the owner exits while a third Paste is held. Its window disappears,
the pending transfer and offer retire without changing the saved destination,
and the compositor refuses the invalidated hold's release. These observations
finish below the editor's read deadline before the fresh no-offer test runs.
Vertical and horizontal wheel cases also test page-bound clamping and
inward movement after repeated outward reports. Horizontal scrolling is
checked with Soft Wrap enabled, then disabled through the native menu;
two-axis reports preserve row zero in the one-line document. Clamped
no-ops do not require a redraw. High-resolution scrolling remains outside
these native cases.
This does not prove GPU or jail integration.

An optional test runs against a separately launched Weston (not a dependency
of the editor). Set the socket to your isolated test instance:

```text
TD_EDITOR_TEST_WAYLAND=/absolute/path/to/weston-socket cargo test --frozen --manifest-path td-editor/Cargo.toml weston_presents_the_reference_buffer -- --ignored
```

This waits for actual frame completion. The ordinary tests need no display
and check transferred pool pixels and lifecycle behavior with Unix sockets.

For the production editor/control-worker and keyboard tests, no existing display
is needed. They run the `weston` on `PATH` and load the upstream
`test-plugin.so` beside it: through any symlink to the binary's own
`PREFIX/bin/weston`, they look in `PREFIX/lib/weston/`,
`PREFIX/lib64/weston/` and the multiarch `PREFIX/lib/ARCH-linux-gnu/weston/`,
and, for a meson build tree whose `BUILD/frontend/weston` (or
`BUILD/compositor/weston` before Weston 13) is on `PATH`, in
`BUILD/tests/`. Upstream builds the plugin but does not install it, so a
packaged Weston has none; put a build tree's `weston` on `PATH`, or copy
its plugin under the prefix. Without one the cases fail, naming where
they looked. The test starts and reaps its own headless Pixman/kiosk
compositor and editor:

```text
TD_TEST_TRUSTED_ROOT=1 \
cargo test --frozen --manifest-path td-editor/Cargo.toml --test control_process \
  disposable_weston -- --ignored
```

This was exercised with Weston 10.0.2 and its unmodified upstream test plugin.
That plugin provides a test seat: stock 10.0.2 headless advertises none, and
the file window deliberately requires a seat. Use the matching Weston source
and build ABI; loading an unrelated module is not supported. The test plugin
exposes privileged test operations and belongs only on this private disposable
socket, never your desktop. Kiosk mode avoids desktop-shell helper processes.
The test supplies no user configuration, display environment, GPU backend,
Xwayland or network backend, and disables the idle timeout. It checks callbacks
at 1024x768, keyboard readiness and decoded Find/cancel, undo/redo, spelling/save
jobs, exact BOM/CRLF output and foreground/cleanup behavior. It does not inject
physical input or prove GPU, scanout, captured pixels, or td-jail integration.
Weston is optional host test tooling, not an editor or ordinary-gate dependency.

The `disposable_weston` invocation above runs all five cases.
Keep the Weston installation outside the host's `/tmp` or in the bound
worktree: the trusted-root fixture replaces `/tmp` with its own empty mount.
The two separately reported keyboard cases create fresh instances for the
Windows/Emacs profiles and inject key press/release through Weston's
private upstream test protocol. It verifies shifted text, modifier release,
the two native undo bindings, exact remote text/revisions, and saved bytes.
The test does not inject decoded editor chords: Weston sends real Wayland
keyboard events. This still does not prove hardware input, repeat timing,
pointer/clipboard interoperability or additional keyboard layouts.

The pointer case delivers motion and left-button events through Weston,
with fresh instances for default line numbers and native-menu gutter-off.
It checks both text origins and an ignored gutter click, fenced by a later
menu opening. Drag selection and button release use native replacement/undo.
The test also opens Edit → Find with real pointer events before native Escape
cancellation.
Read-only state/prompt observations fence input delivery; exact text/revisions
and saved bytes verify the result. It does not prove wheel, touch, clipboard,
hardware input, cursor pixels or multi-output/scaling behavior.

The clipboard case starts two editor processes on one disposable Weston.
Native Cut offers a Unicode snapshot; editing the source afterward must not
change what native Paste receives in the focused destination. Exact text,
revisions and saved bytes check the real data-device/descriptor transfer.
The source stays alive until transfer completion. This is not an external-app
or clipboard-manager persistence test and adds no clipboard utility dependency.

The default process-level control tests launch the actual editor executable
against a bounded test Wayland peer and use only its private control socket.
The trusted-root flag supplies the endpoint's trusted-ancestor ownership
fixture in rootless containers (see `TESTING.md`, "Trusted filesystem
roots for permission tests"):

```text
TD_TEST_TRUSTED_ROOT=1 cargo test --frozen --manifest-path td-editor/Cargo.toml --test control_process
```

They cover CLI startup, Unicode edits/undo/redo, spelling and save workers,
BOM/CRLF disk preservation, callback fences, dirty-tab Cancel/Discard,
stale dialog refusal, and clean child/socket shutdown. A pointer-only seat
drives menus and pinned Find/Replace/command/numeric answers without keyboard
focus. Display loss after a configured frame exits 1 with a disconnect
diagnostic without saving dirty text. The single-surface XRGB peer verifies
640x480 buffer geometry on the wire and sends
protocol callbacks but does not map the SHM descriptors: this is production
process/event-loop coverage, not real-compositor presentation or pixel proof.
It does not prove td-jail, `$EDITOR` caller lifetime or GPU integration.

`td-keyboard/src/keyboard.rs` and the `xkb*` modules beside it, used here as
`td_ui::keyboard`, compile bounded, self-contained XKB
text-v1 maps into deterministic logical chords. Keycode aliases, symbols,
table-driven types, modifier maps and compatibility interpretations supply
level selection, virtual masks, consumed/preserved modifiers and repeat
eligibility. Tests cover the td map, all 26 types of a compiled ordinary US
map across 256 real-modifier combinations, and 106 US keys across the 32
supported states using independent libxkbcommon results. Fixture provenance
and oracle procedures are in
[../td-ui/tests/fixtures/README.md](../td-ui/tests/fixtures/README.md).
The window now consumes keymap descriptors and calls this compiler before
accepting input. `td_ui::repeat` supplies explicit-clock held-key and repeat
policy.
Focus loss, modifier changes, map replacement and capability withdrawal cancel
repeat. Enter's already-held keys never synthesize presses. Protocol tests
send real descriptors and key events through both profiles, then check model
bytes and submitted pixels. This is not yet a live Weston input/pixel proof;
the optional Weston test above proves presentation only. These tests do not
establish td-mail/jail integration or GPU rendering.

Editor-only changes are routed by `td-builder ready` to this crate's tests
and Clippy alongside the workspace Rust suite, whose tests validate every
discovered crate's lock and manifest, and to the target checks: the crate is
staged whole as the `td-editor-source` seed of the `td-editor` recipe, so
every retained input (this file included; `DESIGN.md` is excluded from
staging) moves that seed's digest row and selects the digest preflight, and
source changes also select recipe-checks, where `td-editor-test` builds the
static binary and runs its headless modes on the target. Builder regression
tests guard that routing. A diff that also changes the builder or another
embedded component still selects its broader checks.

## Headless replay protocol

Run `td-editor --replay` with binary stdin/stdout. Consecutive requests use
the design's four-byte big-endian payload length followed by an ASCII
tab-separated record: `1 REQUEST_ID COMMAND ARG...`. Spaces here stand for
tabs; there is no newline in a payload. All numbers are unsigned decimal;
text/byte fields use lowercase hex, with `-` for empty. Each request has one
similarly framed response. EOF between frames ends the in-memory session;
truncated/oversized frames fail the process. Bad payloads return an error and
leave the stream available for the next frame. This explicit test mode has
blocking stdin/stdout; socket deadlines and UI scheduling belong to the
future control adapter.

| Command | Arguments after the command |
| --- | --- |
| `new`, `state` | none |
| `load` | hex-encoded file bytes; test fixture only, no path lookup |
| `select-tab` | tab ID |
| `set-key-profile` | `windows` or `emacs` |
| `text` | tab ID, revision, byte offset, page byte limit (4..=262144) |
| `select-range` | tab ID, revision, anchor byte offset, caret byte offset |
| `insert` | tab ID, revision, hex text; paste semantics, no Auto Fill |
| `delete`, `backspace`, `undo`, `redo`, `fill-paragraph`, `close-tab` | tab ID, revision |
| `set-auto-fill` | tab ID, revision, `0` or `1` |
| `set-fill-column` | tab ID, revision, column (20..=240) |
| `find` | tab ID, revision, hex needle, backward (0/1), wrap (0/1) |
| `replace` | tab ID, revision, hex needle, hex replacement; Replace All |
| `key` | active tab ID, revision, hex logical chord |
| `resize` | nonzero surface width, height, scale (1..=4) |
| `set-soft-wrap` | tab ID, revision, `0` or `1` |
| `set-line-numbers` | active tab ID, revision, `0` or `1`; window-wide |
| `scroll` | tab ID, revision, `rows` or `columns`, `forward` or `backward`, amount |
| `pointer` | active tab ID, revision, `press`/`move`/`release`, x, y, extend (0/1) |
| `focus` | `0` or `1`; keyboard focus, not pointer presence |
| `tick` | monotonic elapsed milliseconds for caret blinking |

Logical chords use `C-`, `M-`, and `S-`; e.g. `C-x`, `C-S-s`, `M-q`,
`C-Space`, `Left`, `S-Left`, `Return`, `Tab`, `Space`, `Escape`, `F7`.
One printable scalar is a typed character. Send Emacs prefixes as separate
requests. A profile/tab switch or Escape/C-g cancels the prefix. Emacs mark
extends subsequent model motion; edits or cancellation retire it.

Responses begin `1 REQUEST_ID ok BODY...` or
`1 REQUEST_ID error CODE HEX_DIAGNOSTIC`. The current diagnostic is the
lowercase hex encoding of the error code. Creation returns the new tab ID;
semantic document commands return the current revision; `text` returns the
next byte offset and hex text. Keys return an empty body for completed core
actions, `prefix` for pending C-x, or `request NAME TAB_ID REVISION` for a
translated action whose adapter is absent. The latter is **not** a save,
clipboard transfer, spelling check or visible dialog. `close-tab` refuses
dirty text; no wire
command can mark a buffer saved. A New key returns the new tab ID, just like
the `new` command. Unknown/malformed commands are refused. Up/Down and
Page Up/Down (including Shift variants) now perform visual navigation rather
than returning adapter requests.

`state` returns `active=ID` (0 means no tab), `keys=PROFILE`, `prefix=0|1`, then one
`tab=ID,REVISION,DIRTY,BYTES,ANCHOR,CARET,AUTO_FILL,FILL_COLUMN,BOM,ENDING`
field per tab; ENDING is `lf` or `crlf`. Text pages never split scalars.
Use the returned revision in subsequent commands; undo and redo advance it.
Selection and formatting-mode changes leave the text revision unchanged.

`state` additionally reports `generation=N`, `window=WIDTH,HEIGHT,SCALE`,
`focus=0|1`, and one
`view=ID,FIRST_ROW,LEFT_COLUMN,COLUMNS,ROWS,SOFT_WRAP,AFFINITY,DESIRED_COLUMN`
per tab. Affinity is `upstream` or `downstream`; an unset desired column is
`-`. A zero-cell surface has a virtual minimum 1x1 cached layout but no text
input hit area. Generation is local state, not compositor frame completion.
Scroll amounts are unsigned and at most `isize::MAX`; direction carries the
sign. Replay pointer coordinates are unsigned surface pixels through
`i64::MAX`; the typed API also accepts signed out-of-surface drag coordinates.
Pointer drag clamps to viewport edges without autoscroll. Keys require focus;
pointer events do not. Focus loss cancels prefix/mark/drag, preserving selection.
An invalid key continuation preserves its prefix until cancelled explicitly.
Ticks are milliseconds since controller creation. Send a current tick before
each timed input event; input occurs at the last supplied tick, not an ambient
wall clock. Timer wakes must also send ticks to animate the caret.

For example, these payloads create a tab, insert `hello`, and read it back:

```text
1<TAB>1<TAB>new
1<TAB>2<TAB>insert<TAB>1<TAB>0<TAB>68656c6c6f
1<TAB>3<TAB>text<TAB>1<TAB>1<TAB>0<TAB>256
```

Replace `<TAB>` with actual tab bytes and prefix each payload with its byte
length. These are protocol examples, not lines to type directly into stdin.

Two constraints shape the first implementation: td's current bitmap renderer
is software-based, and td-term's exact-keymap check does not support arbitrary
host Wayland keyboards. Version 1 targets td and Weston's US English map.
`sockets=wayland` alone supplies neither GPU access nor an editor executable
inside td-jail. A render-node grant can be added for Firefox; the design
lists its driver, runtime-policy and DMA-BUF prerequisites. Direct GPU
rendering for the dependency-free editor also needs a source-built graphics
implementation; the software reference backend does not complete that goal.

td-mail retains drafts and attachments in its persistent state directory,
and moves a sent draft to the sent directory beside it
([td-mail/README.md](../td-mail/README.md)). Explicitly delete them when no
longer needed.
